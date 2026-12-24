//! The client in the background: starts it, asks it for its state and runs its commands.

use dyskova_common::ids::ChunkHash;
use serde::Deserialize;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const NO_WINDOW: u32 = 0x0800_0000;
const PIPE_BUSY: i32 = 231;

/// The part of the answer to `status` that is shown.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub paired: bool,
    #[serde(default)]
    pub disks: Vec<Disk>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Disk {
    pub name: String,
    pub mountpoint: PathBuf,
    pub mounted: bool,
    pub online: bool,
    pub problem: Option<String>,
    /// Bytes that are still to be downloaded.
    #[serde(default)]
    pub receiving: u64,
    pub stats: Stats,
    pub problems: Vec<(i64, String)>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Stats {
    pub cache_limit: u64,
    pub cache_used: u64,
    pub pending_bytes: u64,
    pub pending_ops: u64,
}

pub struct Client {
    program: PathBuf,
    data: Option<OsString>,
    child: Option<Child>,
    started: Option<Instant>,
}

impl Client {
    /// Uses `dyskova.exe` next to this program.
    pub fn new(data: Option<OsString>) -> std::io::Result<Self> {
        let program = std::env::current_exe()?.with_file_name("dyskova.exe");
        Ok(Self { program, data, child: None, started: None })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.creation_flags(NO_WINDOW);
        if let Some(data) = &self.data {
            command.arg("--data-dir").arg(data);
        }
        command
    }

    /// Starts the client if none is running. It stops when this program ends, because its
    /// standard input ends then.
    pub fn keep_running(&mut self) -> Result<(), String> {
        if let Some(child) = &mut self.child
            && matches!(child.try_wait(), Ok(None))
        {
            return Ok(());
        }
        // Somebody may run it in a terminal, or it fails again and again.
        if self.started.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return Ok(());
        }
        self.started = Some(Instant::now());
        let child = self
            .command()
            .args(["run", "--background"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{} cannot be started: {e}", self.program.display()))?;
        self.child = Some(child);
        Ok(())
    }

    /// Ends the client and waits until its state is saved.
    pub fn stop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        drop(child.stdin.take());
        for _ in 0..200 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // Nothing is lost: it continues where it was at the next start.
        let _ = child.kill();
    }

    /// A copy that can run commands in another thread.
    pub fn commands(&self) -> Self {
        Self { program: self.program.clone(), data: self.data.clone(), child: None, started: None }
    }

    /// Runs a command and returns what it printed, or its error message.
    pub fn run(&self, args: &[&str], input: &str) -> Result<String, String> {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{} cannot be started: {e}", self.program.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "{input}");
        }
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(readable(&String::from_utf8_lossy(&output.stderr)))
    }

    /// Asks the running client. `None` while it does not answer.
    pub fn status(&self) -> Option<Status> {
        let name = pipe_name(&self.data_dir());
        let mut tries = 0;
        let pipe = loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(&name) {
                Ok(p) => break p,
                Err(e) if e.raw_os_error() == Some(PIPE_BUSY) && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        };
        (&pipe).write_all(b"{\"cmd\":\"status\"}\n").ok()?;
        let mut line = String::new();
        BufReader::new(&pipe).read_line(&mut line).ok()?;
        serde_json::from_str(&line).ok()
    }

    fn data_dir(&self) -> PathBuf {
        match &self.data {
            Some(d) => d.into(),
            None => {
                Path::new(&std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Dyskova")
            }
        }
    }
}

/// The same name as in the client.
fn pipe_name(dir: &Path) -> String {
    let id = ChunkHash::of(dir.as_os_str().as_encoded_bytes());
    format!(r"\\.\pipe\dyskova-{}", &id.to_string()[..16])
}

/// Makes one line of the error with its causes that the command prints.
fn readable(text: &str) -> String {
    let text = text.find("Error: ").map_or(text, |at| &text[at + 7..]);
    let lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && *l != "Caused by:");
    lines.collect::<Vec<_>>().join(": ")
}

/// Turns the bytes that are left into progress. Counts from the moment there was nothing
/// left for the last time.
#[derive(Default)]
pub struct Meter {
    left: u64,
    total: u64,
}

impl Meter {
    /// Returns what is done and the total, or `None` when nothing is left.
    pub fn update(&mut self, left: u64) -> Option<(u64, u64)> {
        if left == 0 {
            *self = Self::default();
            return None;
        }
        self.total += left.saturating_sub(self.left);
        self.left = left;
        Some((self.total - left, self.total))
    }
}

/// Sizes as Explorer shows them.
pub fn size(n: u64) -> String {
    let (mut value, mut unit) = (n as f64, "KB");
    value /= 1024.0;
    for next in ["MB", "GB", "TB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    let digits = usize::from(value < 10.0 && value.fract() > 0.05);
    format!("{value:.digits$} {unit}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_counts_from_the_last_pause() {
        let mut m = Meter::default();
        assert_eq!(m.update(0), None);
        assert_eq!(m.update(100), Some((0, 100)));
        assert_eq!(m.update(60), Some((40, 100)));
        assert_eq!(m.update(110), Some((40, 150)), "a new file of 50");
        assert_eq!(m.update(10), Some((140, 150)));
        assert_eq!(m.update(0), None);
        assert_eq!(m.update(5), Some((0, 5)));
    }

    #[test]
    fn texts_are_short() {
        assert_eq!(size(340 << 20), "340 MB");
        assert_eq!(size(1 << 30), "1 GB");
        assert_eq!(size(1_500 << 20), "1.5 GB");
        assert_eq!(size(0), "0 KB");
        assert_eq!(readable("Pairing code: \r\nError: a\r\n\r\nCaused by:\r\n    b\r\n"), "a: b");
    }
}

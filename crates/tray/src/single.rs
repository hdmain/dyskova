//! One icon per account: later starts only send a signal to the first one.

use std::os::windows::io::AsRawHandle;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signal {
    Show,
    Quit,
}

pub struct Single {
    show: OwnedHandle,
    quit: OwnedHandle,
    done: OwnedHandle,
    /// Exists as long as the first program runs.
    pub first: bool,
}

/// Creates or opens an event that everybody in this session can use. The second value says
/// whether it existed.
fn event(name: &str) -> std::io::Result<(OwnedHandle, bool)> {
    let name: Vec<u16> = format!("Local\\Dyskova {name}\0").encode_utf16().collect();
    // SAFETY: the name ends with zero, and the new handle is owned only by the result.
    unsafe {
        let handle = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
        let existed = GetLastError() == ERROR_ALREADY_EXISTS;
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok((OwnedHandle::from_raw_handle(handle), existed))
    }
}

impl Single {
    /// `instance` separates programs that use different data folders.
    pub fn new(instance: &str) -> std::io::Result<Self> {
        let (show, existed) = event(&format!("show {instance}"))?;
        let (quit, _) = event(&format!("quit {instance}"))?;
        let (done, _) = event(&format!("done {instance}"))?;
        Ok(Self { show, quit, done, first: !existed })
    }

    /// Sends a signal to the first program.
    pub fn send(&self, signal: Signal) {
        let event = if signal == Signal::Show { &self.show } else { &self.quit };
        // SAFETY: the handle is open.
        unsafe { SetEvent(event.as_raw_handle()) };
    }

    /// Ends the first program and waits until the client has saved its state.
    pub fn quit_and_wait(&self) {
        self.send(Signal::Quit);
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.done.as_raw_handle(), 25_000) };
    }

    /// Tells the one that waits that this program ends now.
    pub fn finished(&self) {
        // SAFETY: the handle is open.
        unsafe { SetEvent(self.done.as_raw_handle()) };
    }

    /// Waits for the next signal.
    pub fn wait(&self) -> Signal {
        let both = [self.show.as_raw_handle(), self.quit.as_raw_handle()];
        // SAFETY: both handles are open.
        match unsafe { WaitForMultipleObjects(2, both.as_ptr(), 0, INFINITE) } {
            WAIT_OBJECT_0 => Signal::Show,
            _ => Signal::Quit,
        }
    }
}

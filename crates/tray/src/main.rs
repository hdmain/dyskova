//! Dyskova in the taskbar of Windows. Starts the client at sign-in, shows what it is doing
//! and connects this computer with a server without a terminal.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod client;
#[cfg(windows)]
mod single;

#[cfg(windows)]
fn main() {
    app::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("this program is only for Windows; use `dyskova run` instead");
    std::process::exit(1);
}

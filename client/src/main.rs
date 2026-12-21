#![cfg_attr(
    all(feature = "desktop", target_os = "windows"),
    windows_subsystem = "windows"
)]

mod connection;
mod preview;
mod results;
use preview::{Input, InputResult, h264};

#[cfg(feature = "desktop")]
mod desktop;

#[cfg(feature = "desktop")]
fn main() -> std::process::ExitCode {
    if let Some(status) = connection::run_askpass() {
        return status;
    }
    desktop::run();
    std::process::ExitCode::SUCCESS
}

use std::fmt;

use thiserror::Error;

use crate::model::DeviceInfo;
use crate::raw::PreparedDevice;

pub mod linux;
pub mod macos;
pub mod windows;

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("device enumeration failed: {0}")]
    Enumeration(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("device changed or is no longer eligible: {0}")]
    DeviceChanged(String),
    #[error("device is busy: {0}")]
    Busy(String),
    #[error("could not prepare device: {0}")]
    Prepare(String),
}

impl From<std::io::Error> for DeviceError {
    fn from(error: std::io::Error) -> Self {
        Self::Prepare(error.to_string())
    }
}

/// Human-readable platform message for command failures.
pub(crate) fn command_failure(program: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit status {}", output.status)
    };
    format!("{program} failed: {detail}")
}

#[cfg(windows)]
pub fn list_devices() -> Result<Vec<DeviceInfo>, DeviceError> {
    windows::enumerate()
}

#[cfg(windows)]
pub fn prepare_device(device: &DeviceInfo) -> Result<PreparedDevice, DeviceError> {
    windows::prepare(device)
}

#[cfg(windows)]
pub fn is_elevated() -> bool {
    windows::is_elevated()
}

#[cfg(windows)]
pub fn privilege_notice() -> Option<&'static str> {
    (!is_elevated())
        .then_some("Administrator required to refresh: restart FlashRefresh as Administrator.")
}

#[cfg(target_os = "linux")]
pub fn list_devices() -> Result<Vec<DeviceInfo>, DeviceError> {
    linux::enumerate()
}

#[cfg(target_os = "linux")]
pub fn prepare_device(device: &DeviceInfo) -> Result<PreparedDevice, DeviceError> {
    linux::prepare(device)
}

#[cfg(target_os = "linux")]
pub fn is_elevated() -> bool {
    // SAFETY: geteuid has no preconditions and does not touch memory.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(target_os = "linux")]
pub fn privilege_notice() -> Option<&'static str> {
    (!is_elevated()).then_some("Root required to refresh: run with sudo.")
}

#[cfg(target_os = "macos")]
pub fn list_devices() -> Result<Vec<DeviceInfo>, DeviceError> {
    macos::enumerate()
}

#[cfg(target_os = "macos")]
pub fn prepare_device(device: &DeviceInfo) -> Result<PreparedDevice, DeviceError> {
    macos::prepare(device)
}

#[cfg(target_os = "macos")]
pub fn is_elevated() -> bool {
    // SAFETY: geteuid has no preconditions and does not touch memory.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(target_os = "macos")]
pub fn privilege_notice() -> Option<&'static str> {
    (!is_elevated()).then_some("Root required to refresh: run with sudo.")
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
compile_error!("FlashRefresh supports Windows, macOS, and Linux only");

/// Render a concise display label for errors in the TUI.
pub fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !message.contains(&text) {
            let _ = fmt::Write::write_fmt(&mut message, format_args!(": {text}"));
        }
        source = cause.source();
    }
    message
}

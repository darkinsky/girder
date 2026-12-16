//! OS-native directory picker (zenity / kdialog / Windows folder dialog).
//!
//! Complements the RPC `directoryPicker` surface: when no UI bridge is mounted, `pick` can still
//! open a system dialog. Missing dialog tools fail closed with a stable code.

use std::path::PathBuf;
use std::process::Command;

/// Why a native pick failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativePickerError {
    /// No dialog backend on this host.
    Unavailable,
    /// User cancelled the dialog.
    Cancelled,
    /// Dialog process failed.
    Failed(String),
}

impl std::fmt::Display for NativePickerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => write!(f, "directory-picker/unavailable"),
            Self::Cancelled => write!(f, "directory-picker/cancelled"),
            Self::Failed(message) => write!(f, "directory-picker/failed: {message}"),
        }
    }
}

impl std::error::Error for NativePickerError {}

/// Opens a native directory chooser and returns the selected path.
///
/// # Errors
///
/// Returns [`NativePickerError`] when no backend exists, the user cancels, or the dialog fails.
pub fn pick_directory(title: &str) -> Result<PathBuf, NativePickerError> {
    #[cfg(windows)]
    {
        let _ = title;
        pick_windows()
    }
    #[cfg(not(windows))]
    {
        pick_unix(title)
    }
}

#[cfg(not(windows))]
fn pick_unix(title: &str) -> Result<PathBuf, NativePickerError> {
    if let Ok(path) = try_command(
        "zenity",
        &["--file-selection", "--directory", "--title", title],
    ) {
        return Ok(path);
    }
    if let Ok(path) = try_command(
        "kdialog",
        &["--getexistingdirectory", ".", "--title", title],
    ) {
        return Ok(path);
    }
    Err(NativePickerError::Unavailable)
}

#[cfg(not(windows))]
fn try_command(program: &str, args: &[&str]) -> Result<PathBuf, NativePickerError> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|_| NativePickerError::Unavailable)?;
    if !output.status.success() {
        return Err(NativePickerError::Cancelled);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let path = text.trim();
    if path.is_empty() {
        return Err(NativePickerError::Cancelled);
    }
    Ok(PathBuf::from(path))
}

/// Windows folder browser via PowerShell (no extra unsafe). Prefer ConPTY/ACL modules for native APIs.
#[cfg(windows)]
fn pick_windows() -> Result<PathBuf, NativePickerError> {
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$d = New-Object System.Windows.Forms.FolderBrowserDialog
if ($d.ShowDialog() -eq 'OK') { Write-Output $d.SelectedPath; exit 0 } else { exit 1 }
"#;
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NoLogo",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .output()
        .map_err(|error| NativePickerError::Failed(error.to_string()))?;
    if !output.status.success() {
        return Err(NativePickerError::Cancelled);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let path = text.trim();
    if path.is_empty() {
        return Err(NativePickerError::Cancelled);
    }
    Ok(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_is_stable_code() {
        assert_eq!(
            NativePickerError::Unavailable.to_string(),
            "directory-picker/unavailable"
        );
    }
}

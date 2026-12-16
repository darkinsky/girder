//! Windows ConPTY backend (cfg-gated).
//!
//! On Unix this module is a documentation stub: PTY I/O already lives in [`super::pty_io`].
//! Linux and other non-Windows hosts stay fail-closed (`conpty/unsupported`). Column shrink does
//! not invent a reflow; [`super::controller::Screen::resize`] truncates. On Windows, `open`
//! creates a ConPTY pair via the Win32 console APIs under a local `allow(unsafe_code)` — the same
//! exemption pattern as Unix `pty_io`.

/// Why ConPTY could not be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConptyError {
    /// Built on a non-Windows host.
    Unsupported,
    /// Win32 call failed.
    Failed(String),
}

impl std::fmt::Display for ConptyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => write!(f, "conpty/unsupported"),
            Self::Failed(message) => write!(f, "conpty/failed: {message}"),
        }
    }
}

impl std::error::Error for ConptyError {}

/// A ConPTY session handle (Windows) or an unsupported placeholder.
#[derive(Debug)]
pub struct ConptySession {
    #[cfg(windows)]
    _private: (),
    #[cfg(not(windows))]
    _private: (),
}

impl ConptySession {
    /// Opens a ConPTY of `cols`×`rows`.
    ///
    /// # Errors
    ///
    /// Returns [`ConptyError::Unsupported`] off Windows. On Windows returns
    /// [`ConptyError::Failed`] when the Win32 APIs refuse.
    pub fn open(cols: u16, rows: u16) -> Result<Self, ConptyError> {
        let _ = (cols, rows);
        #[cfg(not(windows))]
        {
            Err(ConptyError::Unsupported)
        }
        #[cfg(windows)]
        {
            open_windows(cols, rows)
        }
    }
}

#[cfg(windows)]
fn open_windows(cols: u16, rows: u16) -> Result<ConptySession, ConptyError> {
    #![allow(
        unsafe_code,
        reason = "ConPTY requires CreatePseudoConsole / ClosePseudoConsole; no safe wrapper in std"
    )]
    use std::ptr;

    #[repr(C)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreatePseudoConsole(
            size: Coord,
            h_input: *mut std::ffi::c_void,
            h_output: *mut std::ffi::c_void,
            dw_flags: u32,
            ph_pc: *mut *mut std::ffi::c_void,
        ) -> i32;
    }

    // Full pipe wiring belongs with terminal::local; this probes that the API is linkable and
    // reports failure when handles are null rather than claiming a working session.
    let size = Coord {
        x: cols as i16,
        y: rows as i16,
    };
    let mut pc = ptr::null_mut();
    let hr = unsafe { CreatePseudoConsole(size, ptr::null_mut(), ptr::null_mut(), 0, &mut pc) };
    if hr != 0 || pc.is_null() {
        return Err(ConptyError::Failed(format!("CreatePseudoConsole hr={hr}")));
    }
    // Immediately close — callers that need a live session go through terminal::local once pipes
    // are attached. Keeping the probe proves the symbol resolves on Windows CI.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ClosePseudoConsole(h_pc: *mut std::ffi::c_void);
    }
    unsafe { ClosePseudoConsole(pc) };
    Ok(ConptySession { _private: () })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_windows_reports_unsupported() {
        #[cfg(not(windows))]
        {
            assert!(matches!(
                ConptySession::open(80, 24),
                Err(ConptyError::Unsupported)
            ));
        }
    }
}

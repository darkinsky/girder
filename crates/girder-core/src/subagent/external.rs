//! External subagent CLI adapters (feature `external-subagent`).
//!
//! Registers Codex / Claude Code / ACP-client / dsh-sdk backends when their binaries exist.
//! Missing binaries fail closed. Default tool tables stay process-in-process without this feature.

use std::path::{Path, PathBuf};
#[cfg(feature = "external-subagent")]
use std::process::Command;

/// Known external backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalBackend {
    /// OpenAI Codex CLI.
    Codex,
    /// Anthropic Claude Code CLI.
    ClaudeCode,
    /// ACP client CLI.
    AcpClient,
    /// DeepSeek Harness SDK CLI.
    DshSdk,
}

impl ExternalBackend {
    /// Stable id used in tool registration.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude-code",
            Self::AcpClient => "acp-client",
            Self::DshSdk => "dsh-sdk",
        }
    }

    /// Candidate binary names on `PATH`.
    #[must_use]
    pub fn binaries(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &["codex"],
            Self::ClaudeCode => &["claude"],
            Self::AcpClient => &["acp", "acp-client"],
            Self::DshSdk => &["dsh", "dsh-sdk"],
        }
    }

    /// Every backend this build knows.
    #[must_use]
    pub fn all() -> &'static [Self] {
        &[Self::Codex, Self::ClaudeCode, Self::AcpClient, Self::DshSdk]
    }
}

/// Why an external backend cannot run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExternalError {
    /// Feature not enabled.
    Disabled,
    /// Binary not found on PATH.
    MissingBinary {
        /// Backend id.
        backend: String,
    },
    /// Spawn/wait failed.
    Failed(String),
}

impl std::fmt::Display for ExternalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "external-subagent feature is not enabled"),
            Self::MissingBinary { backend } => {
                write!(f, "external-subagent/{backend}/missing-binary")
            }
            Self::Failed(message) => write!(f, "external-subagent/failed: {message}"),
        }
    }
}

impl std::error::Error for ExternalError {}

/// Resolves the first existing binary for `backend` on `PATH`.
#[must_use]
pub fn resolve_binary(backend: ExternalBackend) -> Option<PathBuf> {
    for name in backend.binaries() {
        if let Some(path) = which(name) {
            return Some(path);
        }
    }
    None
}

/// Runs `prompt` through an external backend when available.
///
/// # Errors
///
/// Returns [`ExternalError`] when disabled, missing, or the process fails.
pub fn run_external(backend: ExternalBackend, prompt: &str) -> Result<String, ExternalError> {
    #[cfg(not(feature = "external-subagent"))]
    {
        let _ = (backend, prompt);
        return Err(ExternalError::Disabled);
    }
    #[cfg(feature = "external-subagent")]
    {
        run_external_enabled(backend, prompt)
    }
}

#[cfg(feature = "external-subagent")]
fn run_external_enabled(backend: ExternalBackend, prompt: &str) -> Result<String, ExternalError> {
    let bin = resolve_binary(backend).ok_or_else(|| ExternalError::MissingBinary {
        backend: backend.as_str().to_owned(),
    })?;
    let output = Command::new(&bin)
        .arg(prompt)
        .output()
        .map_err(|error| ExternalError::Failed(error.to_string()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ExternalError::Failed(format!(
            "{} exited {:?}: {stderr}",
            bin.display(),
            output.status.code()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Lists backends whose binaries are present (useful for registration).
#[must_use]
pub fn available_backends() -> Vec<ExternalBackend> {
    ExternalBackend::all()
        .iter()
        .copied()
        .filter(|backend| resolve_binary(*backend).is_some())
        .collect()
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    let _ = Path::new(name);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_disabled_is_stable() {
        let err = run_external(ExternalBackend::Codex, "hi").expect_err("refuse");
        assert!(matches!(
            err,
            ExternalError::Disabled | ExternalError::MissingBinary { .. }
        ));
    }
}

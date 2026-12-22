//! Platform path opener primitives used by `session.openWorkspacePath`.

use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;

/// Which platform's conventions a [`LaunchPlan`] follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    /// macOS: `open`, with `-R` to reveal.
    MacOs,
    /// Windows: `explorer`, with `/select,` to reveal.
    Windows,
    /// Linux and other XDG desktops: `xdg-open`, revealing the containing directory.
    Linux,
}

impl Platform {
    /// The platform this build runs on, when it has a desktop to hand a path to.
    pub fn current() -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self::MacOs)
        }
        #[cfg(target_os = "windows")]
        {
            Ok(Self::Windows)
        }
        #[cfg(target_os = "linux")]
        {
            let announced = ["DISPLAY", "WAYLAND_DISPLAY", "WSL_DISTRO_NAME"]
                .iter()
                .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
            if announced {
                Ok(Self::Linux)
            } else {
                Err(
                    "this host announces no display server (DISPLAY and WAYLAND_DISPLAY are unset), \
                     so there is no desktop to open a path on"
                        .to_owned(),
                )
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            Err(format!(
                "no native path opener is defined for `{}`",
                std::env::consts::OS
            ))
        }
    }
}

/// What the caller wants the desktop to do with a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenAction {
    /// Hand the path to the default application for its type.
    Open,
    /// Show the path — selected, where the platform supports it — in a file manager.
    Reveal,
}

impl OpenAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Reveal => "reveal",
        }
    }
}

/// One process invocation: a program, its argv, and how to read its exit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: String,
    pub args: Vec<String>,
    tolerate_exit_one: bool,
}

impl LaunchPlan {
    #[must_use]
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            tolerate_exit_one: false,
        }
    }

    #[must_use]
    pub fn tolerating_exit_one(mut self) -> Self {
        self.tolerate_exit_one = true;
        self
    }

    pub fn run(&self) -> Result<(), String> {
        let status = std::process::Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => format!(
                    "`{}` is not installed or not on PATH, so the path cannot be handed to the desktop",
                    self.program
                ),
                _ => format!("failed to run `{}`: {error}", self.program),
            })?;

        if status.success() || (self.tolerate_exit_one && status.code() == Some(1)) {
            return Ok(());
        }

        Err(format!(
            "`{}` exited with {}",
            self.program,
            match status.code() {
                Some(code) => code.to_string(),
                None => "a signal".to_owned(),
            }
        ))
    }
}

/// The platform command for one action on one path.
#[must_use]
pub fn launch_plan(platform: Platform, action: OpenAction, path: &Path) -> LaunchPlan {
    let target = path.to_string_lossy().into_owned();
    match (platform, action) {
        (Platform::MacOs, OpenAction::Open) => LaunchPlan::new("open", vec![target]),
        (Platform::MacOs, OpenAction::Reveal) => {
            LaunchPlan::new("open", vec!["-R".to_owned(), target])
        }
        (Platform::Windows, OpenAction::Open) => {
            LaunchPlan::new("explorer", vec![explorer_target(&target)]).tolerating_exit_one()
        }
        (Platform::Windows, OpenAction::Reveal) => LaunchPlan::new(
            "explorer",
            vec![format!("/select,{}", explorer_target(&target))],
        )
        .tolerating_exit_one(),
        (Platform::Linux, OpenAction::Open) => LaunchPlan::new("xdg-open", vec![target]),
        (Platform::Linux, OpenAction::Reveal) => {
            let containing = if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(path)
            };
            LaunchPlan::new("xdg-open", vec![containing.to_string_lossy().into_owned()])
        }
    }
}

fn explorer_target(path: &str) -> String {
    path.replace('%', "%25")
        .replace(',', "%2C")
        .replace('=', "%3D")
}

/// How a path is handed to a desktop.
pub trait Opener: Send + Sync {
    fn open(&self, path: &Path) -> Result<(), String>;
    fn reveal(&self, path: &Path) -> Result<(), String>;
    /// Opens `path` with a handler id returned by the file-application query.
    fn open_with_application(&self, path: &Path, application: &str) -> Result<(), String> {
        let _ = application;
        self.open(path)
    }
}

/// The real opener: one platform command per action.
#[derive(Clone, Copy, Debug)]
pub struct SystemOpener {
    platform: Platform,
}

impl SystemOpener {
    pub fn detect() -> Result<Self, String> {
        Platform::current().map(|platform| Self { platform })
    }

    #[must_use]
    pub const fn platform(self) -> Platform {
        self.platform
    }
}

impl Opener for SystemOpener {
    fn open(&self, path: &Path) -> Result<(), String> {
        launch_plan(self.platform, OpenAction::Open, path).run()
    }

    fn reveal(&self, path: &Path) -> Result<(), String> {
        launch_plan(self.platform, OpenAction::Reveal, path).run()
    }

    fn open_with_application(&self, path: &Path, application: &str) -> Result<(), String> {
        application_launch_plan(self.platform, application, path)?.run()
    }
}

/// The platform command that opens `path` with one registered handler.
///
/// Linux takes the absolute `.desktop` path `gio launch` expects. Other platforms fall back to
/// the default opener because this build does not ship their application launchers.
///
/// # Errors
///
/// Returns a reason when `application` is empty or is not a desktop-entry path on Linux.
pub fn application_launch_plan(
    platform: Platform,
    application: &str,
    path: &Path,
) -> Result<LaunchPlan, String> {
    if application.trim().is_empty() {
        return Err("`application` must not be empty".to_owned());
    }
    let target = path.to_string_lossy().into_owned();
    match platform {
        Platform::Linux => {
            if !application.ends_with(".desktop") || application.contains('\0') {
                return Err("Application is not registered for this file".to_owned());
            }
            Ok(LaunchPlan::new(
                "gio",
                vec!["launch".to_owned(), application.to_owned(), target],
            ))
        }
        Platform::MacOs => Ok(LaunchPlan::new(
            "open",
            vec!["-a".to_owned(), application.to_owned(), target],
        )),
        Platform::Windows => Ok(launch_plan(platform, OpenAction::Open, path)),
    }
}

/// An opener for a host that cannot act on a path.
#[derive(Clone, Debug)]
pub struct UnavailableOpener {
    reason: String,
}

impl UnavailableOpener {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    #[must_use]
    pub fn reason(&self) -> &str {
        self.reason.as_str()
    }
}

impl Opener for UnavailableOpener {
    fn open(&self, path: &Path) -> Result<(), String> {
        Err(format!(
            "`{}` cannot be opened: {}",
            path.display(),
            self.reason
        ))
    }

    fn reveal(&self, path: &Path) -> Result<(), String> {
        Err(format!(
            "`{}` cannot be revealed: {}",
            path.display(),
            self.reason
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{Platform, application_launch_plan};
    use std::path::Path;

    #[test]
    fn linux_application_launch_uses_gio_and_the_desktop_entry() {
        let plan = application_launch_plan(
            Platform::Linux,
            "/usr/share/applications/player.desktop",
            Path::new("/tmp/song.mp3"),
        )
        .expect("plan");
        assert_eq!(plan.program, "gio");
        assert_eq!(
            plan.args,
            [
                "launch",
                "/usr/share/applications/player.desktop",
                "/tmp/song.mp3"
            ]
        );
        assert!(
            application_launch_plan(Platform::Linux, "player", Path::new("/tmp/song.mp3")).is_err()
        );
    }
}

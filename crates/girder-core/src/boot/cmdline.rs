//! Launcher argument hand-off, the part of `dsh` that belongs to the boot entry.
//!
//! Upstream parses launcher flags with commander and then gives every remaining token to the
//! booted app. Girder's app parser is clap. This module is only the split: which profile, which
//! patches, which dump, and the verbatim tail. It does not embed commander, and it does not boot
//! a Cordis context.

use std::path::PathBuf;
use std::sync::OnceLock;

/// A process exit the launcher prints itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitReport {
    /// Process status.
    pub code: i32,
    /// Text for stdout. Empty when the launcher has nothing to print there.
    pub stdout: String,
    /// Text for stderr.
    pub stderr: String,
}

/// What the launcher resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    /// Boot `profile` and hand `args` to the app.
    Profile {
        /// Profile name.
        profile: String,
        /// Shipped template that replaces the named profile.
        from_default: Option<String>,
        /// Extra patch overlays, in argv order.
        patches: Vec<String>,
        /// Tokens after the launcher's own flags.
        args: Vec<String>,
    },
    /// Print the composed profile and exit.
    DumpConfig {
        /// Profile name.
        profile: String,
        /// Shipped template that replaces the named profile.
        from_default: Option<String>,
        /// Omit the user layer and patch overlays.
        default_only: bool,
        /// Extra patch overlays. Empty when `default_only` is set.
        patches: Vec<String>,
    },
    /// Print the host config schema and exit.
    DumpSchema {
        /// Profile name.
        profile: String,
        /// Shipped template that replaces the named profile.
        from_default: Option<String>,
        /// Extra patch overlays, in argv order.
        patches: Vec<String>,
    },
    /// Forward `args` to pnpm inside the profile directory.
    Plugin {
        /// Profile name. `desktop` only when the caller allowed it.
        profile: String,
        /// pnpm arguments, verbatim.
        args: Vec<String>,
    },
}

/// How girder's own binary should treat `argv` (arguments after the program name).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Handoff {
    /// This is a girder clap invocation. Leave the arguments alone.
    Passthrough,
    /// The launcher finished by itself.
    Exit(ExitReport),
    /// The launcher split a profile, a dump, or a plugin forward.
    Run(Invocation),
}

const LAUNCHER_HELP: &str = "\
Usage: dsh [--profile] <name> [options] [app-args...]
       dsh plugin --profile <name> <pnpm-args...>

dsh: boot a DeepSeek Harness profile — an ordered stack of plugin-bundle patch layers under your own overrides.

Options:
  -V, --version                  output the version number
  --profile <name>               the profile under $DSH_HOME/profiles to boot
  --from-default-profile <name>  replace a custom profile with a fresh copy of a shipped profile template
  --patch <path>                 extra patch-list overlay applied after the profile layer (repeatable)
  --dump-config                  print the composed profile tree and exit
  --dump-config-schema           print JSON Schema for profile entries and patches without mounting
  --dump-default-config          print the profile tree without its user layer or --patch overlays and exit
";

const PLUGIN_HELP: &str = "\
Usage: dsh plugin [options] [args...]

manage a profile's plugins by forwarding the remaining arguments to pnpm in the profile directory

Options:
  --profile <name>  the profile whose plugins to manage (initialized on first use)
  -h, --help        show this help
";

/// Resolve `argv` the way `parseDshArgs` does.
///
/// `version` is the string `-V` prints. `manage_desktop` permits the plugin forwarder to name the
/// reserved `desktop` profile. Booting that profile is still refused.
pub fn parse_dsh_args(
    argv: &[String],
    version: &str,
    manage_desktop: bool,
) -> Result<Invocation, ExitReport> {
    let first = argv.first().map(String::as_str);
    if first == Some("plugin") {
        return parse_plugin(&argv[1..], manage_desktop);
    }
    let expanded;
    let source: &[String] = if first.is_some_and(|token| !token.starts_with('-')) {
        expanded = std::iter::once("--profile".to_owned())
            .chain(argv.iter().cloned())
            .collect::<Vec<_>>();
        &expanded
    } else {
        argv
    };
    parse_boot(source, version)
}

fn parse_boot(argv: &[String], version: &str) -> Result<Invocation, ExitReport> {
    let mut profile: Option<String> = None;
    let mut from_default: Option<String> = None;
    let mut patches = Vec::new();
    let mut dump_config = false;
    let mut dump_default = false;
    let mut dump_schema = false;
    let mut index = 0;
    let mut args = Vec::new();
    while index < argv.len() {
        let token = &argv[index];
        if token == "--" {
            args.extend(argv[index + 1..].iter().cloned());
            break;
        }
        if is_option(token) {
            if let Some(value) = equals_value(token, "--profile") {
                profile = Some(take_profile(profile, value)?);
                index += 1;
                continue;
            }
            if token == "--profile" {
                let value = next_value(argv, &mut index, "--profile <name>")?;
                profile = Some(take_profile(profile, value)?);
                continue;
            }
            if let Some(value) = equals_value(token, "--from-default-profile") {
                from_default = Some(value);
                index += 1;
                continue;
            }
            if token == "--from-default-profile" {
                from_default = Some(next_value(
                    argv,
                    &mut index,
                    "--from-default-profile <name>",
                )?);
                continue;
            }
            if let Some(value) = equals_value(token, "--patch") {
                patches.push(value);
                index += 1;
                continue;
            }
            if token == "--patch" {
                patches.push(next_value(argv, &mut index, "--patch <path>")?);
                continue;
            }
            if token == "--dump-config" {
                dump_config = true;
                index += 1;
                continue;
            }
            if token == "--dump-default-config" {
                dump_default = true;
                index += 1;
                continue;
            }
            if token == "--dump-config-schema" {
                dump_schema = true;
                index += 1;
                continue;
            }
            if token == "-V" || token == "--version" {
                return Err(ExitReport {
                    code: 0,
                    stdout: format!("{version}\n"),
                    stderr: String::new(),
                });
            }
            args.extend(argv[index..].iter().cloned());
            break;
        }
        args.extend(argv[index..].iter().cloned());
        break;
    }
    if profile.is_none() && args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Err(ExitReport {
            code: 0,
            stdout: LAUNCHER_HELP.to_owned(),
            stderr: String::new(),
        });
    }
    let Some(profile) = profile else {
        return Err(error("error: --profile <name> is required"));
    };
    if profile.is_empty() {
        return Err(error("error: --profile needs a name"));
    }
    if profile.eq_ignore_ascii_case("desktop") {
        return Err(error(&format!(
            "error: profile \"{profile}\" is managed exclusively by the Electron application"
        )));
    }
    if patches.iter().any(String::is_empty) {
        return Err(error("error: --patch needs a path"));
    }
    if from_default.as_deref() == Some("") {
        return Err(error("error: --from-default-profile needs a name"));
    }
    let dumps = [dump_config, dump_default, dump_schema]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if dumps > 1 {
        return Err(error(
            "error: --dump-config, --dump-default-config, and --dump-config-schema are mutually exclusive",
        ));
    }
    if dumps == 1 && !args.is_empty() {
        let shown = args
            .iter()
            .map(|arg| serde_json::to_string(arg).unwrap_or_else(|_| format!("\"{arg}\"")))
            .collect::<Vec<_>>()
            .join(" ");
        return Err(error(&format!(
            "error: config dumps take no app arguments, got {shown}"
        )));
    }
    if dump_schema {
        return Ok(Invocation::DumpSchema {
            profile,
            from_default,
            patches,
        });
    }
    if dump_default && !patches.is_empty() {
        return Err(error(
            "error: --dump-default-config prints the bundle layers and takes no --patch",
        ));
    }
    if dump_config || dump_default {
        return Ok(Invocation::DumpConfig {
            profile,
            from_default,
            default_only: dump_default,
            patches,
        });
    }
    Ok(Invocation::Profile {
        profile,
        from_default,
        patches,
        args,
    })
}

fn parse_plugin(argv: &[String], manage_desktop: bool) -> Result<Invocation, ExitReport> {
    let mut profile: Option<String> = None;
    let mut index = 0;
    let mut forwarded = Vec::new();
    while index < argv.len() {
        let token = &argv[index];
        if token == "--" {
            forwarded.extend(argv[index + 1..].iter().cloned());
            break;
        }
        if is_option(token) {
            if let Some(value) = equals_value(token, "--profile") {
                profile = Some(take_profile(profile, value)?);
                index += 1;
                continue;
            }
            if token == "--profile" {
                let value = next_value(argv, &mut index, "--profile <name>")?;
                profile = Some(take_profile(profile, value)?);
                continue;
            }
            if token == "-h"
                || token == "--help"
                || argv[index..]
                    .iter()
                    .any(|arg| arg == "-h" || arg == "--help")
            {
                return Err(ExitReport {
                    code: 0,
                    stdout: PLUGIN_HELP.to_owned(),
                    stderr: String::new(),
                });
            }
            forwarded.extend(argv[index..].iter().cloned());
            break;
        }
        forwarded.extend(argv[index..].iter().cloned());
        break;
    }
    let Some(profile) = profile else {
        return Err(error(
            "error: required option '--profile <name>' not specified",
        ));
    };
    if profile.is_empty() {
        return Err(error("error: --profile needs a name"));
    }
    if forwarded.is_empty() {
        return Err(error(
            "error: plugin needs pnpm arguments to forward (e.g. add <package>)",
        ));
    }
    if profile.eq_ignore_ascii_case("desktop") && !manage_desktop {
        return Err(error(&format!(
            "error: profile \"{profile}\" is managed exclusively by the Electron application"
        )));
    }
    let profile = if profile.eq_ignore_ascii_case("desktop") {
        "desktop".to_owned()
    } else {
        profile
    };
    Ok(Invocation::Plugin {
        profile,
        args: forwarded,
    })
}

fn is_option(token: &str) -> bool {
    token.len() > 1 && token.starts_with('-')
}

fn equals_value(token: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    token.strip_prefix(&prefix).map(str::to_owned)
}

fn next_value(argv: &[String], index: &mut usize, name: &str) -> Result<String, ExitReport> {
    *index += 1;
    let Some(value) = argv.get(*index) else {
        return Err(error(&format!("error: option '{name}' argument missing")));
    };
    if is_option(value) {
        return Err(error(&format!("error: option '{name}' argument missing")));
    }
    *index += 1;
    Ok(value.clone())
}

fn take_profile(previous: Option<String>, value: String) -> Result<String, ExitReport> {
    if previous.is_some() {
        return Err(error(
            "error: option '--profile <name>' argument is invalid. select a profile only once",
        ));
    }
    Ok(value)
}

fn error(message: &str) -> ExitReport {
    ExitReport {
        code: 1,
        stdout: String::new(),
        stderr: format!("{message}\n"),
    }
}

/// Whether `argv` is a launcher invocation rather than `girder serve` or a positional prompt.
#[must_use]
pub fn looks_like_launcher(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    if first == "--profile" || first.starts_with("--profile=") {
        return true;
    }
    if first == "plugin"
        && argv
            .iter()
            .any(|arg| arg == "--profile" || arg.starts_with("--profile="))
    {
        return true;
    }
    matches!(
        first.as_str(),
        "--dump-config"
            | "--dump-default-config"
            | "--dump-config-schema"
            | "--from-default-profile"
            | "--patch"
    ) || first.starts_with("--from-default-profile=")
        || first.starts_with("--patch=")
}

/// Split a girder argv into clap arguments or a launcher exit.
#[must_use]
pub fn girder_handoff(argv: &[String], version: &str) -> Handoff {
    if !looks_like_launcher(argv) {
        return Handoff::Passthrough;
    }
    match parse_dsh_args(argv, version, false) {
        Ok(invocation) => Handoff::Run(invocation),
        Err(report) => Handoff::Exit(report),
    }
}

struct LauncherState {
    profile: String,
    patches: Vec<String>,
    from_default: Option<String>,
}

static LAUNCHER: OnceLock<LauncherState> = OnceLock::new();

/// Remember the profile a `--profile` hand-off selected.
pub fn record_launcher(profile: &str, patches: &[String], from_default: Option<&str>) {
    let _ = LAUNCHER.set(LauncherState {
        profile: profile.to_owned(),
        patches: patches.to_vec(),
        from_default: from_default.map(str::to_owned),
    });
}

/// The profile selected by a launcher hand-off in this process.
#[must_use]
pub fn launcher_profile() -> Option<&'static str> {
    LAUNCHER.get().map(|state| state.profile.as_str())
}

/// Patch overlays recorded with [`record_launcher`].
#[must_use]
pub fn launcher_patches() -> &'static [String] {
    LAUNCHER
        .get()
        .map(|state| state.patches.as_slice())
        .unwrap_or(&[])
}

/// The shipped template recorded with [`record_launcher`].
#[must_use]
pub fn launcher_from_default() -> Option<&'static str> {
    LAUNCHER
        .get()
        .and_then(|state| state.from_default.as_deref())
}

/// JSON for `--dump-config`: the launcher selection and the environment boot fields, without a credential.
#[must_use]
pub fn render_dump_config(
    profile: &str,
    from_default: Option<&str>,
    default_only: bool,
    patches: &[String],
) -> String {
    let boot = crate::boot::BootConfig::from_env();
    let value = serde_json::json!({
        "profile": profile,
        "fromDefaultProfile": from_default,
        "defaultOnly": default_only,
        "patches": patches,
        "boot": {
            "provider": boot.provider,
            "model": boot.model,
            "endpoint": boot.endpoint,
            "maxTurns": boot.max_turns,
        }
    });
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
}

/// Directory a plugin forwarder runs pnpm in.
#[must_use]
pub fn profile_directory(name: &str) -> PathBuf {
    let root = std::env::var_os("GIRDER_HOME")
        .or_else(|| std::env::var_os("DSH_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    root.join("profiles").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Result<Invocation, ExitReport> {
        parse_dsh_args(
            &argv.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            "1.2.3",
            false,
        )
    }

    fn code(argv: &[&str]) -> i32 {
        parse(argv).expect_err("exit").code
    }

    #[test]
    fn profile_flags_end_at_the_first_token_the_launcher_does_not_own() {
        assert_eq!(
            parse(&["--profile", "tui", "--resume", "abc"]).expect("boot"),
            Invocation::Profile {
                profile: "tui".to_owned(),
                from_default: None,
                patches: vec![],
                args: vec!["--resume".to_owned(), "abc".to_owned()],
            }
        );
        assert_eq!(
            parse(&["web", "--patch", "web.yml"]).expect("shorthand"),
            Invocation::Profile {
                profile: "web".to_owned(),
                from_default: None,
                patches: vec!["web.yml".to_owned()],
                args: vec![],
            }
        );
        match parse(&["web", "--", "--help"]).expect("end of options") {
            Invocation::Profile { args, .. } => assert_eq!(args, vec!["--help".to_owned()]),
            other => panic!("{other:?}"),
        }
        match parse(&["web", "--", "--", "task"]).expect("second dash") {
            Invocation::Profile { args, .. } => {
                assert_eq!(args, vec!["--".to_owned(), "task".to_owned()])
            }
            other => panic!("{other:?}"),
        }
        match parse(&["custom", "task", "-V"]).expect("late version") {
            Invocation::Profile { args, .. } => {
                assert_eq!(args, vec!["task".to_owned(), "-V".to_owned()])
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(code(&["custom", "-V"]), 0);
        assert_eq!(
            parse(&["custom", "-V"]).expect_err("version").stdout,
            "1.2.3\n"
        );
        assert_eq!(code(&["--help"]), 0);
        assert!(
            parse(&["-h"])
                .expect_err("help")
                .stdout
                .contains("Usage: dsh [--profile]")
        );
        assert!(
            !parse(&["-h"])
                .expect_err("help")
                .stdout
                .contains("help [command]")
        );
        assert_eq!(code(&["--", "tui"]), 1);
        assert_eq!(code(&["--profile", "x", "--profile", "tui"]), 1);
        assert!(
            parse(&["--profile", "web", "--profile", "tui"])
                .expect_err("once")
                .stderr
                .contains("select a profile only once")
        );
        assert_eq!(code(&["--profile", "desktop"]), 1);
        assert_eq!(code(&["--profile", "x", "--patch="]), 1);
        assert_eq!(code(&["--profile", "x", "--from-default-profile="]), 1);
        assert_eq!(
            code(&["--profile", "x", "--dump-config", "--dump-default-config"]),
            1
        );
        assert_eq!(
            code(&["web", "--dump-default-config", "--patch", "w.yml"]),
            1
        );
        assert_eq!(code(&["web", "--dump-config", "task"]), 1);
    }

    #[test]
    fn plugin_forwards_after_the_profile_and_help_wins_before_a_positional() {
        assert_eq!(
            parse(&["plugin", "--profile", "tui", "add", "--help"]).expect("forward"),
            Invocation::Plugin {
                profile: "tui".to_owned(),
                args: vec!["add".to_owned(), "--help".to_owned()],
            }
        );
        assert_eq!(
            parse(&[
                "plugin",
                "--profile",
                "tui",
                "--filter",
                "x",
                "--profile",
                "y",
                "add",
                "z"
            ])
            .expect("filter"),
            Invocation::Plugin {
                profile: "tui".to_owned(),
                args: vec![
                    "--filter".to_owned(),
                    "x".to_owned(),
                    "--profile".to_owned(),
                    "y".to_owned(),
                    "add".to_owned(),
                    "z".to_owned(),
                ],
            }
        );
        let help = parse(&[
            "plugin",
            "--profile",
            "tui",
            "--filter",
            "x",
            "add",
            "--help",
        ])
        .expect_err("help in the unknown tail");
        assert_eq!(help.code, 0);
        assert!(
            help.stdout
                .contains("Usage: dsh plugin [options] [args...]")
        );
        assert_eq!(code(&["plugin", "--profile", "tui"]), 1);
        assert_eq!(code(&["plugin", "add", "x"]), 1);
        assert_eq!(
            parse_dsh_args(
                &["plugin", "--profile", "Desktop", "add", "example-plugin"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
                "1.2.3",
                true,
            )
            .expect("desktop plugin"),
            Invocation::Plugin {
                profile: "desktop".to_owned(),
                args: vec!["add".to_owned(), "example-plugin".to_owned()],
            }
        );
        assert_eq!(code(&["plugin", "--profile", "desktop", "add", "x"]), 1);
    }

    #[test]
    fn dumps_are_mutually_exclusive_and_a_positional_prompt_is_not_a_profile() {
        match parse(&["--profile", "web", "--dump-config"]).expect("dump") {
            Invocation::DumpConfig {
                profile,
                default_only,
                ..
            } => {
                assert_eq!(profile, "web");
                assert!(!default_only);
            }
            other => panic!("{other:?}"),
        }
        match parse(&["web", "--dump-default-config"]).expect("default") {
            Invocation::DumpConfig { default_only, .. } => assert!(default_only),
            other => panic!("{other:?}"),
        }
        match parse(&[
            "rescue",
            "--from-default-profile",
            "web",
            "--patch",
            "first.yml",
            "--dump-config-schema",
            "--patch",
            "second.json",
        ])
        .expect("schema")
        {
            Invocation::DumpSchema {
                patches,
                from_default,
                ..
            } => {
                assert_eq!(
                    patches,
                    vec!["first.yml".to_owned(), "second.json".to_owned()]
                );
                assert_eq!(from_default.as_deref(), Some("web"));
            }
            other => panic!("{other:?}"),
        }
        match parse(&["web", "--port", "8080", "--dump-config-schema"]).expect("app owns the flag")
        {
            Invocation::Profile { args, .. } => {
                assert_eq!(
                    args,
                    vec![
                        "--port".to_owned(),
                        "8080".to_owned(),
                        "--dump-config-schema".to_owned()
                    ]
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            girder_handoff(&["list files".to_owned()], "1.2.3"),
            Handoff::Passthrough
        ));
        assert!(matches!(
            girder_handoff(&["serve".to_owned()], "1.2.3"),
            Handoff::Passthrough
        ));
        assert!(matches!(
            girder_handoff(&["plugin".to_owned(), "@scope/name".to_owned()], "1.2.3"),
            Handoff::Passthrough
        ));
    }
}

//! Host half of open-in-app: catalog resolution, desktop icon lookup, and detached launch.
//!
//! Mirrors upstream `packages/host/open-in-app/src/{catalog,resolver,icons,index}.ts`:
//! - Resolves installed applications lazily once per host lifetime (empty under SSH).
//! - Serves `GET /open-in-app/apps`, `GET /open-in-app/icon/<id>`, and `POST /open-in-app/open`.
//! - Launches applications detached with a credential-scrubbed environment (`*KEY*`, `*SECRET*`,
//!   `*TOKEN*`, and `ELECTRON_RUN_AS_NODE` removed) and retries once after refreshing a stale
//!   entry when spawn returns `NotFound` (`ENOENT`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::OnceCell;

const PATH_TOKEN: &str = "{path}";
const DEFAULT_LAUNCH_WATCH_MS: u64 = 150;

/// One extracted icon payload and its HTTP `Content-Type`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenInAppIcon {
    /// Raw PNG or SVG bytes.
    pub bytes: Vec<u8>,
    /// Either `image/png` or `image/svg+xml`.
    pub content_type: &'static str,
}

/// How a resolved application launches a workspace directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenInAppLaunch {
    /// Spawn `command` with `args` (where `{path}` is replaced or path is appended).
    Argv { command: String, args: Vec<String> },
    /// Open using the OS shell path opener (`open <path>` on macOS).
    ShellOpen,
}

/// Verified launcher and icon metadata for one catalog app.
#[derive(Clone, Debug)]
pub struct ResolvedApp {
    /// Stable catalog identifier.
    pub id: &'static str,
    /// Primary verified launch strategy.
    pub launch: OpenInAppLaunch,
    /// Optional fallback launch strategy (e.g. macOS `.app` bundle launch).
    pub fallback_launch: Option<OpenInAppLaunch>,
    /// XDG desktop entry id for Linux icon lookup.
    pub desktop_id: Option<&'static str>,
    /// macOS `.app` bundle path for icon extraction.
    pub mac_bundle_path: Option<PathBuf>,
}

/// Result of attempting to launch a resolved application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// Process stayed alive past the early-failure watch window or exited 0.
    Launched,
    /// Executable vanished (`ENOENT`), signaling stale cached resolution.
    Missing,
    /// Executable failed to spawn or exited non-zero inside the watch window.
    Failed,
}

/// Injectable host environment facts so resolution and launch are unit-testable.
#[derive(Clone, Debug)]
pub struct HostFacts {
    /// Platform name matching Node's `process.platform` (`"linux"`, `"darwin"`, `"win32"`).
    pub platform: String,
    /// Whether the harness was launched through SSH.
    pub ssh: bool,
    /// Effective environment variables.
    pub env: BTreeMap<String, String>,
    /// User home directory.
    pub home: PathBuf,
    /// macOS bundle roots.
    pub application_roots: Vec<PathBuf>,
    /// Early-failure watch window duration.
    pub launch_watch: Duration,
}

impl HostFacts {
    /// Reads live facts from the current process environment.
    #[must_use]
    pub fn from_process() -> Self {
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let ssh = launched_through_ssh(&env);
        let home = env
            .get("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let platform = match std::env::consts::OS {
            "macos" => "darwin".to_owned(),
            "windows" => "win32".to_owned(),
            other => other.to_owned(),
        };
        let application_roots = vec![PathBuf::from("/Applications"), home.join("Applications")];
        Self {
            platform,
            ssh,
            env,
            home,
            application_roots,
            launch_watch: Duration::from_millis(DEFAULT_LAUNCH_WATCH_MS),
        }
    }
}

/// Returns `true` when SSH session variables are present and non-empty.
#[must_use]
pub fn launched_through_ssh(env: &BTreeMap<String, String>) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|key| env.get(*key).is_some_and(|value| !value.is_empty()))
}

/// Builds a credential-scrubbed environment with `ELECTRON_RUN_AS_NODE` removed.
#[must_use]
pub fn scrubbed_launch_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(key, _)| {
            let upper = key.to_ascii_uppercase();
            upper != "ELECTRON_RUN_AS_NODE"
                && !upper.contains("KEY")
                && !upper.contains("SECRET")
                && !upper.contains("TOKEN")
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Stateful host service caching resolved apps and extracted icons.
pub struct OpenInAppService {
    facts: HostFacts,
    resolved: OnceCell<Mutex<BTreeMap<usize, ResolvedApp>>>,
    icons: Mutex<HashMap<String, Option<OpenInAppIcon>>>,
}

impl std::fmt::Debug for OpenInAppService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenInAppService")
            .field("platform", &self.facts.platform)
            .field("ssh", &self.facts.ssh)
            .finish_non_exhaustive()
    }
}

impl OpenInAppService {
    /// Creates a new service reading host facts from the current process.
    #[must_use]
    pub fn from_process() -> Arc<Self> {
        Self::with_facts(HostFacts::from_process())
    }

    /// Creates a new service with explicit host facts (primarily for tests).
    #[must_use]
    pub fn with_facts(facts: HostFacts) -> Arc<Self> {
        Arc::new(Self {
            facts,
            resolved: OnceCell::new(),
            icons: Mutex::new(HashMap::new()),
        })
    }

    async fn availability(&self) -> &Mutex<BTreeMap<usize, ResolvedApp>> {
        self.resolved
            .get_or_init(|| async {
                let facts = self.facts.clone();
                tokio::task::spawn_blocking(move || resolve_all(&facts))
                    .await
                    .unwrap_or_default()
            })
            .await
    }

    /// Returns available application ids in catalog menu order.
    pub async fn available_apps(&self) -> Vec<String> {
        let map = self.availability().await;
        let guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.values().map(|app| app.id.to_owned()).collect()
    }

    /// Returns the icon for `id`, caching both hits and misses.
    pub async fn icon(&self, id: &str) -> Option<OpenInAppIcon> {
        let Some((catalog_idx, resolved)) = self.find_resolved(id).await else {
            return None;
        };
        let _ = catalog_idx;
        if let Some(cached) = self
            .icons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
        {
            return cached;
        }
        let facts = self.facts.clone();
        let extracted = tokio::task::spawn_blocking(move || extract_icon(&resolved, &facts))
            .await
            .ok()
            .flatten();
        self.icons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned(), extracted.clone());
        extracted
    }

    /// Checks whether `id` is currently a resolved available app.
    pub async fn is_available(&self, id: &str) -> bool {
        self.find_resolved(id).await.is_some()
    }

    /// Launches `id` pointing at existing absolute directory `dir`, refreshing stale ENOENT once.
    pub async fn open(&self, id: &str, dir: &Path) -> LaunchOutcome {
        let Some((idx, resolved)) = self.find_resolved(id).await else {
            return LaunchOutcome::Failed;
        };
        let facts = self.facts.clone();
        let dir_buf = dir.to_path_buf();
        let outcome =
            tokio::task::spawn_blocking(move || launch_resolved(&resolved, &dir_buf, &facts))
                .await
                .unwrap_or(LaunchOutcome::Failed);
        if outcome != LaunchOutcome::Missing {
            return outcome;
        }
        let Some(fresh) = self.refresh_entry(idx).await else {
            return LaunchOutcome::Failed;
        };
        let facts = self.facts.clone();
        let dir_buf = dir.to_path_buf();
        tokio::task::spawn_blocking(move || launch_resolved(&fresh, &dir_buf, &facts))
            .await
            .unwrap_or(LaunchOutcome::Failed)
    }

    async fn find_resolved(&self, id: &str) -> Option<(usize, ResolvedApp)> {
        let map = self.availability().await;
        let guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .iter()
            .find(|(_, app)| app.id == id)
            .map(|(idx, app)| (*idx, app.clone()))
    }

    async fn refresh_entry(&self, idx: usize) -> Option<ResolvedApp> {
        let spec = CATALOG.get(idx)?;
        let facts = self.facts.clone();
        let fresh = tokio::task::spawn_blocking(move || resolve_spec(spec, &facts))
            .await
            .ok()
            .flatten();
        self.icons
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(spec.id);
        let map = self.availability().await;
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(app) = &fresh {
            guard.insert(idx, app.clone());
        } else {
            guard.remove(&idx);
        }
        fresh
    }
}

#[derive(Clone, Copy)]
enum Locator<'a> {
    Cli {
        name: &'a str,
        args: &'a [&'a str],
        requires_desktop: bool,
    },
    File {
        candidates: &'a [&'a str],
        args: &'a [&'a str],
    },
    Desktop {
        desktop_id: &'a str,
        args: &'a [&'a str],
    },
    MacApp {
        bundles: &'a [&'a str],
    },
    Xcode,
    MacFixed {
        command: &'a str,
        args: &'a [&'a str],
        shell_open: bool,
        icon_bundle: &'a str,
    },
}

#[derive(Clone, Copy)]
struct CatalogEntry {
    id: &'static str,
    darwin: &'static [Locator<'static>],
    linux: &'static [Locator<'static>],
    linux_desktop_id: Option<&'static str>,
}

const fn open_in_app_catalog_count() -> usize {
    CATALOG.len()
}

macro_rules! jb {
    ($id:literal, $cli:literal, $toolbox:literal, [$($bundle:literal),+ $(,)?]) => {
        CatalogEntry {
            id: $id,
            darwin: &[Locator::MacApp { bundles: &[$($bundle),+] }],
            linux: &[
                Locator::Cli { name: $cli, args: &[], requires_desktop: false },
                Locator::File { candidates: &[$toolbox], args: &[] },
            ],
            linux_desktop_id: None,
        }
    };
}

const CATALOG: &[CatalogEntry] = &[
    CatalogEntry {
        id: "finder",
        darwin: &[Locator::MacFixed {
            command: "",
            args: &[],
            shell_open: true,
            icon_bundle: "/System/Library/CoreServices/Finder.app",
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "filemanager",
        darwin: &[],
        linux: &[Locator::Cli {
            name: "xdg-open",
            args: &[],
            requires_desktop: true,
        }],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "cursor",
        darwin: &[Locator::MacApp {
            bundles: &["Cursor.app"],
        }],
        linux: &[Locator::Cli {
            name: "cursor",
            args: &[],
            requires_desktop: false,
        }],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "vscode",
        darwin: &[Locator::MacApp {
            bundles: &["Visual Studio Code.app"],
        }],
        linux: &[Locator::Cli {
            name: "code",
            args: &[],
            requires_desktop: false,
        }],
        linux_desktop_id: Some("code"),
    },
    CatalogEntry {
        id: "vscodeinsiders",
        darwin: &[Locator::MacApp {
            bundles: &["Visual Studio Code - Insiders.app"],
        }],
        linux: &[Locator::Cli {
            name: "code-insiders",
            args: &[],
            requires_desktop: false,
        }],
        linux_desktop_id: Some("code-insiders"),
    },
    CatalogEntry {
        id: "windsurf",
        darwin: &[Locator::MacApp {
            bundles: &["Windsurf.app"],
        }],
        linux: &[Locator::Cli {
            name: "windsurf",
            args: &[],
            requires_desktop: false,
        }],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "zed",
        darwin: &[Locator::MacApp {
            bundles: &["Zed.app", "Zed Preview.app"],
        }],
        linux: &[
            Locator::Cli {
                name: "zed",
                args: &[],
                requires_desktop: false,
            },
            Locator::Desktop {
                desktop_id: "dev.zed.Zed",
                args: &[],
            },
        ],
        linux_desktop_id: Some("dev.zed.Zed"),
    },
    CatalogEntry {
        id: "sublimetext",
        darwin: &[Locator::MacApp {
            bundles: &["Sublime Text.app"],
        }],
        linux: &[Locator::Cli {
            name: "subl",
            args: &[],
            requires_desktop: false,
        }],
        linux_desktop_id: Some("sublime_text"),
    },
    CatalogEntry {
        id: "xcode",
        darwin: &[Locator::Xcode],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "androidstudio",
        darwin: &[Locator::MacApp {
            bundles: &["Android Studio.app"],
        }],
        linux: &[
            Locator::Cli {
                name: "studio",
                args: &[],
                requires_desktop: false,
            },
            Locator::File {
                candidates: &[
                    "~/.local/share/JetBrains/Toolbox/scripts/studio",
                    "/opt/android-studio/bin/studio.sh",
                ],
                args: &[],
            },
        ],
        linux_desktop_id: None,
    },
    jb!(
        "intellij",
        "idea",
        "~/.local/share/JetBrains/Toolbox/scripts/idea",
        [
            "IntelliJ IDEA.app",
            "IntelliJ IDEA Ultimate.app",
            "IntelliJ IDEA CE.app"
        ]
    ),
    jb!(
        "pycharm",
        "pycharm",
        "~/.local/share/JetBrains/Toolbox/scripts/pycharm",
        [
            "PyCharm.app",
            "PyCharm Professional.app",
            "PyCharm CE.app",
            "PyCharm Community.app"
        ]
    ),
    jb!(
        "webstorm",
        "webstorm",
        "~/.local/share/JetBrains/Toolbox/scripts/webstorm",
        ["WebStorm.app"]
    ),
    jb!(
        "phpstorm",
        "phpstorm",
        "~/.local/share/JetBrains/Toolbox/scripts/phpstorm",
        ["PhpStorm.app"]
    ),
    jb!(
        "goland",
        "goland",
        "~/.local/share/JetBrains/Toolbox/scripts/goland",
        ["GoLand.app"]
    ),
    jb!(
        "rider",
        "rider",
        "~/.local/share/JetBrains/Toolbox/scripts/rider",
        ["Rider.app", "JetBrains Rider.app"]
    ),
    jb!(
        "rustrover",
        "rustrover",
        "~/.local/share/JetBrains/Toolbox/scripts/rustrover",
        ["RustRover.app"]
    ),
    CatalogEntry {
        id: "fork",
        darwin: &[Locator::MacApp {
            bundles: &["Fork.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "sourcetree",
        darwin: &[Locator::MacApp {
            bundles: &["Sourcetree.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "github",
        darwin: &[Locator::MacApp {
            bundles: &["GitHub Desktop.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "tower",
        darwin: &[Locator::MacApp {
            bundles: &["Tower.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "gitkraken",
        darwin: &[Locator::MacApp {
            bundles: &["GitKraken.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "smartgit",
        darwin: &[Locator::MacApp {
            bundles: &["SmartGit.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "sublimemerge",
        darwin: &[Locator::MacApp {
            bundles: &["Sublime Merge.app"],
        }],
        linux: &[Locator::Cli {
            name: "smerge",
            args: &[],
            requires_desktop: false,
        }],
        linux_desktop_id: Some("sublime_merge"),
    },
    CatalogEntry {
        id: "ghostty",
        darwin: &[Locator::MacApp {
            bundles: &["Ghostty.app"],
        }],
        linux: &[
            Locator::Cli {
                name: "ghostty",
                args: &["--working-directory={path}"],
                requires_desktop: false,
            },
            Locator::Desktop {
                desktop_id: "com.mitchellh.ghostty",
                args: &["--working-directory={path}"],
            },
        ],
        linux_desktop_id: Some("com.mitchellh.ghostty"),
    },
    CatalogEntry {
        id: "warp",
        darwin: &[Locator::MacApp {
            bundles: &["Warp.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "iterm",
        darwin: &[Locator::MacApp {
            bundles: &["iTerm.app"],
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "kitty",
        darwin: &[Locator::MacApp {
            bundles: &["kitty.app"],
        }],
        linux: &[
            Locator::Cli {
                name: "kitty",
                args: &["--directory"],
                requires_desktop: false,
            },
            Locator::Desktop {
                desktop_id: "kitty",
                args: &["--directory"],
            },
        ],
        linux_desktop_id: Some("kitty"),
    },
    CatalogEntry {
        id: "terminal",
        darwin: &[Locator::MacFixed {
            command: "open",
            args: &["-a", "Terminal"],
            shell_open: false,
            icon_bundle: "/System/Applications/Utilities/Terminal.app",
        }],
        linux: &[],
        linux_desktop_id: None,
    },
    CatalogEntry {
        id: "gnometerminal",
        darwin: &[],
        linux: &[
            Locator::Cli {
                name: "gnome-terminal",
                args: &["--working-directory={path}"],
                requires_desktop: false,
            },
            Locator::Desktop {
                desktop_id: "org.gnome.Terminal",
                args: &["--working-directory={path}"],
            },
        ],
        linux_desktop_id: Some("org.gnome.Terminal"),
    },
    CatalogEntry {
        id: "konsole",
        darwin: &[],
        linux: &[
            Locator::Cli {
                name: "konsole",
                args: &["--workdir"],
                requires_desktop: false,
            },
            Locator::Desktop {
                desktop_id: "org.kde.konsole",
                args: &["--workdir"],
            },
        ],
        linux_desktop_id: Some("org.kde.konsole"),
    },
];

// Keep catalog count checkable at compile time.
const _: usize = open_in_app_catalog_count();

fn resolve_all(facts: &HostFacts) -> Mutex<BTreeMap<usize, ResolvedApp>> {
    let mut map = BTreeMap::new();
    if facts.ssh {
        return Mutex::new(map);
    }
    for (idx, entry) in CATALOG.iter().enumerate() {
        if let Some(resolved) = resolve_spec(entry, facts) {
            map.insert(idx, resolved);
        }
    }
    Mutex::new(map)
}

fn has_linux_desktop(env: &BTreeMap<String, String>) -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP"]
        .iter()
        .any(|key| env.get(*key).is_some_and(|v| !v.is_empty()))
}

fn resolve_spec(entry: &CatalogEntry, facts: &HostFacts) -> Option<ResolvedApp> {
    let locators = match facts.platform.as_str() {
        "darwin" => entry.darwin,
        "linux" => entry.linux,
        _ => return None,
    };
    for locator in locators {
        match *locator {
            Locator::Cli {
                name,
                args,
                requires_desktop,
            } => {
                if requires_desktop && !has_linux_desktop(&facts.env) {
                    continue;
                }
                if let Some(resolved) = resolve_executable(name, &facts.env) {
                    return Some(ResolvedApp {
                        id: entry.id,
                        launch: OpenInAppLaunch::Argv {
                            command: resolved.to_string_lossy().into_owned(),
                            args: args.iter().map(|s| (*s).to_owned()).collect(),
                        },
                        fallback_launch: None,
                        desktop_id: entry.linux_desktop_id,
                        mac_bundle_path: None,
                    });
                }
            }
            Locator::File { candidates, args } => {
                for candidate in candidates {
                    let expanded = expand_candidate(candidate, facts);
                    if is_executable_file(&expanded) {
                        return Some(ResolvedApp {
                            id: entry.id,
                            launch: OpenInAppLaunch::Argv {
                                command: expanded.to_string_lossy().into_owned(),
                                args: args.iter().map(|s| (*s).to_owned()).collect(),
                            },
                            fallback_launch: None,
                            desktop_id: entry.linux_desktop_id,
                            mac_bundle_path: None,
                        });
                    }
                }
            }
            Locator::Desktop { desktop_id, args } => {
                if let Some(fields) = find_desktop_entry(desktop_id, facts) {
                    let candidate = fields
                        .try_exec
                        .as_deref()
                        .or_else(|| fields.exec_first_token());
                    if let Some(cmd) = candidate {
                        let resolved = if Path::new(cmd).is_absolute() {
                            is_executable_file(Path::new(cmd)).then(|| PathBuf::from(cmd))
                        } else {
                            resolve_executable(cmd, &facts.env)
                        };
                        if let Some(exec_path) = resolved {
                            return Some(ResolvedApp {
                                id: entry.id,
                                launch: OpenInAppLaunch::Argv {
                                    command: exec_path.to_string_lossy().into_owned(),
                                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                                },
                                fallback_launch: None,
                                desktop_id: entry.linux_desktop_id.or(Some(desktop_id)),
                                mac_bundle_path: None,
                            });
                        }
                    }
                }
            }
            Locator::MacApp { bundles } => {
                for bundle in bundles {
                    for root in &facts.application_roots {
                        let bundle_path = root.join(bundle);
                        if bundle_path.is_dir() {
                            let bundle_str = bundle_path.to_string_lossy().into_owned();
                            return Some(ResolvedApp {
                                id: entry.id,
                                launch: OpenInAppLaunch::Argv {
                                    command: "open".to_owned(),
                                    args: vec!["-a".to_owned(), bundle_str],
                                },
                                fallback_launch: None,
                                desktop_id: None,
                                mac_bundle_path: Some(bundle_path),
                            });
                        }
                    }
                }
            }
            Locator::Xcode => {
                if let Some(bundle_path) = resolve_xcode_bundle() {
                    let bundle_str = bundle_path.to_string_lossy().into_owned();
                    return Some(ResolvedApp {
                        id: entry.id,
                        launch: OpenInAppLaunch::Argv {
                            command: "open".to_owned(),
                            args: vec!["-a".to_owned(), bundle_str],
                        },
                        fallback_launch: None,
                        desktop_id: None,
                        mac_bundle_path: Some(bundle_path),
                    });
                }
            }
            Locator::MacFixed {
                command,
                args,
                shell_open,
                icon_bundle,
            } => {
                let launch = if shell_open {
                    OpenInAppLaunch::ShellOpen
                } else {
                    OpenInAppLaunch::Argv {
                        command: command.to_owned(),
                        args: args.iter().map(|s| (*s).to_owned()).collect(),
                    }
                };
                return Some(ResolvedApp {
                    id: entry.id,
                    launch,
                    fallback_launch: None,
                    desktop_id: None,
                    mac_bundle_path: Some(PathBuf::from(icon_bundle)),
                });
            }
        }
    }
    None
}

fn resolve_xcode_bundle() -> Option<PathBuf> {
    let output = Command::new("xcode-select")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let dev_dir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let mut cur = Some(dev_dir.as_path());
    while let Some(path) = cur {
        if path.extension().is_some_and(|ext| ext == "app") && path.is_dir() {
            return Some(path.to_path_buf());
        }
        cur = path.parent();
    }
    None
}

fn expand_candidate(raw: &str, facts: &HostFacts) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        return facts.home.join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_executable(name: &str, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable_file(&p).then_some(p);
    }
    let path_var = env.get("PATH")?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

struct DesktopEntry {
    try_exec: Option<String>,
    exec: Option<String>,
    icon: Option<String>,
}

impl DesktopEntry {
    fn exec_first_token(&self) -> Option<&str> {
        self.exec
            .as_deref()
            .and_then(|line| line.split_whitespace().next())
    }
}

fn xdg_data_directories(facts: &HostFacts) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data_home = facts
        .env
        .get("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| facts.home.join(".local/share"));
    dirs.push(data_home);
    if let Some(data_dirs) = facts.env.get("XDG_DATA_DIRS").filter(|v| !v.is_empty()) {
        for part in std::env::split_paths(data_dirs) {
            if !dirs.contains(&part) {
                dirs.push(part);
            }
        }
    } else {
        for default in ["/usr/local/share", "/usr/share"] {
            let p = PathBuf::from(default);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    dirs
}

fn find_desktop_entry(desktop_id: &str, facts: &HostFacts) -> Option<DesktopEntry> {
    let filename = if desktop_id.ends_with(".desktop") {
        desktop_id.to_owned()
    } else {
        format!("{desktop_id}.desktop")
    };
    for data_dir in xdg_data_directories(facts) {
        let path = data_dir.join("applications").join(&filename);
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut in_entry = false;
        let mut try_exec = None;
        let mut exec = None;
        let mut icon = None;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                in_entry = line == "[Desktop Entry]";
                continue;
            }
            if !in_entry {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                let value = value.trim().to_owned();
                match key {
                    "TryExec" => try_exec = Some(value),
                    "Exec" => exec = Some(value),
                    "Icon" => icon = Some(value),
                    _ => {}
                }
            }
        }
        return Some(DesktopEntry {
            try_exec,
            exec,
            icon,
        });
    }
    None
}

fn extract_icon(resolved: &ResolvedApp, facts: &HostFacts) -> Option<OpenInAppIcon> {
    if facts.platform == "linux" {
        let desktop_id = resolved.desktop_id?;
        let entry = find_desktop_entry(desktop_id, facts)?;
        let icon_name = entry.icon.filter(|s| !s.is_empty())?;
        return find_linux_icon(&icon_name, &xdg_data_directories(facts));
    }
    if facts.platform == "darwin"
        && let Some(bundle_path) = &resolved.mac_bundle_path
    {
        return extract_mac_icon(bundle_path);
    }
    None
}

fn extract_mac_icon(bundle_path: &Path) -> Option<OpenInAppIcon> {
    let info_plist = bundle_path.join("Contents/Info.plist");
    if !info_plist.is_file() {
        return None;
    }
    let output = Command::new("plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&info_plist)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let plist: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let icon_name = plist
        .get("CFBundleIconFile")
        .or_else(|| plist.get("CFBundleIconName"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    if icon_name.is_empty() {
        return None;
    }
    let filename = if icon_name.ends_with(".icns") {
        icon_name.to_owned()
    } else {
        format!("{icon_name}.icns")
    };
    let icns_path = bundle_path.join("Contents/Resources").join(filename);
    if !icns_path.is_file() {
        return None;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let out_file =
        std::env::temp_dir().join(format!("girder-icon-{}-{stamp}.png", std::process::id()));
    let sips_ok = Command::new("sips")
        .args(["-s", "format", "png", "-z", "128", "128"])
        .arg(&icns_path)
        .arg("--out")
        .arg(&out_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let bytes = if sips_ok {
        std::fs::read(&out_file).ok()
    } else {
        None
    };
    let _ = std::fs::remove_file(&out_file);
    bytes.map(|bytes| OpenInAppIcon {
        bytes,
        content_type: "image/png",
    })
}

fn find_linux_icon(icon_name: &str, data_dirs: &[PathBuf]) -> Option<OpenInAppIcon> {
    let direct = Path::new(icon_name);
    if direct.is_absolute() {
        return read_icon_file(direct);
    }
    const SIZES: &[&str] = &["128x128", "64x64", "256x256", "48x48", "32x32", "scalable"];
    for dir in data_dirs {
        for size in SIZES {
            for ext in ["png", "svg"] {
                let candidate = dir
                    .join("icons/hicolor")
                    .join(size)
                    .join("apps")
                    .join(format!("{icon_name}.{ext}"));
                if let Some(icon) = read_icon_file(&candidate) {
                    return Some(icon);
                }
            }
        }
        for ext in ["png", "svg"] {
            let candidate = dir.join("pixmaps").join(format!("{icon_name}.{ext}"));
            if let Some(icon) = read_icon_file(&candidate) {
                return Some(icon);
            }
        }
    }
    None
}

fn read_icon_file(path: &Path) -> Option<OpenInAppIcon> {
    let content_type = match path.extension().and_then(|e| e.to_str()) {
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        _ => return None,
    };
    let bytes = std::fs::read(path).ok()?;
    Some(OpenInAppIcon {
        bytes,
        content_type,
    })
}

fn launch_resolved(resolved: &ResolvedApp, target_dir: &Path, facts: &HostFacts) -> LaunchOutcome {
    let primary = attempt_launch(&resolved.launch, target_dir, facts);
    if primary != LaunchOutcome::Failed {
        return primary;
    }
    if let Some(fallback) = &resolved.fallback_launch {
        return attempt_launch(fallback, target_dir, facts);
    }
    primary
}

fn substitute_args(args: &[String], target_dir: &Path) -> Vec<String> {
    let target = target_dir.to_string_lossy();
    let mut replaced = false;
    let mut out = Vec::with_capacity(args.len() + 1);
    for arg in args {
        if arg.contains(PATH_TOKEN) {
            out.push(arg.replace(PATH_TOKEN, &target));
            replaced = true;
        } else {
            out.push(arg.clone());
        }
    }
    if !replaced {
        out.push(target.into_owned());
    }
    out
}

fn attempt_launch(launch: &OpenInAppLaunch, target_dir: &Path, facts: &HostFacts) -> LaunchOutcome {
    let (command, argv): (&str, Vec<String>) = match launch {
        OpenInAppLaunch::Argv { command, args } => {
            (command.as_str(), substitute_args(args, target_dir))
        }
        OpenInAppLaunch::ShellOpen => {
            let cmd = if facts.platform == "darwin" {
                "open"
            } else {
                "xdg-open"
            };
            (cmd, vec![target_dir.to_string_lossy().into_owned()])
        }
    };
    let clean_env = scrubbed_launch_env(&facts.env);
    let mut cmd = Command::new(command);
    cmd.args(&argv)
        .env_clear()
        .envs(&clean_env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return LaunchOutcome::Missing;
        }
        Err(_) => return LaunchOutcome::Failed,
    };
    let deadline = Instant::now() + facts.launch_watch;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    LaunchOutcome::Launched
                } else {
                    LaunchOutcome::Failed
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return LaunchOutcome::Failed,
        }
    }
    // Reap detached child in the background so exited editors do not stay zombies.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    LaunchOutcome::Launched
}

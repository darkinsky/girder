//! Process-wide E2B Host world.
//!
//! Selection is explicit: `--e2b` or `GIRDER_E2B=1`. A present `E2B_API_KEY` does not select E2B.
//! When selected, file/search/bash/PTY/workspace RPC/LSP share one sandbox and the remote cwd.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use tokio::sync::Mutex;

use crate::core::scope::BoxFut;
use crate::core::tools::ToolRegistry;
use crate::e2b::mount::E2BMount;
use crate::e2b::pty::PtySpawn;
use crate::e2b::subprocess::SpawnSpec;
use crate::e2b::{Config, E2BError};
use crate::fs::FileSystem;
use crate::terminal::tool::TerminalLauncher;
use crate::terminal::{Launch, Shell, TerminalError};

static WORLD: OnceLock<std::sync::Mutex<Option<HostWorld>>> = OnceLock::new();

fn world_slot() -> &'static std::sync::Mutex<Option<HostWorld>> {
    WORLD.get_or_init(|| std::sync::Mutex::new(None))
}

fn lock_world() -> std::sync::MutexGuard<'static, Option<HostWorld>> {
    world_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Documented E2B login home when the runtime cannot report `HOME`.
pub const DEFAULT_SANDBOX_HOME: &str = "/home/user";

/// Installed remote execution world.
#[derive(Clone, Debug)]
pub struct HostWorld {
    /// Shared mount.
    pub mount: E2BMount,
    /// Sandbox login home used by [`reads_sandbox`].
    pub sandbox_home: String,
    /// Host workspace spelling recorded at install. Only this Host path remaps to the remote cwd.
    pub host_workspace: PathBuf,
}

impl HostWorld {
    /// Remote cwd as a path.
    #[must_use]
    pub fn cwd_path(&self) -> PathBuf {
        PathBuf::from(self.mount.runtime.cwd())
    }

    /// Filesystem backend.
    #[must_use]
    pub fn filesystem(&self) -> Arc<dyn FileSystem> {
        Arc::new(self.mount.fs.clone())
    }

    /// Terminal launcher bound to this sandbox.
    #[must_use]
    pub fn terminal_launcher(&self) -> Arc<dyn TerminalLauncher> {
        Arc::new(E2BLauncher {
            mount: self.mount.clone(),
        })
    }
}

/// Whether the Host selected E2B via flag or `GIRDER_E2B`.
#[must_use]
pub fn selected_from_env(flag: bool) -> bool {
    if flag {
        return true;
    }
    matches!(
        std::env::var("GIRDER_E2B").ok().as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "on")
    )
}

/// Current world, if E2B was selected and mounted.
pub async fn current_world() -> Option<HostWorld> {
    current_world_blocking()
}

/// Snapshot used by sync registration sites after install.
#[must_use]
pub fn current_world_blocking() -> Option<HostWorld> {
    lock_world().clone()
}

/// Execution cwd: remote cwd when E2B is selected, otherwise `fallback`.
#[must_use]
pub fn execution_cwd(fallback: &Path) -> PathBuf {
    current_world_blocking()
        .map(|world| world.cwd_path())
        .unwrap_or_else(|| fallback.to_path_buf())
}

/// Installs E2B when selected. Fails startup on misconfiguration.
pub async fn install_from_cli(selected: bool) -> Result<Option<HostWorld>, E2BError> {
    if !selected_from_env(selected) {
        return Ok(None);
    }
    let mut config = Config::default();
    if let Ok(cwd) = std::env::var("E2B_CWD")
        && !cwd.is_empty()
    {
        config.cwd = cwd;
    }
    if let Ok(timeout) = std::env::var("E2B_TIMEOUT_MS")
        && !timeout.is_empty()
    {
        config.timeout_ms = timeout.parse::<f64>().unwrap_or(f64::NAN);
    }
    if let Ok(url) = std::env::var("E2B_API_URL")
        && !url.is_empty()
    {
        config.api_url = Some(url);
    }
    install_config(config).await.map(Some)
}

/// Installs a selected world from an explicit config. Used by Host startup and tests.
pub async fn install_config(config: Config) -> Result<HostWorld, E2BError> {
    let mount = crate::e2b::mount_selected(config)?;
    mount.warm().await?;
    let sandbox_home = probe_sandbox_home(&mount).await;
    let host_workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let world = HostWorld {
        mount,
        sandbox_home,
        host_workspace,
    };
    *lock_world() = Some(world.clone());
    Ok(world)
}

/// Documented home when the probe cannot name a directory the sandbox actually has.
fn documented_sandbox_home(cwd: &str) -> String {
    if let Some(rest) = cwd.strip_prefix("/home/")
        && let Some(name) = rest.split('/').next().filter(|name| !name.is_empty())
    {
        return format!("/home/{name}");
    }
    DEFAULT_SANDBOX_HOME.to_owned()
}

/// Asks the runtime for login `HOME`. Accepts it only when the sandbox filesystem
/// has that directory. The local mock runs Host `getent`, so it reports the Host
/// home; that path is absent from the sandbox and the documented default stays.
async fn probe_sandbox_home(mount: &E2BMount) -> String {
    let fallback = documented_sandbox_home(mount.runtime.cwd());
    let Ok(info) = mount.runtime.get_sandbox().await else {
        return fallback;
    };
    let Ok(raw) =
        crate::e2b::environment::read_remote_environment(mount.runtime.as_ref(), &info).await
    else {
        return fallback;
    };
    let Some(home) = home_from_environment(&raw) else {
        return fallback;
    };
    match mount.fs.exists(&home).await {
        Ok(true) => home,
        _ => fallback,
    }
}

fn home_from_environment(raw: &str) -> Option<String> {
    raw.split('\0').find_map(|entry| {
        entry
            .strip_prefix("HOME=")
            .filter(|home| home.starts_with('/') && !home.contains('\0'))
            .map(ToOwned::to_owned)
    })
}

/// Disposes the installed sandbox, if any.
///
/// # Errors
///
/// The sandbox delete or quiescence failure. Callers surface this the same way as other
/// process-shutdown errors.
pub async fn dispose_installed() -> Result<(), E2BError> {
    let world = lock_world().take();
    if let Some(world) = world {
        world.mount.dispose().await?;
    }
    Ok(())
}

/// Whether E2B is the current execution world.
#[must_use]
pub fn e2b_active() -> bool {
    current_world_blocking().is_some()
}

/// Desktop open requires a verified Host mapping. `E2BFileSystem` has none.
#[must_use]
pub fn has_verified_host_mapping() -> bool {
    current_world_blocking().is_none()
}

/// Runs an E2B future from a remaining sync caller.
pub fn block_on<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return tokio::task::block_in_place(|| handle.block_on(fut));
        }
        return std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(1)
                .build()
                .expect("e2b helper runtime")
                .block_on(fut)
        })
        .join()
        .expect("e2b helper thread");
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("e2b helper runtime")
        .block_on(fut)
}

/// Whether Host discovery should read `path` from the sandbox.
///
/// Workspace shelves under the remote cwd or sandbox home are sandbox paths.
/// Host-global skill and instruction roots stay on the Host. Model file tools do
/// not use this check: under E2B they operate on the sandbox filesystem except
/// for Host attachment objects.
#[must_use]
pub fn reads_sandbox(path: &Path) -> bool {
    let Some(world) = current_world_blocking() else {
        return false;
    };
    let spelled = path.to_string_lossy();
    if !spelled.starts_with('/') {
        return true;
    }
    let cwd = world.mount.runtime.cwd();
    under_root(&spelled, cwd)
        || under_root(&spelled, &world.sandbox_home)
        || under_root(&spelled, DEFAULT_SANDBOX_HOME)
        || under_root(&spelled, "/tmp")
        || spelled == "/"
}

/// Whether instruction discovery should treat `path` as a sandbox path.
///
/// [`reads_sandbox`] covers the remote cwd, sandbox home, and seam roots. Nested
/// AGENTS.md walks also visit ancestors of those roots, such as `/home` above
/// `/home/user`, and files in those ancestor directories such as `/home/AGENTS.md`.
/// Those paths stay in the sandbox world so a Host `/home` realpath cannot divert
/// containment. [`reads_sandbox`] itself stays narrow: Host homes such as
/// `/home/jacksonyhe` are not sandbox skill shelves.
#[must_use]
pub fn sandbox_instruction_path(path: &Path) -> bool {
    if reads_sandbox(path) {
        return true;
    }
    let Some(world) = current_world_blocking() else {
        return false;
    };
    let spelled = path.to_string_lossy();
    if !spelled.starts_with('/') {
        return true;
    }
    let cwd = world.mount.runtime.cwd();
    if ancestor_of(&spelled, cwd)
        || ancestor_of(&spelled, &world.sandbox_home)
        || ancestor_of(&spelled, DEFAULT_SANDBOX_HOME)
    {
        return true;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let parent = parent.to_string_lossy();
    ancestor_of(&parent, cwd)
        || ancestor_of(&parent, &world.sandbox_home)
        || ancestor_of(&parent, DEFAULT_SANDBOX_HOME)
        || parent == "/"
}

fn ancestor_of(ancestor: &str, descendant: &str) -> bool {
    let ancestor = ancestor.trim_end_matches('/');
    if ancestor.is_empty() {
        return descendant.starts_with('/');
    }
    descendant == ancestor || descendant.starts_with(&format!("{ancestor}/"))
}

/// Records a Host workspace spelling that should remap to the remote cwd.
///
/// Overlay registration passes the Host workspace. Sandbox paths are ignored so a
/// remote cwd is not treated as a Host remap source.
pub fn remember_host_workspace(workspace: &Path) {
    if !workspace.is_absolute() || reads_sandbox(workspace) {
        return;
    }
    if let Some(world) = lock_world().as_mut() {
        world.host_workspace = workspace.to_path_buf();
    }
}

/// Whether `path` is a Host workspace spelling that should remap to the remote cwd.
///
/// Absolute sandbox paths such as `/etc` stay in the sandbox. Discovery still uses
/// [`reads_sandbox`]; this check is only for execution cwd remapping.
#[must_use]
pub fn host_workspace_spelling(path: &Path) -> bool {
    let Some(world) = current_world_blocking() else {
        return false;
    };
    if reads_sandbox(path) {
        return false;
    }
    let spelled = path.to_string_lossy();
    if !spelled.starts_with('/') {
        return false;
    }
    under_root(&spelled, &world.host_workspace.to_string_lossy())
        || std::env::current_dir()
            .ok()
            .is_some_and(|cwd| under_root(&spelled, &cwd.to_string_lossy()))
}

/// Whether `path` is a Host-private attachment object.
///
/// Model tools may read these from the Host store. Every other model path stays
/// on the sandbox filesystem when E2B is selected.
#[must_use]
pub fn host_private_attachment(path: &Path) -> bool {
    let root = crate::attachment::file::environment_root();
    if path.starts_with(&root) {
        return true;
    }
    match (path.canonicalize(), root.canonicalize()) {
        (Ok(path), Ok(root)) => path.starts_with(root),
        _ => false,
    }
}

fn under_root(path: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return path == "/";
    }
    path == root || path.starts_with(&format!("{root}/"))
}

/// Reads sandbox text for a model-visible or Host discovery path.
pub async fn sandbox_read_to_string(path: &str) -> Result<String, E2BError> {
    let world = current_world()
        .await
        .ok_or_else(|| E2BError::Protocol("E2B is not selected".to_owned()))?;
    world.mount.fs.read_text_path(path).await
}

/// Reads sandbox bytes, refusing overflow.
pub async fn sandbox_read_bytes(path: &str, max_bytes: u64) -> Result<Vec<u8>, E2BError> {
    let world = current_world()
        .await
        .ok_or_else(|| E2BError::Protocol("E2B is not selected".to_owned()))?;
    let target = world
        .mount
        .fs
        .resolve_target(path, None)
        .await
        .map_err(|error| E2BError::Protocol(error.to_string()))?;
    world
        .mount
        .fs
        .read_bytes_limited(&target, max_bytes, None)
        .await
        .map_err(|error| E2BError::Protocol(error.to_string()))
}

/// Canonical remote path, or the lexical spelling when the target is missing.
pub async fn sandbox_canonical(path: &str) -> String {
    let Some(world) = current_world().await else {
        return path.to_owned();
    };
    match world.mount.fs.resolve_target(path, None).await {
        Ok(target) => crate::e2b::E2BFileSystem::process_path(&target).to_owned(),
        Err(_) => world
            .mount
            .fs
            .resolve_display(path, None)
            .unwrap_or_else(|_| path.to_owned()),
    }
}

/// Re-registers the local workspace tools against the remote cwd.
///
/// Schemas, policy, and result shapes stay those of the local tools. File and command IO
/// follow the selected E2B world inside those tools. Bash is left as registered so a
/// persistent-shell or jobs-aware local bash is not replaced by a thinner tool.
pub fn overlay_tools(tools: &ToolRegistry, workspace: PathBuf) {
    if current_world_blocking().is_none() {
        return;
    }
    remember_host_workspace(&workspace);
    let cwd = crate::e2b::tool_io::execution_path(&workspace);
    tools.register(crate::fs::file_tools::read_tool(cwd.clone()));
    tools.register(crate::fs::file_tools::write_tool(cwd.clone()));
    tools.register(crate::fs::file_tools::edit_tool(cwd.clone()));
    tools.register(crate::fs::file_tools::patch_tool(cwd.clone()));
    tools.register(crate::fs::search_tools::glob_tool(cwd.clone()));
    tools.register(crate::fs::search_tools::grep_tool(cwd));
}

struct E2BLauncher {
    mount: E2BMount,
}

impl TerminalLauncher for E2BLauncher {
    fn launch(&self, spec: Launch) -> BoxFut<Result<Arc<dyn Shell>, String>> {
        let mount = self.mount.clone();
        Box::pin(async move {
            let program = spec.shell.clone().unwrap_or_else(|| "/bin/bash".to_owned());
            let resolved = mount
                .subprocess
                .resolve_executable(&program, None)
                .await
                .map_err(|error| error.to_string())?;
            let argv = vec![resolved];
            let pty = mount
                .subprocess
                .spawn_terminal(PtySpawn {
                    argv,
                    command: String::new(),
                    cols: spec.size.columns,
                    rows: spec.size.rows,
                    cwd: spec
                        .cwd
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned())
                        .or_else(|| Some(mount.runtime.cwd().to_owned())),
                    ..PtySpawn::default()
                })
                .await
                .map_err(|error| error.to_string())?;
            Ok(Arc::new(E2BShell {
                pty: Arc::new(Mutex::new(pty)),
            }) as Arc<dyn Shell>)
        })
    }
}

struct E2BShell {
    pty: Arc<Mutex<crate::e2b::pty::E2BPty>>,
}

impl Shell for E2BShell {
    fn write(&self, input: &str) -> BoxFut<Result<(), TerminalError>> {
        let pty = Arc::clone(&self.pty);
        let input = input.as_bytes().to_vec();
        Box::pin(async move {
            pty.lock()
                .await
                .send_input(&input)
                .await
                .map_err(|error| TerminalError::Spawn {
                    id: "e2b".to_owned(),
                    reason: error.to_string(),
                })
        })
    }

    fn read(&self, wait: std::time::Duration) -> BoxFut<Result<Option<String>, TerminalError>> {
        let pty = Arc::clone(&self.pty);
        Box::pin(async move {
            let deadline = std::time::Instant::now() + wait;
            loop {
                let data = pty.lock().await.data().await;
                if !data.is_empty() {
                    return Ok(Some(String::from_utf8_lossy(&data).into_owned()));
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
    }

    fn close(&self) -> BoxFut<Result<(), TerminalError>> {
        let pty = Arc::clone(&self.pty);
        Box::pin(async move {
            pty.lock()
                .await
                .terminate()
                .await
                .map_err(|error| TerminalError::Spawn {
                    id: "e2b".to_owned(),
                    reason: error.to_string(),
                })
        })
    }
}

/// Runs an LSP language server inside the selected sandbox.
pub async fn spawn_lsp(command: &str, args: &[String]) -> Result<SpawnSpec, E2BError> {
    let world = current_world()
        .await
        .ok_or_else(|| E2BError::Protocol("E2B is not selected".to_owned()))?;
    let resolved = world
        .mount
        .subprocess
        .resolve_executable(command, None)
        .await
        .unwrap_or_else(|_| command.to_owned());
    let mut argv = vec![resolved];
    argv.extend(args.iter().cloned());
    Ok(SpawnSpec {
        argv,
        cwd: Some(world.mount.runtime.cwd().to_owned()),
        stdin: None,
        grace_ms: 1_000,
        ..SpawnSpec::default()
    })
}

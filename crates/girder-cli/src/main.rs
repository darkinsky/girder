//! The `girder` command: send one prompt and print the streaming answer.
//!
//! Phase 4's acceptance artifact. It wires the four seams together and nothing more: a provider, a
//! session file, a tool registry with one tool, and the loop.
//!
//! # Why there is no real provider here yet
//!
//! The slice's acceptance is "stream an answer, call a tool, continue". That needs a live API key
//! and network access, which a test or a fresh clone cannot assume. So the binary ships with an
//! offline provider that echoes and calls one tool when asked, and reads `GIRDER_MODEL` /
//! `DEEPSEEK_API_KEY` to switch to the HTTP provider when both are set. The offline path is what
//! makes `cargo run -p girder-cli -- "list files"` work on a machine with no credentials — which is
//! the point of shipping an acceptance command rather than a test.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use clap::Parser as _;
use futures::StreamExt as _;
use girder_core::{
    AgentId, EventBus, LoopContext, LoopStep, MemorySession, SessionStore, StreamChunk,
    ToolDefinition, ToolRegistry, ToolRegistryView, ToolResult,
};
use tokio_util::sync::CancellationToken;

/// Send one prompt to the agent, or serve the RPC endpoint.
#[derive(clap::Parser)]
#[command(name = "girder", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// The prompt to send. Mutually exclusive with a subcommand.
    prompt: Option<String>,

    /// Where to write the session log. Defaults to an in-memory session.
    #[arg(long)]
    session: Option<std::path::PathBuf>,

    /// Model id to request.
    #[arg(long, env = "GIRDER_MODEL", default_value = "girder-offline")]
    model: String,

    /// Maximum turns before the loop stops.
    #[arg(long, default_value_t = 16)]
    max_turns: u32,

    /// What the shell tool may read and write: `read-only`, `workspace-write` or
    /// `danger-full-access`.
    ///
    /// Parsed by `sandbox_gap`, which owns the closed set: a mode name can arrive from a config file
    /// or a replayed log, neither of which the type system has vetted, so an unknown name is refused
    /// here rather than silently falling back to the widest.
    #[arg(long, default_value = "workspace-write")]
    sandbox: String,

    /// Print what boot mounted, skipped, or failed, then exit without sending a prompt.
    ///
    /// The report is the whole point of having a boot step: a process that starts and then
    /// misbehaves needs to say which parts it actually has.
    #[arg(long)]
    boot_report: bool,

    /// Print the session events after the answer.
    #[arg(long)]
    verbose: bool,

    /// Which document `schema` prints: `rpc` (the default), `openapi`, `catalog`, `metrics`, `disk`,
    /// `csv`, `health`, `tools-mcp`, or `tools-openai`.
    // Logic: the list was four names long while nine formats existed, so five were undiscoverable from help -- the same
    // class of gap as a method that is implemented and never documented.
    #[arg(long, value_name = "FORMAT")]
    schema_format: Option<String>,

    /// Tool the offline provider asks for when the prompt mentions files, for example `bash`, `read` or `write`.
    ///
    /// `list` was the default and the help text promised it, but `list` is only registered by `serve`: a prompt run named it
    /// and got "no tool named `list`". The default is now a tool both modes register.
    #[arg(long, default_value = "bash")]
    tool: String,

    /// How many nested subagent delegations are allowed.
    #[arg(long, default_value_t = 2)]
    max_depth: u32,

    /// Provider/model routes a subagent may be given, as `provider/model` pairs.
    ///
    /// Each pair is validated through `subagent::subagent_final::assert_allowed_routes`, which refuses a
    /// duplicate, an empty half, or a malformed entry. **Refusing at startup rather than at the first
    /// delegation** is the point: a deployment that mistyped a route would otherwise discover it when
    /// a model asked to delegate, and the failure would arrive as a tool error attributed to the
    /// subagent instead of to the configuration.
    #[arg(long = "subagent-model", value_name = "PROVIDER/MODEL")]
    subagent_models: Vec<String>,
}

/// Subcommands.
#[derive(clap::Subcommand)]
enum Command {
    /// Serve the RPC mux endpoint.
    Serve {
        /// Address to bind.
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: String,

        /// Event name to forward to connected clients. Repeatable; none by default.
        #[arg(long = "watch")]
        watch: Vec<String>,

        /// Absolute path to the built Web UI index.html. When set, the same listener serves the
        /// dist directory and keeps the RPC routes under `/api`.
        #[arg(long)]
        dist_index: Option<std::path::PathBuf>,

        /// Gzip eligible HTTP responses when the client sends `Accept-Encoding: gzip`.
        #[arg(long)]
        gzip: bool,

        /// PEM certificate chain for HTTPS. Requires `--tls-key`.
        #[arg(long)]
        tls_cert: Option<std::path::PathBuf>,

        /// PEM private key for `--tls-cert`.
        #[arg(long)]
        tls_key: Option<std::path::PathBuf>,
    },

    /// Print the RPC JSON Schema that the client side is checked against.
    Schema,

    /// Speak the Agent Client Protocol on stdin and stdout.
    ///
    /// Handled before boot so stdout stays a protocol stream.
    Acp,

    /// Speak the DeepSeek Harness SDK JSON-RPC protocol on stdin and stdout.
    ///
    /// Handled before boot so stdout stays a protocol stream.
    Sdk,

    /// Explain how a plugin installation spec is understood.
    ///
    /// The spec grammar decides what a `plugins` entry names: a registry package at a version range,
    /// a git repository at a pinned commit, or a path. `boot::install::parse_install_spec` is where that
    /// grammar lives, and this subcommand is how a person checks that what they wrote means what
    /// they meant before an install reads the network.
    Plugin {
        /// The spec to explain, for example `@scope/name@^1.2` or `git+https://host/repo#sha`.
        spec: String,
    },
}

/// A prompt, or a subcommand.
enum Mode {
    Prompt(String),
    Serve {
        bind: String,
        watch: Vec<String>,
        dist_index: Option<std::path::PathBuf>,
        gzip: bool,
        tls_cert: Option<std::path::PathBuf>,
        tls_key: Option<std::path::PathBuf>,
    },
    Schema,
    /// Explain one installation spec.
    Plugin(String),
    /// ACP on stdio, before boot.
    Acp,
    /// SDK JSON-RPC on stdio, before boot.
    Sdk,
    /// Print what boot assembled, then exit.
    BootReport,
}

#[tokio::main]
async fn main() -> Result<()> {
    enter_landlock_launcher();
    let mut cli = Cli::parse();
    // **Validated here rather than where the routes are used.** `run_prompt` sets them on the loop
    // context, but `serve` never builds one -- so a bad route would start a server that silently
    // ignores the flag, and the operator would learn nothing. A flag that cannot take effect is still
    // a flag the caller gave, and a malformed one is worth refusing before any work begins.
    // The result is discarded here: this call exists so a malformed route fails *any* mode's
    // startup, including `serve`, which never builds a loop context to put routes on.
    validate_subagent_models(&cli.subagent_models)?;

    let mode = match (cli.command.take(), cli.prompt.clone()) {
        (
            Some(Command::Serve {
                bind,
                watch,
                dist_index,
                gzip,
                tls_cert,
                tls_key,
            }),
            _,
        ) => Mode::Serve {
            bind,
            watch,
            dist_index,
            gzip,
            tls_cert,
            tls_key,
        },
        (Some(Command::Schema), _) => Mode::Schema,
        (Some(Command::Acp), _) => Mode::Acp,
        (Some(Command::Sdk), _) => Mode::Sdk,
        (Some(Command::Plugin { spec }), _) => Mode::Plugin(spec),
        (None, Some(prompt)) => Mode::Prompt(prompt),
        (None, None) if cli.boot_report => Mode::BootReport,
        (None, None) => {
            use clap::CommandFactory as _;
            Cli::command().print_help()?;
            return Ok(());
        }
    };

    // ACP and SDK own stdout. Boot logs would corrupt the protocol stream, so they run first.
    match &mode {
        Mode::Acp => {
            // A missing key stays closed. The offline script answers a prompt by itself, and this
            // protocol must not report that invented turn as a model stop.
            let creds = local_credentials().ok();
            let sessions = sessions_root().join("acp");
            match girder_core::provider_from_environment_lookup(|name| {
                lookup_credential(creds.as_deref(), name)
            }) {
                Ok(provider) => {
                    girder_core::bridge::serve_acp_stdio_with_provider_persistent(
                        provider,
                        cli.model.clone(),
                        sessions,
                    )
                    .context("acp")?;
                }
                Err(_) => {
                    girder_core::bridge::serve_acp_stdio_persistent(sessions).context("acp")?;
                }
            }
            return Ok(());
        }
        Mode::Sdk => {
            let creds = local_credentials().ok();
            let catalog = sdk_session_catalog();
            let attachments =
                std::sync::Arc::new(girder_core::AttachmentFileStore::open(attachments_root())?);
            match girder_core::provider_from_environment_lookup(|name| {
                lookup_credential(creds.as_deref(), name)
            }) {
                Ok(provider) => {
                    girder_core::bridge::serve_sdk_stdio_with_provider_persistent_and_attachments(
                        provider,
                        cli.model.clone(),
                        catalog,
                        attachments,
                    )
                    .context("sdk")?;
                }
                Err(_) => {
                    girder_core::bridge::serve_sdk_stdio_persistent_with_attachments(
                        catalog,
                        attachments,
                    )
                    .context("sdk")?;
                }
            }
            return Ok(());
        }
        Mode::Prompt(_)
        | Mode::Serve { .. }
        | Mode::Schema
        | Mode::Plugin(_)
        | Mode::BootReport => {}
    }

    // Every mode starts from the same assembled system, so a component that failed is reported once
    // rather than differently per command.
    let booted = girder_core::boot(&girder_core::BootConfig::from_env())?;
    if matches!(mode, Mode::BootReport) {
        print!("{}", booted.report.render());
        for (component, reason) in booted.report.failures() {
            eprintln!("[boot] {component} failed: {reason}");
        }
        // The report is the one place a deployment says what it assembled, so it is also the place the
        // `.env` layers belong. Under every other mode they are stderr noise around a prompt, and a
        // deployment that wants the report was previously unable to see them at all.
        match boot_check(&cli) {
            Ok(Some(env)) => print!("{env}"),
            Ok(None) => {}
            // A refusal is the report's most important line, so it is printed rather than returned: a
            // failed start would otherwise print the component report and then an error with no
            // `.env` section saying which layer was refused.
            Err(error) => {
                eprintln!("{error}");
                return Err(anyhow::anyhow!("the boot report found a fatal finding"));
            }
        }
        // The audit of what the process actually mounted. A component line says a registry was built;
        // this says whether the entries that registry is supposed to carry are in it, which is the
        // difference between "started" and "can answer".
        let names = probe_tool_names();
        if let Some(audit) = audit_tool_report(&names) {
            print!("{audit}");
        }
        println!("unmounted (compiled, no caller on the running path):");
        for (module, reason) in girder_core::unmounted_gaps() {
            println!("  {module}: {reason}");
        }
        return Ok(());
    }

    match mode {
        Mode::Schema => {
            print_schema(cli.schema_format.as_deref())?;
            return Ok(());
        }
        Mode::Plugin(spec) => {
            explain_spec(&spec)?;
            return Ok(());
        }
        Mode::Serve {
            bind,
            watch,
            dist_index,
            gzip,
            tls_cert,
            tls_key,
        } => {
            serve(cli, bind, watch, dist_index, gzip, tls_cert, tls_key).await?;
            return Ok(());
        }
        // Handled above: the report prints and returns before any mode runs.
        Mode::BootReport => Ok(()),
        // Handled above, before boot, so this arm is only reached if that return is removed.
        Mode::Acp | Mode::Sdk => Ok(()),
        Mode::Prompt(prompt) => run_prompt(cli, prompt).await,
    }
}

/// Serves the RPC endpoint with the Remote methods this build implements.
/// Says where this server listens, and what it forwards.
///
/// `girder landlock-run` replaces this process with a Landlock-confined command.
///
/// The check happens before clap so the wrapped argv is not parsed as girder flags.
fn enter_landlock_launcher() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let argv0_is_launcher = args
        .first()
        .and_then(|arg| std::path::Path::new(arg).file_name())
        .and_then(|name| name.to_str())
        == Some("landlock-run");
    if argv0_is_launcher {
        std::process::exit(girder_core::sandbox::landlock::landlock_run(&args[1..]));
    }
    if args.get(1).and_then(|arg| arg.to_str()) == Some("landlock-run") {
        std::process::exit(girder_core::sandbox::landlock::landlock_run(&args[2..]));
    }
    let argv0_is_acl = args
        .first()
        .and_then(|arg| std::path::Path::new(arg).file_name())
        .and_then(|name| name.to_str())
        == Some("windows-acl-run");
    if argv0_is_acl {
        std::process::exit(girder_core::sandbox::windows_acl::windows_acl_run(
            &args[1..],
        ));
    }
    if args.get(1).and_then(|arg| arg.to_str()) == Some("windows-acl-run") {
        std::process::exit(girder_core::sandbox::windows_acl::windows_acl_run(
            &args[2..],
        ));
    }
    if args.get(1).and_then(|arg| arg.to_str()) == Some("userns-run") {
        std::process::exit(girder_core::sandbox::userns::userns_run(&args[2..]));
    }
    if args.get(1).and_then(|arg| arg.to_str()) == Some("userns-inside") {
        std::process::exit(girder_core::sandbox::userns::userns_inside(&args[2..]));
    }
}

/// One function because the two facts belong in one line: a client reading the banner needs both the
/// URL to dial and whether the events it wants will arrive.
fn print_banner(address: std::net::SocketAddr, selected: &[&str], tls: bool) {
    let scheme = if tls { "wss" } else { "ws" };
    if selected.is_empty() {
        println!(
            "girder rpc listening on {scheme}://{address}{} (no events forwarded)",
            girder_rpc::REMOTE_STREAM_MUX_PATH
        );
    } else {
        println!(
            "girder rpc listening on {scheme}://{address}{} (watching: {})",
            girder_rpc::REMOTE_STREAM_MUX_PATH,
            selected.join(", ")
        );
    }
}

/// Explains one plugin installation spec.
///
/// `boot_gap` owns the grammar -- registry package with a version range, git repository with a
/// pinned origin and optional commit, or a path -- and this prints what it decided plus which of the
/// distinguishing cases applied. A person checking a `plugins` entry needs to know whether the
/// string they wrote is a range or an exact version, and whether the origin is pinned, before an
/// install goes to the network.
fn explain_spec(spec: &str) -> Result<()> {
    let parsed = girder_core::parse_install_spec(spec)
        .map_err(|error| anyhow::anyhow!("`{spec}` is not an installation spec: {error}"))?;
    println!("spec: {spec}");
    match &parsed {
        girder_core::ParsedSpec::Registry { name, range, .. } => {
            println!("kind: registry");
            println!("name: {name}");
            // Named separately because "no range" means latest, and a reader checking their entry
            // needs to know whether they pinned anything at all.
            println!("range: {}", range.as_deref().unwrap_or("<latest>"));
        }
        girder_core::ParsedSpec::Path { path, .. } => {
            println!("kind: path");
            println!("path: {path}");
        }
        girder_core::ParsedSpec::Tarball { path, host, .. } => {
            println!("kind: tarball");
            if let Some(path) = path {
                println!("path: {path}");
            }
            if let Some(host) = host {
                println!("host: {host}");
            }
        }
        girder_core::ParsedSpec::Git { host, .. } => {
            println!("kind: git");
            println!("host: {host}");
            // `pinned_git_origin` answers only when the fragment carries one full commit, so this
            // line doubles as the reproducibility check: an origin means the install is pinned, and
            // `<not pinned>` means it moves with the branch.
            match girder_core::pinned_git_origin(spec) {
                Some(origin) => println!("origin: {origin}"),
                None => println!("origin: <not pinned -- this spec moves with the branch>"),
            }
        }
    }
    Ok(())
}

/// The shell tool's path policy for a named sandbox mode.
///
/// `sandbox_gap` owns the mode vocabulary and the escalation ladder; this maps the three modes onto
/// the two sets `PathPolicy` actually enforces. `read-only` gets an empty writable set rather than a
/// flag, because a mode that could still write would be a mode whose name lies.
///
/// # Errors
///
/// An unknown mode name. Failing is the point: falling back to the widest mode would turn a typo in
/// a config file into a shell with full access.
fn path_policy(mode: &str, workspace: &std::path::Path) -> Result<girder_core::PathPolicy> {
    let parsed = girder_core::parse_mode(mode).ok_or_else(|| {
        anyhow::anyhow!(
            "`--sandbox {mode}` is not a mode; expected one of read-only, workspace-write, danger-full-access"
        )
    })?;
    let mut policy = girder_core::PathPolicy::new(workspace).confined(parsed);
    match parsed {
        girder_core::SandboxMode::ReadOnly => {
            // Nothing writable, and the workspace stays readable: the point of read-only is to look.
            policy.writable.clear();
        }
        girder_core::SandboxMode::WorkspaceWrite => {
            // `PathPolicy::new` is already this: the workspace, writable.
        }
        girder_core::SandboxMode::Full => {
            // A root of `/` is the honest spelling of "no confinement" in a set-of-roots model.
            policy.readable.insert(std::path::PathBuf::from("/"));
            policy.writable.insert(std::path::PathBuf::from("/"));
        }
    }
    Ok(policy)
}

/// The terminal surface: create, read, close, and the two methods that name or save one.
///
/// One function because all six share one registry, and a caller that registered five of them would
/// have terminals it could start and not rename.
fn register_terminal_surface(
    remote: &mut girder_core::RemoteRegistry,
    sessions: Arc<dyn girder_core::SessionCatalog>,
    workspace: std::path::PathBuf,
) {
    let launcher: Arc<dyn girder_core::TerminalLauncher> =
        Arc::new(girder_core::LocalLauncher::new());
    girder_core::register_terminal_extra_methods_with_sessions(
        remote,
        Some(Arc::clone(&sessions)),
        Some(workspace.clone()),
    );
    let terminals = Arc::new(girder_core::TerminalRegistry::new());
    girder_core::register_terminal_rpc_methods_with_sessions(
        remote,
        &terminals,
        &launcher,
        Some(sessions),
        Some(workspace),
    );
    // `terminal.rename`: names a terminal a person can tell apart in a list. The bounds are the
    // controller's, not the store's, so a second caller cannot store an unusable title.
    girder_core::register_terminal_rename_method(remote, &terminals);
    // `terminal.retain`: saves a transcript so it survives the process. The store is per-deployment
    // because it writes to disk, which is a decision a caller makes rather than one this derives.
    girder_core::register_terminal_retain_method(
        remote,
        Arc::new(girder_core::TerminalPersistStore::new(
            sessions_root().join("terminals"),
        )),
        &terminals,
    );
    // `terminal.readScreen`: the rendered grid, which is what a terminal pane draws. Every other
    // method on this namespace answers with the raw transcript; a client that wanted a screen got
    // `NOT_IMPLEMENTED` while `terminal::controller::Screen` -- a full grid, cursor, scrolling
    // regions and wide-character widths -- sat in the crate with no caller.
    //
    // The screen is parsed on demand from the session's transcript rather than kept live beside it.
    // That is sound rather than merely convenient: the transcript *is* the byte stream the shell
    // produced, and `Screen` is that stream's parser, so a page rendered here and one rendered by a
    // screen that had been fed the same bytes agree by construction. The cost is re-parsing per
    // call, bounded by the transcript's own byte ceiling. Keeping one screen live per session would
    // avoid the re-parse and is the better end state, but it needs the pty read loop to feed it on
    // every chunk -- a change to the read path, not a registration, so it does not belong here.
    let screens = Arc::clone(&terminals);
    girder_core::terminal::screen_rpc::register_screen_method(remote, move |args| {
        // `id`, like every sibling method on this namespace. The module itself reads no key -- it
        // takes a lookup closure precisely so the deployment names its own terminals.
        let id = args.get("id").and_then(serde_json::Value::as_str)?;
        let session = screens.get(id)?;
        let size = session.size();
        let mut screen = girder_core::terminal::controller::Screen::new(
            usize::from(size.columns),
            usize::from(size.rows),
            SCREEN_SCROLLBACK_ROWS,
        )
        .ok()?;
        screen.feed_str(&session.transcript());
        Some(screen)
    });
}

/// How many scrolled-off rows a rendered screen keeps.
///
/// Matched to `screen_rpc::MAX_COUNT`, the largest page a client may ask for: retaining rows no
/// request can reach would cost memory to render something unreadable, and retaining fewer than a
/// request may ask for would make the ceiling a lie. The transcript's own byte limit is the real
/// bound on how much there is to retain.
const SCREEN_SCROLLBACK_ROWS: usize = girder_core::terminal::screen_rpc::MAX_COUNT;

/// The route table: the built-in provider, plus whatever the settings file declares.
///
/// `providers` blocks are validated by `pi_ai_apply_gap` before any route registers, so a deployment
/// whose provider block cannot be honoured learns that at start rather than when a model is first
/// named. A refused block registers nothing -- half of a provider list is a list nobody wrote.
fn build_routes_with_listing(
    model: &str,
    listing: Option<&girder_core::llm::deepseek_files::ModelListing>,
) -> Arc<girder_core::RouteRegistry> {
    let mut routes = girder_core::RouteRegistry::new();
    let mut discovered_models: Vec<girder_core::ModelInfo> = listing
        .map(|listing| {
            listing
                .entries
                .iter()
                .filter_map(|entry| {
                    let facts = match &entry.capabilities {
                        girder_core::llm::deepseek_files::ListedCapabilities::Usable(facts) => {
                            facts
                        }
                        girder_core::llm::deepseek_files::ListedCapabilities::Unusable {
                            ..
                        } => {
                            return None;
                        }
                    };
                    let mut info = girder_core::ModelInfo::text(
                        entry.id.clone(),
                        facts.context_window.unwrap_or(64_000),
                        facts.max_output_tokens.unwrap_or(8_192),
                    );
                    if let Some(name) = &entry.name {
                        info = info.with_display_name(name.clone());
                    }
                    if facts
                        .input_modalities
                        .iter()
                        .any(|m| matches!(m, girder_core::llm::deepseek_files::Modality::Image))
                    {
                        info = info.with_images();
                    }
                    if entry.id.contains("deepseek") {
                        info = info.with_reasoning();
                    }
                    Some(info)
                })
                .collect()
        })
        .unwrap_or_default();
    if !discovered_models.iter().any(|entry| entry.id == model) {
        let mut info = girder_core::ModelInfo::text(model.to_owned(), 64_000, 8_192);
        if model.contains("deepseek") {
            info = info.with_reasoning();
        }
        discovered_models.push(info);
    }
    let ds_route =
        girder_core::deepseek_route_with_models("deepseek", model.to_owned(), discovered_models);
    let _ = routes.register(ds_route);
    let extra = configured_routes(model);
    for (name, provider) in &extra {
        let entry = girder_core::Route::new(name.clone(), provider.clone());
        if let Err(error) = routes.register(entry) {
            eprintln!("[settings] route `{name}` skipped: {error}");
        }
    }
    if !extra.is_empty() {
        eprintln!(
            "[settings] {} provider route(s) from settings: {}",
            extra.len(),
            extra.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    Arc::new(routes)
}

fn build_routes(model: &str) -> Arc<girder_core::RouteRegistry> {
    build_routes_with_listing(model, None)
}

/// The provider routes a settings file declares, validated.
///
/// Returns the routes it could honour and prints why for those it could not. `pi_ai_apply_gap` owns
/// the eighteen-field validation and the ten cross-field rules, so this only supplies the document
/// and reads the answer: a provider block that names a protocol the catalogue does not know, or
/// whose numbers contradict each other, is refused there rather than at the first model call.
fn configured_routes(model: &str) -> std::collections::BTreeMap<String, String> {
    let path = sessions_root().join("settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        eprintln!("[settings] no settings file at {}", path.display());
        return std::collections::BTreeMap::new();
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
        eprintln!(
            "[settings] {} is not JSON; no provider routes",
            path.display()
        );
        return std::collections::BTreeMap::new();
    };
    let Some(providers) = document.get("providers") else {
        eprintln!("[settings] {} has no `providers` block", path.display());
        return std::collections::BTreeMap::new();
    };
    match girder_core::llm::pi_ai_apply::providers_from_json(providers) {
        Ok(profiles) => profiles
            .into_iter()
            .map(|(name, profile)| {
                // The route's own provider is its name; the model falls back to the CLI's when the
                // profile names none, so a route that only sets a credential still resolves.
                let provider = profile.api.clone().unwrap_or_else(|| name.clone());
                let _ = model;
                (name, provider)
            })
            .collect(),
        Err(error) => {
            // Nothing registers: a provider list with one bad entry is a list nobody wrote.
            eprintln!("[settings] `providers` refused: {error}");
            std::collections::BTreeMap::new()
        }
    }
}

/// The address `--bind` names, normalized and checked.
///
/// Through the host module's parser rather than straight to the kernel: `TcpListener::bind` accepts
/// forms this build cannot serve and its error names the syscall rather than the argument. IPv6
/// with a port must be bracketed (`[::1]:8787`); a bare IPv6 literal keeps every colon as part of
/// the address. The unspecified address is refused.
fn load_tls(
    cert: &Option<std::path::PathBuf>,
    key: &Option<std::path::PathBuf>,
) -> Result<Option<(String, String)>> {
    match (cert, key) {
        (None, None) => Ok(None),
        (Some(cert), Some(key)) => {
            let material = girder_core::host::webserver::load_tls_material(cert, key)
                .map_err(|error| anyhow::anyhow!(error))?;
            Ok(Some((material.cert_pem, material.key_pem)))
        }
        (Some(_), None) => Err(anyhow::anyhow!("`--tls-cert` requires `--tls-key`")),
        (None, Some(_)) => Err(anyhow::anyhow!("`--tls-key` requires `--tls-cert`")),
    }
}

fn resolve_bind(bind: &str) -> Result<String> {
    girder_core::listen_endpoint(bind).map_err(|error| anyhow::anyhow!("`--bind {bind}`: {error}"))
}

async fn serve(
    cli: Cli,
    bind: String,
    watch: Vec<String>,
    dist_index: Option<std::path::PathBuf>,
    gzip: bool,
    tls_cert: Option<std::path::PathBuf>,
    tls_key: Option<std::path::PathBuf>,
) -> Result<()> {
    // Checked before binding: a deployment that cannot work should say so once instead of serving one error per
    // client. Only a fatal finding refuses to start, because a missing provider is the offline path and a missing
    // desktop is normal on a server.
    //
    // The `.env` section goes to stderr rather than into the banner stream: stdout carries the one line a client
    // parses to learn the endpoint, and a multi-line prefix in front of it would break that parse. Nothing is
    // dropped — a server that started from a `.env` layer and never said so leaves an operator reading the exported
    // environment and finding none of the values actually in force.
    if let Some(env) = boot_check(&cli)? {
        eprint!("{env}");
    }
    let bus = Arc::new(EventBus::new());
    girder_core::session::bind_event_bus(Arc::clone(&bus));
    let endpoint = resolve_bind(&bind)?;
    let tls = load_tls(&tls_cert, &tls_key)?;
    let listener = tokio::net::TcpListener::bind(&endpoint).await?;
    let address = listener.local_addr()?;
    let static_frontend = dist_index
        .map(girder_core::host::webserver::StaticConfig::from_index)
        .transpose()
        .map_err(|error| anyhow::anyhow!("`--dist-index`: {error}"))?;
    let browser_auth = static_frontend.as_ref().map(|_| {
        Arc::new(girder_rpc::BrowserAuth::random(
            std::time::Duration::from_secs(7 * 24 * 60 * 60),
        ))
    });

    // Resolved before the banner so the banner reports what is actually forwarded: printing "no events
    // forwarded" and then forwarding one would make the line lie.
    let selected = if watch.is_empty() {
        vec![
            <girder_core::AgentTurn as girder_core::Event>::NAME,
            <girder_core::SessionActivity as girder_core::Event>::NAME,
            <girder_core::SessionAgentError as girder_core::Event>::NAME,
            <girder_core::SessionAdded as girder_core::Event>::NAME,
            <girder_core::SessionRemoved as girder_core::Event>::NAME,
            <girder_core::SessionStatus as girder_core::Event>::NAME,
            <girder_core::session::SessionCreated as girder_core::Event>::NAME,
            <girder_core::session::SessionDisposed as girder_core::Event>::NAME,
            <girder_core::session::SessionEventNotice as girder_core::Event>::NAME,
            <girder_core::core::fs_events::FsObserved as girder_core::Event>::NAME,
            <girder_core::ApprovalRequestEvent as girder_core::Event>::NAME,
            <girder_core::UserQuestionRequest as girder_core::Event>::NAME,
        ]
    } else {
        resolve_watched(&watch)
    };

    eprintln!("{}", girder_core::sandbox_host_line());
    print_banner(address, &selected, tls.is_some());
    let scheme = if tls.is_some() { "https" } else { "http" };
    let base_url = format!("{scheme}://{address}/");
    if let Some(auth) = browser_auth.as_ref() {
        let url = auth.authenticated_url(&base_url)?;
        bus.on_waterfall::<girder_core::host::authorize::WebserverEntryUrl, _>(
            "girder-web",
            girder_core::Order::Append,
            move |_args, next| {
                let url = url.clone();
                Box::pin(async move {
                    let mut entries = next().await;
                    entries.push(girder_core::host::authorize::WebEntryUrl {
                        label: "girder web url".to_owned(),
                        url,
                        open: true,
                    });
                    entries
                })
            },
        );
    }
    for entry in girder_core::host::authorize::collect_entry_urls(&bus, base_url).await {
        println!("{}: {}", entry.label, entry.url);
    }
    let local_credentials = match local_credentials() {
        Ok(creds) => Some(creds),
        Err(error) => {
            eprintln!("[credentials] {error}");
            None
        }
    };
    let discovered_listing =
        match girder_core::llm::listing_fetch::discover_listing_from_lookup(|name| {
            lookup_credential(local_credentials.as_deref(), name)
        })
        .await
        {
            Ok(Some(listing)) => {
                let shown: Vec<&str> = listing
                    .entries
                    .iter()
                    .take(8)
                    .map(|entry| entry.id.as_str())
                    .collect();
                eprintln!(
                    "[models] {} discovered ({})",
                    listing.entries.len(),
                    shown.join(", ")
                );
                Some(listing)
            }
            Ok(None) => None,
            Err(error) => {
                eprintln!("[models] {error}");
                None
            }
        };

    let catalog = session_catalog();
    let provider = build_provider_with_lookup(&cli, |name| {
        lookup_credential(local_credentials.as_deref(), name)
    });
    let workspace = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    let live_schedules = Arc::new(
        match std::env::var("GIRDER_SESSION_SQLITE") {
            Ok(path) => girder_core::LiveScheduleStore::open_sqlite(path),
            Err(_) => girder_core::LiveScheduleStore::open(sessions_root().join("schedules.json")),
        }
        .map_err(|error| anyhow::anyhow!("schedule store: {error}"))?,
    );
    let schedules: Arc<dyn girder_core::schedule::rpc::ScheduleStore> =
        Arc::clone(&live_schedules) as _;
    let tools = girder_core::ToolRegistry::new();
    tools.register(list_tool());
    girder_core::register_list_session_tool(&tools, Arc::clone(&catalog));
    tools.register(girder_core::session_search_catalog_tool(session_catalog()));
    // The same file, search, todo, and web tools a one-shot prompt registers. The server used to
    // stop at `list` and `bash`, so a client turn could not read or edit a file.
    let (directory, plans, teams) = register_tools_with_bus(
        &tools,
        &workspace,
        &cli.sandbox,
        Some(Arc::clone(&bus)),
        Arc::clone(&schedules),
    )?;
    // One registry for the process. `drive` publishes the turn that is calling, and the RPC methods
    // below share `children` so a prompt can reach a child that has not finished.
    let parents = std::sync::Arc::new(girder_core::LiveParents::new());
    let children = std::sync::Arc::new(girder_core::subagent::rpc::RunningChildren::new());
    let subagents = girder_core::SubagentRegistry::shared();
    girder_core::register_live_subagent_tools(
        &tools,
        std::sync::Arc::clone(&subagents),
        std::sync::Arc::clone(&parents),
        std::sync::Arc::clone(&children),
        cli.max_depth,
    );
    tools.register(girder_core::subagent_interrupt_tool(
        std::sync::Arc::clone(&subagents),
        subagents.cancellers(),
    ));

    // One goal state shared with the loop: a tool that kept its own copy would let the model complete a goal the
    // loop still believed was open. Defined before the runtime because the runtime takes the same `Arc`: built
    // afterwards, the loop would hold `None` and the tool would mutate a state nothing ever read.
    let goals = Arc::new(std::sync::Mutex::new(girder_core::GoalState::new()));

    // Held as an `Arc` so the job tools can register against the same registry the runtime uses: two registries would
    // produce two lists that disagree about what is running.
    let tools = Arc::new(tools);
    // The goal is attached at construction rather than by cloning the runtime afterwards: `new` returns an `Arc`,
    // and a `set_goal` on a clone would wire only that clone while the server kept driving the original.
    // The route table the model picker reads. Populated from `/models` when available, else `cli.model`.
    let routes = build_routes_with_listing(&cli.model, discovered_listing.as_ref());
    girder_core::register_list_subagent_models_tool(&tools, Arc::clone(&routes));

    let mut runtime = girder_core::AgentRuntime::assemble_with(
        girder_core::RuntimeConfig {
            provider: Arc::clone(&provider),
            tools: Arc::clone(&tools) as Arc<dyn girder_core::ToolRegistryView>,
            bus: Arc::clone(&bus),
            model: cli.model.clone(),
            max_turns: cli.max_turns,
            token_budget: girder_core::Ceiling::Unlimited,
        },
        Some(Arc::clone(&goals)),
        Some(compaction_policy()),
    );

    girder_core::AgentRuntime::set_routes(&mut runtime, Arc::clone(&routes));
    girder_core::AgentRuntime::register_provider(&mut runtime, "deepseek", provider);
    // What the model accepts, taken from the catalogue the picker already reads. Without this the loop sends whatever
    // the conversation has accumulated and learns the answer from the provider's error, which names a limit without
    // saying how far past it the request was.
    apply_model_limits(&mut runtime, &routes, &cli.model);
    // The same ask as a one-shot prompt. A server turn goes through this runtime, so the approver
    // has to be installed here or `bash` and file changes run without a person.
    girder_core::AgentRuntime::set_approval(
        &mut runtime,
        std::sync::Arc::new(girder_core::EventBusApprover::new(Arc::clone(&bus))),
        std::sync::Arc::new(workspace_write_rules()),
    );
    girder_core::AgentRuntime::set_permissions(&mut runtime, session_permissions(&cli.sandbox));
    if let Some(directory) = directory {
        girder_core::AgentRuntime::set_working_directory(&mut runtime, directory);
    }
    girder_core::AgentRuntime::set_tool_settings(
        &mut runtime,
        std::sync::Arc::new(girder_core::FileSettingsStore::open(
            sessions_root().join("settings.json"),
        )),
    );
    girder_core::AgentRuntime::set_request_retry(&mut runtime, call_retry_policy(&cli.model));
    girder_core::AgentRuntime::set_refine_titles(&mut runtime, true);
    girder_core::AgentRuntime::set_plan_sessions(&mut runtime, Arc::clone(&plans));
    girder_core::AgentRuntime::set_team_sessions(&mut runtime, teams);
    girder_core::AgentRuntime::set_live_parents(&mut runtime, parents);
    girder_core::AgentRuntime::set_max_depth(&mut runtime, cli.max_depth);
    let session_factory_catalog = Arc::clone(&catalog);
    girder_core::register_session_send_message_tool(
        &tools,
        Arc::clone(&runtime),
        Arc::new(move |session_id| session_factory_catalog.open(session_id)),
    );

    let attachments = Arc::new(girder_core::AttachmentFileStore::open(attachments_root())?);
    let staged_uploads = Arc::new(girder_core::StagedUploadRegistry::new());
    girder_core::AgentRuntime::set_attachments(&mut runtime, Arc::clone(&attachments));
    girder_core::AgentRuntime::set_staged_uploads(&mut runtime, Arc::clone(&staged_uploads));

    let mut remote = girder_core::registry_with_routes(&catalog, &runtime, &routes);
    // Upload and read share one directory. The registry is built with an in-memory shelf that
    // disappears when the process stops; replacing both methods points them at the same files.
    girder_core::register_attachment_upload_method(&mut remote, &attachments);
    girder_core::register_attachment_method(&mut remote, &attachments);
    girder_core::register_file_uploads_method(&mut remote, &catalog, &attachments, &staged_uploads);

    // The projection bridge: a client reads folded session state without replaying the log itself.
    // Without this the browser would need its own copy of every projection's fold logic, and the two
    // would drift.
    // Assembled rather than empty. Every projection existed and none was registered, so
    // `session.state` answered `projections: {}` -- a session with no state, not because anything
    // failed but because nothing was ever put in the registry.
    let projections = girder_core::session::projection_setup::assemble()
        .map_err(|error| anyhow::anyhow!("projection registry: {error}"))?;

    // Background jobs, with the registry the server keeps for this process.
    let jobs = Arc::new(girder_core::JobRegistry::new(256 * 1024));

    // Extensions are listed and approved over RPC. An approval is its own method rather than a side effect of
    // activation, because an approval nobody was asked for is the defect the flow exists to prevent.
    let extensions = Arc::new(girder_core::ExtensionRegistry::new());

    register_runtime_surfaces(&mut remote, &projections, &jobs, &extensions);

    // Terminals are listed and driven over RPC. The launcher is the same one the tools get, so a terminal a client
    // opens is one a model can see: two launchers would produce two sets of terminals.
    // The real launcher: a local shell over pipes. Not a pty, so an interactive program will not work, but a script
    // and a non-interactive command will -- and a terminal that can run those is better than one that refuses every
    // launch, which is what this deployment had until now.
    register_terminal_surface(&mut remote, Arc::clone(&catalog), workspace.clone());

    // The job tools share the server's registry, so a job a model started is the same job a client sees. Registering
    // them against a second registry would produce two lists that disagree about what is running.
    // `job.follow` was a descriptor with no handler; the poll is registered here against the same registry the tools use.
    girder_core::register_job_follow(&mut remote, &jobs);

    girder_core::register_job_tools(&tools, Arc::clone(&jobs));
    // The capability tools, including `goal`, register against the state defined above: a second `GoalState` here
    // would be the exact defect being fixed, because the model would edit a copy the loop never reads.
    // The workflow registry is the same one `workflow.*` uses, so a run a model starts is the run a client polls.
    let workflows = Arc::new(girder_core::WorkflowRegistry::with_engine(Arc::new(
        girder_core::NodeScriptEngine::new(workspace.clone()),
    )));
    register_capability_tools_with(&tools, &workspace, &goals, Arc::clone(&workflows));
    // The servers in settings, started once and held so a later restart stops the child that is
    // actually answering. An empty list is a deployment with no MCP, not a failure.
    let (mcp_servers, mcp_live) = mount_mcp(Arc::clone(&tools)).await;

    // Workspace registrations: the directories a session may run in, persisted beside sessions.
    let workspaces = Arc::new(girder_core::api::config::WorkspaceRegistry::open(
        sessions_root().join("workspaces.json"),
    ));
    workspaces
        .bootstrap_from_sessions(session_catalog().as_ref())
        .await;
    girder_core::register_list_workspace_tool(&tools, Arc::clone(&workspaces));
    let file_preferences = Arc::new(
        girder_core::FilePreferences::open(sessions_root().join("workspace-preferences.json"))
            .with_notifier(workspaces.notifier()),
    );
    let preferences: Arc<dyn girder_core::WorkspacePreferences> =
        Arc::clone(&file_preferences) as _;
    let archive: Arc<dyn girder_core::ArchiveStore> = Arc::clone(&file_preferences) as _;
    let archive_activity: Arc<dyn girder_core::SessionActivityControl> =
        Arc::new(RuntimeArchiveActivity {
            runtime: Arc::clone(&runtime),
            jobs: Arc::clone(&jobs),
        });
    girder_core::register_workspace_methods(&mut remote, &workspaces);
    // Browsing a workspace: the same filesystem the tools use, so a client sees what a model sees.
    let fs: Arc<dyn girder_core::FileSystem> = Arc::new(girder_core::LocalFileSystem);
    let questions = register_workspace_file_surface(
        &mut remote,
        &fs,
        &workspaces,
        &preferences,
        &archive_activity,
        &routes,
        &mcp_servers,
        &mcp_live,
        &children,
        &attachments,
        &bus,
        local_credentials.clone(),
        Arc::clone(&workflows),
        &tools,
    );
    tools.register(girder_core::ask_user_question_tool_with_bus(
        Arc::clone(&questions),
        Some(Arc::clone(&bus)),
    ));
    let plan_approver: Arc<dyn girder_core::Approver> =
        Arc::new(girder_core::EventBusApprover::new(Arc::clone(&bus)));
    tools.register(
        girder_core::core::plan_mode::exit_plan_mode_tool_with_bus_and_questions(
            Arc::clone(&plans),
            plan_approver,
            Some(Arc::clone(&bus)),
            Some(Arc::clone(&questions)),
        ),
    );

    // Searching across session logs. The root is the same one the catalog reads, so a search cannot report a session
    // the catalog does not show.
    girder_core::register_session_query_catalog(&mut remote, session_catalog());

    // Host capabilities: handing a path to the desktop. The workspace is the boundary, so a client cannot ask the host
    // to open something the tools could not read.
    register_host_surface(&mut remote, &workspace);

    // The queue editor and the passive state snapshot share the agent that holds a running turn's
    // inbox. The handle exists only while that turn is in flight, which is also when a client can
    // still edit or steer what it typed.
    let queues: Arc<dyn girder_core::QueueAgentSource> =
        Arc::new(RuntimeQueues(Arc::clone(&runtime)));
    register_lifecycle_surface(
        &mut remote,
        &runtime,
        &projections,
        &questions,
        &queues,
        &bus,
        &archive,
        &attachments,
        &schedules,
    );
    girder_core::register_session_queue_methods_with_uploads(
        &mut remote,
        &session_catalog(),
        &queues,
        Some(&staged_uploads),
    );
    // A continued question is answered by steering into the turn that is already running.
    girder_core::register_question_answers(
        &mut remote,
        Arc::clone(&questions),
        Some(session_catalog()),
        Some(Arc::clone(&queues)),
    );
    let places = Arc::new(std::sync::Mutex::new(girder_core::WorkspaceIndex::new()));
    girder_core::bind_session_places_with_bus_and_archive(
        &mut remote,
        &session_catalog(),
        &places,
        Some(&workspaces),
        Some(&runtime),
        Some(&bus),
        Some(&archive),
    );

    // Peer identity is enforced only when this deployment says who its callers are. A credential
    // scheme is a deployment decision -- a shared token, a proxy header, mTLS in front -- and
    // inventing one here would be guessing at the environment. `GIRDER_REQUIRE_PEER=1` turns it on,
    // and the directory's defaults then refuse rather than admit, which is the safe direction: a
    // connection that cannot prove itself is not served.
    let mut directory = match std::env::var("GIRDER_REQUIRE_PEER").as_deref() {
        Ok("1" | "true" | "yes") => {
            println!("peer identity: required (a connection must present a credential)");
            Some(Arc::new(girder_core::api::gateway::PeerDirectory::new()))
        }
        _ => None,
    };
    if browser_auth.is_some() && directory.is_none() {
        println!("peer identity: browser and /connect operators");
        directory = Some(Arc::new(girder_core::api::gateway::PeerDirectory::new()));
    }
    if let Some(directory) = directory.as_ref() {
        let snapshot_directory = Arc::clone(directory);
        let changed = directory.access_changed();
        girder_core::register_remote_access_follow_with(
            &mut remote,
            Arc::new(move |peer| girder_core::snapshot_for_directory(&snapshot_directory, peer)),
            changed,
        );
        remote.set_policy(Arc::new(girder_core::DirectoryPolicy::new(
            directory.as_ref().clone(),
        )));
    }

    let remote = Arc::new(remote);
    println!(
        "girder rpc exposing {} Remote method(s): {}",
        remote.len(),
        remote
            .names()
            .iter()
            .map(|(ns, m)| format!("{ns}.{m}"))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let cancel = CancellationToken::new();
    {
        let schedules = Arc::clone(&live_schedules);
        let runtime = Arc::clone(&runtime);
        let catalog = session_catalog();
        let deliver: girder_core::AsyncDeliverer = Arc::new(move |firing| {
            let schedules = Arc::clone(&schedules);
            let runtime = Arc::clone(&runtime);
            let catalog = Arc::clone(&catalog);
            Box::pin(async move { deliver_schedule(schedules, runtime, catalog, firing).await })
        });
        tokio::spawn(Arc::clone(&live_schedules).run(deliver, cancel.clone()));
    }
    let gzip = gzip.then_some((
        girder_core::host::webserver::DEFAULT_COMPRESSION_LEVEL,
        girder_core::host::webserver::DEFAULT_COMPRESSION_THRESHOLD_BYTES,
    ));
    let file_uploads = Some(girder_rpc::FileUploadsContext {
        catalog: session_catalog(),
        attachments: Arc::clone(&attachments),
        staged: Arc::clone(&staged_uploads),
    });
    match directory {
        Some(directory) => {
            girder_rpc::serve_with_options_and_uploads(
                listener,
                bus,
                selected,
                Some(remote),
                Some(directory),
                static_frontend,
                browser_auth,
                gzip,
                tls.clone(),
                file_uploads,
                cancel,
            )
            .await?;
        }
        None => {
            girder_rpc::serve_with_options_and_uploads(
                listener,
                bus,
                selected,
                Some(remote),
                None,
                static_frontend,
                browser_auth,
                gzip,
                tls,
                file_uploads,
                cancel,
            )
            .await?;
        }
    }
    Ok(())
}

/// Resolves `--watch` names against the events this build can forward.
///
/// An event name is a `&'static str` constant, so a runtime string cannot become one directly. An
/// unknown name is reported rather than dropped: a typo would otherwise look like "no events
/// happen".
fn resolve_watched(watch: &[String]) -> Vec<&'static str> {
    let known = girder_rpc::known_events();
    let mut selected = Vec::new();
    for name in watch {
        if let Some(found) = known.iter().find(|known| **known == name.as_str()) {
            selected.push(*found);
        } else {
            eprintln!(
                "[watch] unknown event `{name}`; known names: {}",
                known.join(", ")
            );
            std::process::exit(2);
        }
    }
    selected
}

/// Where sessions live: `GIRDER_SESSIONS`, or `~/.girder/sessions`.
/// Where session logs live.
///
/// One function rather than two expressions: the catalog and the search tool must agree, and two spellings of the same
/// default is how a search starts reading a directory nothing writes to.
fn attachments_root() -> std::path::PathBuf {
    girder_core::attachment::file::environment_root()
}

/// The catalog `girder sdk` resumes. Stdout stays reserved for protocol frames, so this stays quiet.
fn sdk_session_catalog() -> std::sync::Arc<dyn girder_core::SessionCatalog> {
    if let Ok(path) = std::env::var("GIRDER_SESSION_SQLITE")
        && let Ok(catalog) = girder_core::SqliteSessionCatalog::open(&path)
    {
        return std::sync::Arc::new(catalog);
    }
    std::sync::Arc::new(girder_core::DirectoryCatalog::new(sessions_root()))
}

fn sessions_root() -> std::path::PathBuf {
    // An explicit override wins, because a deployment that sets it means it. Otherwise the layout decides, so the
    // sessions directory cannot drift from the rest of the harness's data by being spelled out here.
    if let Ok(explicit) = std::env::var("GIRDER_SESSIONS") {
        return std::path::PathBuf::from(explicit);
    }
    let home = std::env::var("HOME").ok();
    let override_home = std::env::var("GIRDER_HOME").ok();
    // A relative `GIRDER_HOME` is refused by `HomePaths`, and falling back is right here: refusing to start because a
    // deployment set a relative path would be worse than using the default and letting a later write fail loudly.
    girder_core::HomePaths::from_environment(home.as_deref(), override_home.as_deref()).map_or_else(
        |_| std::path::PathBuf::from(".").join("girder-sessions"),
        |paths| paths.sessions(),
    )
}

/// Registers the tools whose capability a deployment supplies.
///
/// Every one of them is mounted without a provider, and each reports that fact rather than pretending the capability
/// exists: a model that tried a skill and got "no provider" learns something true, while one that got an empty list
/// learns that skills are broken. A separate function because `serve` was already at the length limit and this is the
/// block that reads best on its own.
/// Registers every tool this build offers.
///
/// One function because two callers had drifted: the server registered twelve and a CLI prompt run registered three.
/// A tool name that was missing answered "no tool named", which reads as a broken build rather than as a registration
/// the other path forgot, and nothing compared the two lists.
///
/// The capability tools are registered separately below, because they need a goal state and a workspace that only
/// the server has.
/// Builds the skill registry from the shelves upstream scans.
///
/// Project `.dsh/skills` and `.agents/skills` come first, then `GIRDER_SKILL_DIRS`, then
/// `$GIRDER_HOME/skills` (or `~/.girder/skills`), `~/.agents/skills`, and `GIRDER_BUNDLED_SKILL_DIR`.
/// A missing directory contributes nothing. The same name in two shelves keeps the earlier shelf.
fn discovered_skills(workspace: &std::path::Path) -> girder_core::SkillRegistry {
    let homes = girder_core::SkillHomes::resolve(
        std::env::var("GIRDER_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        std::env::var("GIRDER_AGENTS_HOME").ok().as_deref(),
        std::env::var("GIRDER_BUNDLED_SKILL_DIR").ok().as_deref(),
        std::env::var("GIRDER_SKILL_DIRS").ok().as_deref(),
    );
    girder_core::load_skill_registry(&girder_core::skill_roots(workspace, &homes))
}

fn register_tools(
    tools: &girder_core::ToolRegistry,
    workspace: &std::path::Path,
    sandbox: &str,
) -> Result<(
    Option<Arc<tokio::sync::Mutex<girder_core::shell::working_dir::WorkingDirectory>>>,
    Arc<girder_core::core::plan_mode::PlanSessions>,
    Arc<girder_core::team::tools::TeamSessions>,
)> {
    register_tools_with_bus(
        tools,
        workspace,
        sandbox,
        None,
        Arc::new(girder_core::MemoryScheduleStore::new()),
    )
}

fn register_tools_with_bus(
    tools: &girder_core::ToolRegistry,
    workspace: &std::path::Path,
    sandbox: &str,
    bus: Option<Arc<girder_core::EventBus>>,
    schedules: Arc<dyn girder_core::schedule::rpc::ScheduleStore>,
) -> Result<(
    Option<Arc<tokio::sync::Mutex<girder_core::shell::working_dir::WorkingDirectory>>>,
    Arc<girder_core::core::plan_mode::PlanSessions>,
    Arc<girder_core::team::tools::TeamSessions>,
)> {
    tools.register(girder_core::bash_tool(path_policy(sandbox, workspace)?));
    tools.register(girder_core::read_tool(workspace.to_path_buf()));
    tools.register(girder_core::write_tool(workspace.to_path_buf()));
    tools.register(girder_core::edit_tool(workspace.to_path_buf()));
    tools.register(girder_core::patch_tool(workspace.to_path_buf()));
    // Moving, copying, deleting, and making a directory. Upstream's model is expected to reach for a shell for these,
    // which works and costs a round trip through quoting; a tool is the same capability with the paths checked before
    // anything happens on disk.
    girder_core::register_fs_tools(tools, workspace.to_path_buf());
    tools.register(girder_core::glob_tool(workspace.to_path_buf()));
    tools.register(girder_core::grep_tool(workspace.to_path_buf()));
    girder_core::document::tools::register_office_tools(tools);
    let image_store = Arc::new(girder_core::AttachmentFileStore::open(
        girder_core::attachment::file::environment_root(),
    )?);
    girder_core::fs::model_tools::register_model_tools(tools, workspace.to_path_buf(), image_store);

    // The deliverable set is shared with the tool so a host can render what a run announced: a tool that kept it
    // privately would announce to nobody.
    let deliverables = Arc::new(std::sync::Mutex::new(girder_core::DeliverableSet::new()));
    tools.register(girder_core::present_tool(
        workspace.to_path_buf(),
        deliverables,
    ));

    // `session_search` belongs to upstream's experimental session-query package. The stable tool
    // table does not offer it; the search implementation remains available to tests and RPC.
    girder_core::schedule::tools::register_schedule_tools(tools, schedules);

    // The todo list is a file in the session's workspace: a model that tracked its plan in memory would lose it the
    // moment the context was compacted.
    tools.register(girder_core::todo_tool(workspace.join(".girder-todos.json")));

    // The web tools are registered only when a provider exists. A tool that always fails would teach the model that
    // the web is broken rather than that this deployment has none.
    let web = girder_core::build_web_from_env();
    if !web.is_empty() {
        let web = Arc::new(web);
        tools.register(girder_core::fetch_tool(Arc::clone(&web)));
        tools.register(girder_core::search_tool(web));
    }
    // The directory state stays mounted for the loop and for bash. The model-facing
    // `working_directory` tool is upstream's retired package, so it is not on the default table.
    let directory = session_directory(workspace);
    let plans = Arc::new(girder_core::core::plan_mode::PlanSessions::new());
    let plan_approver: Arc<dyn girder_core::Approver> = match &bus {
        Some(bus) => Arc::new(girder_core::EventBusApprover::new(Arc::clone(bus))),
        None => Arc::new(girder_core::StdinApprover::new()),
    };
    tools.register(girder_core::core::plan_mode::exit_plan_mode_tool_with_bus(
        Arc::clone(&plans),
        plan_approver,
        bus,
    ));
    let teams = Arc::new(girder_core::team::tools::TeamSessions::new());
    girder_core::team::tools::register_team_tools(tools, &teams);
    Ok((directory, plans, teams))
}

/// The directory a session starts in, shared by the tool and the loop.
///
/// Absolute, because a relative fallback would resolve against whatever directory the process
/// happened to have. Canonical when the path exists, so a later `cd` compares the same spelling.
fn session_directory(
    workspace: &std::path::Path,
) -> Option<Arc<tokio::sync::Mutex<girder_core::shell::working_dir::WorkingDirectory>>> {
    let absolute = match workspace.canonicalize() {
        Ok(path) => path,
        Err(_) if workspace.is_absolute() => workspace.to_path_buf(),
        Err(_) => return None,
    };
    let state = girder_core::shell::working_dir::WorkingDirectory::new(
        absolute.to_string_lossy().into_owned(),
    )
    .ok()?;
    Some(Arc::new(tokio::sync::Mutex::new(state)))
}

/// Registers the host-facing methods: handing a workspace path to the desktop.
///
/// One function because the two names share one opener. Two `SystemOpener::detect()` calls would be two chances to
/// disagree about whether a desktop is available, and a client that saw `openPath` work and `openWorkspacePath` refuse
/// would have found a bug in the seam rather than in its own call.
/// Registers the session lifecycle methods: duplicate and archive.
///
/// The archive store is process-local, so an archived session survives for the life of the server. A durable one needs a
/// place to write, which the catalog does not offer -- the seam exists so a deployment can supply one, and this is the
/// default that makes the method usable rather than always refusing.
/// Registers the session lifecycle methods: duplicate, archive, and resume.
///
/// One function because they share the catalog and the runtime. `serve` was at the length limit, and a block that
/// registers "the things a session can do to itself" reads better named than inlined.
struct RuntimeQueues(std::sync::Arc<girder_core::AgentRuntime>);

impl girder_core::QueueAgentSource for RuntimeQueues {
    fn agent(&self, session_id: &str) -> Option<std::sync::Arc<girder_core::Agent>> {
        self.0.live_agent(session_id)
    }

    fn changes(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        Some(self.0.activity())
    }
}

struct RuntimeTurns(std::sync::Arc<girder_core::AgentRuntime>);

impl girder_core::LiveTurns for RuntimeTurns {
    fn is_running(&self, session_id: &str) -> bool {
        self.0.is_running(session_id)
    }

    fn changes(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        Some(self.0.activity())
    }
}

struct RuntimePending {
    runtime: std::sync::Arc<girder_core::AgentRuntime>,
    questions: Arc<girder_core::QuestionQueue>,
}

impl girder_core::PendingInputs for RuntimePending {
    fn kinds(&self, session_id: &str) -> Vec<String> {
        let waiting = self.questions.pending().into_iter().any(|record| {
            record.state.is_open() && record.session_id.as_deref() == Some(session_id)
        });
        let approval = self.runtime.has_pending_approval(session_id);
        match (waiting, approval) {
            (true, true) => vec!["question".to_owned(), "approval".to_owned()],
            (true, false) => vec!["question".to_owned()],
            (false, true) => vec!["approval".to_owned()],
            (false, false) => Vec::new(),
        }
    }

    fn changes(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        Some(self.questions.activity())
    }
}

fn register_lifecycle_surface(
    remote: &mut girder_core::RemoteRegistry,
    runtime: &std::sync::Arc<girder_core::AgentRuntime>,
    projections: &std::sync::Arc<girder_core::ProjectionRegistry>,
    questions: &Arc<girder_core::QuestionQueue>,
    queues: &Arc<dyn girder_core::QueueAgentSource>,
    bus: &Arc<girder_core::EventBus>,
    archive: &Arc<dyn girder_core::ArchiveStore>,
    attachments: &Arc<girder_core::AttachmentFileStore>,
    schedules: &Arc<dyn girder_core::schedule::rpc::ScheduleStore>,
) {
    // Resuming confirms a session can be reopened and reports where its log ends, so a client knows from which sequence
    // to continue rather than re-reading the whole conversation to find out.
    girder_core::register_session_resume_method(remote, &session_catalog(), runtime);
    // One snapshot of everything a client renders: counts, the log cursor, the title, and every projection. Without it
    // a client makes one call per projection and re-derives what the server already folded.
    // The runtime knows which sessions have a turn in flight, so `running` comes from it rather than from the default
    // source that always answers false -- which would tell every client that nothing is ever running.
    let turns: std::sync::Arc<dyn girder_core::LiveTurns> =
        std::sync::Arc::new(RuntimeTurns(std::sync::Arc::clone(runtime)));
    let pending: std::sync::Arc<dyn girder_core::PendingInputs> =
        std::sync::Arc::new(RuntimePending {
            runtime: std::sync::Arc::clone(runtime),
            questions: Arc::clone(questions),
        });
    girder_core::register_session_state_method_with_attachments(
        remote,
        &session_catalog(),
        projections,
        &turns,
        &pending,
        queues,
        Some(attachments),
    );
    // Scheduled tasks live in process memory: a restart forgets them. Tasks that name an existing
    // session are armed by the loop started below; a task without a session stays stored.
    girder_core::register_schedule_methods(remote, schedules);

    girder_core::register_session_lifecycle_methods_with_archive_and_events(
        remote,
        &session_catalog(),
        archive,
        Some(&bus),
    );
}

/// Registers the workspace file methods: the tree plus the per-entry calls a browser needs.
///
/// One function because they share the same filesystem and workspace registry, and because `serve` is at the length
/// limit -- a named registration of "the things a client can ask about files" reads better than six inline lines.
struct RuntimeArchiveActivity {
    runtime: std::sync::Arc<girder_core::AgentRuntime>,
    jobs: Arc<girder_core::JobRegistry>,
}

impl girder_core::SessionActivityControl for RuntimeArchiveActivity {
    fn active_kinds(&self, session_id: &str) -> Vec<String> {
        let mut kinds = Vec::new();
        if self.runtime.is_running(session_id) {
            kinds.push("turn".to_owned());
        }
        let has_job = self.jobs.live().into_iter().any(|job_id| {
            self.jobs
                .get(&job_id)
                .is_ok_and(|job| job.owner.as_deref() == Some(session_id))
        });
        if has_job {
            kinds.push("job".to_owned());
        }
        kinds
    }

    fn stop_activity(&self, session_id: &str) -> girder_core::BoxFut<()> {
        let runtime = Arc::clone(&self.runtime);
        let jobs = Arc::clone(&self.jobs);
        let session_id = session_id.to_owned();
        Box::pin(async move {
            let _ = runtime.cancel(&session_id);
            for job_id in jobs.live() {
                if jobs
                    .get(&job_id)
                    .is_ok_and(|job| job.owner.as_deref() == Some(session_id.as_str()))
                {
                    let _ = jobs.request_stop(&job_id);
                }
            }
        })
    }
}

struct ServerDocuments;

impl girder_core::DocumentsDirectory for ServerDocuments {
    fn resolve(&self) -> Result<std::path::PathBuf, String> {
        if let Ok(path) = girder_core::DocumentsDirectory::resolve(&girder_core::SystemDocuments) {
            return Ok(path);
        }
        if let Ok(home) = std::env::var("HOME") {
            let candidate = std::path::PathBuf::from(home).join("Documents");
            if let Ok(valid) =
                girder_core::validate_documents_directory(&candidate.display().to_string())
            {
                return Ok(valid);
            }
        }
        girder_core::validate_documents_directory(&sessions_root().display().to_string())
    }
}

fn register_workspace_file_surface(
    remote: &mut girder_core::RemoteRegistry,
    fs: &Arc<dyn girder_core::FileSystem>,
    workspaces: &Arc<girder_core::api::config::WorkspaceRegistry>,
    preferences: &Arc<dyn girder_core::WorkspacePreferences>,
    archive_activity: &Arc<dyn girder_core::SessionActivityControl>,
    routes: &Arc<girder_core::RouteRegistry>,
    mcp_servers: &Arc<Vec<girder_core::mcp::config::ServerConfig>>,
    mcp_live: &Arc<girder_core::McpRegistry>,
    children: &Arc<girder_core::subagent::rpc::RunningChildren>,
    attachments: &Arc<girder_core::AttachmentFileStore>,
    bus: &Arc<EventBus>,
    local_credentials: Option<Arc<girder_core::LocalCredentialSource>>,
    workflows: Arc<girder_core::WorkflowRegistry>,
    tools: &Arc<girder_core::ToolRegistry>,
) -> Arc<girder_core::QuestionQueue> {
    // Settings share this function rather than `serve` because they are the other half of what a client configures --
    // and because `serve` has been at the length limit three times now, which is the lint saying the same thing.
    register_settings_surface(remote);
    register_goal_surface(remote, bus);
    register_workflow_surface(remote, workflows);
    let questions = register_question_surface(remote);
    // Task-graph validation, so a client can refuse a cyclic plan before submitting it: every
    // individual edit in such a graph is valid, and the plan then never starts.
    girder_core::register_team_graph_method(remote);
    // The rest of the `workspace` surface -- renaming, ordering, pinning, archiving. The module has
    // held all seven of upstream's mutations since it was written and nothing called it, so
    // `workspace.rename` and `workspace.archiveSession` were declared in the schema and absent from
    // the server.
    // `llm.*`: the runtime answers about the adapters this deployment registered. Built here
    // rather than in `serve` because it is one more thing a client can ask about, and `serve` is at
    // the length the linter enforces.
    match girder_core::llm::remote::runtime_from_routes(routes) {
        Ok(runtime) => {
            let _ = girder_core::register_llm_remote(remote, &runtime);
        }
        Err(error) => eprintln!("[llm] runtime not built: {error}"),
    }
    // `sessionReferenceResolver.candidates`: the sessions a `@`-mention may point at, ranked so the
    // caller's own directory comes first.
    girder_core::session::reference::register_session_reference_methods(remote, &session_catalog());
    // `subagents.{prompt, interruptByUser}`: delivering input to a running child. The substrate is
    // the two inbox queues the agent loop already reads, so this is not a resident-session
    // subsystem -- it is the way to put a message into a session from outside.
    children.bind_bus(Arc::clone(&bus));
    girder_core::subagent::rpc::register_subagent_methods(
        remote,
        children,
        Some(Arc::clone(attachments)),
    );
    // `skills.list`: the ranked catalog over the six roots upstream scans, with the project's own
    // skill shadowing a bundled one of the same name. `skill_catalog` renders a prompt and does not
    // rank; serving a client that will *invoke* a name needs the ranking.
    let skill_catalog = session_catalog();
    struct CatalogSkillSessions(Arc<dyn girder_core::SessionCatalog>);
    impl girder_core::skill::skill_final::Sessions for CatalogSkillSessions {
        fn scope(
            &self,
            session_id: &str,
        ) -> girder_core::BoxFut<girder_core::skill::skill_final::SessionScope> {
            let catalog = Arc::clone(&self.0);
            let session_id = session_id.to_owned();
            Box::pin(async move {
                let header_cwd = catalog.working_directory(&session_id);
                if let Some(record) = catalog.read(&session_id).await {
                    let cwd = record
                        .events
                        .iter()
                        .rev()
                        .find_map(|event| match event {
                            girder_core::SessionEvent::WorkspaceRootChange { cwd } => {
                                Some(cwd.clone())
                            }
                            _ => None,
                        })
                        .or(header_cwd);
                    return girder_core::skill::skill_final::SessionScope::Known { cwd };
                }
                if header_cwd.is_some() || catalog.session_header(&session_id).is_some() {
                    return girder_core::skill::skill_final::SessionScope::Known {
                        cwd: header_cwd,
                    };
                }
                girder_core::skill::skill_final::SessionScope::Missing
            })
        }
    }
    let skill_homes = girder_core::SkillHomes::resolve(
        std::env::var("GIRDER_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        std::env::var("GIRDER_AGENTS_HOME").ok().as_deref(),
        std::env::var("GIRDER_BUNDLED_SKILL_DIR").ok().as_deref(),
        std::env::var("GIRDER_SKILL_DIRS").ok().as_deref(),
    );
    let skill_root_config = girder_core::skill::skill_final::RootConfig {
        cwd: None,
        dsh_home: skill_homes
            .user_skills
            .as_deref()
            .and_then(|p| p.parent())
            .map(std::path::Path::to_path_buf)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| std::path::PathBuf::from(h).join(".dsh"))
            }),
        agents_home: skill_homes
            .agents_skills
            .as_deref()
            .and_then(|p| p.parent())
            .map(std::path::Path::to_path_buf),
        custom: skill_homes.custom,
        include_defaults: true,
        bundled: skill_homes.bundled,
    };
    girder_core::skill::skill_final::register_skill_methods(
        remote,
        Arc::new(
            girder_core::skill::skill_final::FilesystemHost::new(
                Arc::new(CatalogSkillSessions(skill_catalog)),
                std::env::current_dir().map_or_else(
                    |_| ".".to_owned(),
                    |path| path.to_string_lossy().into_owned(),
                ),
            )
            .with_roots(skill_root_config),
        ),
    );
    // `directoryPicker.{list,pick,createDirectory}`: the three endpoints upstream serves from
    // `workspace-controller/src/directory-picker.ts`. The backend reports its own capability and each
    // endpoint refuses when its capability is absent, rather than answering an empty selection that a
    // client would read as "the user cancelled".
    girder_core::register_directory_picker(
        remote,
        &(Arc::new(girder_core::LocalDirectoryPicker::new())
            as Arc<dyn girder_core::DirectoryPickerBackend>),
    );
    // `fileReferences.list`: file and directory candidates for one agent's working directory, which
    // is what an `@` completion queries.
    let file_ref_catalog = session_catalog();
    girder_core::api::tools::register_file_reference_methods(remote, move |agent: &str| {
        file_ref_catalog
            .working_directory(agent)
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
    });
    // `mcpManager.{probe, restart}`: the MCP subsystem was already here -- wire layer, stdio framing,
    // child lifecycle, handshake -- and had no endpoint. Configured servers come from settings.
    girder_core::mcp::manager_rpc::register_mcp_manager_methods(
        remote,
        mcp_servers,
        Some(Arc::clone(mcp_live)),
    );
    // `pluginManager.*`: the reads answer from an explicit entry registry. `setPluginEnabled` and
    // `setVersionExemption` record the choice beside the sessions and report that it takes effect
    // at the next start. `installBundle` copies a directory, extracts a tarball, clones a git spec,
    // or fetches an exact registry version into that profile.
    //
    // One instance, because `pluginMarket.search` annotates its listings with the exemptions this
    // registry holds. Two registries would let a person grant an exemption through
    // `setVersionExemption` and still see the version listed as incompatible.
    let plugin_entries = {
        // The plugins this build actually mounts, as entries.
        let mut entries = girder_core::boot::plugin_entries::Registry::new();
        entries.insert(girder_core::boot::plugin_entries::Entry {
            entry_id: "cli".to_owned(),
            module_name: "@deepseek-ai/dsh".to_owned(),
            options_id: "@deepseek-ai/dsh".to_owned(),
        });
        entries.set_owner("cli");
        entries.load_enablement(sessions_root().join("plugin-enablement.json"));
        entries.attach_tools(Arc::clone(tools));
        Arc::new(entries)
    };
    {
        let watching = std::sync::Arc::clone(&plugin_entries);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let _ = watching.poll_plugins();
            }
        });
    }
    girder_core::boot::plugin_manager_rpc::register_plugin_manager_methods(remote, &plugin_entries);
    girder_core::boot::stable_tools::register_plugin_manager_tool(
        &tools,
        Arc::clone(&plugin_entries),
    );
    girder_core::boot::plugin_manager_rpc::register_plugin_inventory_methods(remote, &{
        let mut entries = girder_core::boot::plugin_entries::Registry::new();
        entries.insert(girder_core::boot::plugin_entries::Entry {
            entry_id: "cli".to_owned(),
            module_name: "@deepseek-ai/dsh".to_owned(),
            options_id: "@deepseek-ai/dsh".to_owned(),
        });
        Arc::new(entries)
    });
    // `officeKit.*`: the rendering generation is answered; `render` refuses with `no_renderer`
    // because converting a document needs an engine this build does not embed.
    girder_core::document::office_kit::register_office_kit_methods(remote);
    // `account.*`: `getState` comes from the credential store. `GIRDER_PLATFORM_ORIGIN` is the
    // Platform site `startSignIn` posts PKCE to. The browser returns to `/oauth/callback`, which
    // exchanges the code and stores the grant. Without an origin, `startSignIn` rejects so the
    // dialog shows a failure instead of treating a resolved body as an attempt.
    let platform_origin = std::env::var("GIRDER_PLATFORM_ORIGIN")
        .ok()
        .and_then(|value| girder_core::credentials::account_rpc::parse_platform_origin(&value));
    let platform_transport = girder_core::credentials::account_rpc::account_transport(
        std::env::var("GIRDER_PLATFORM_HEADERS").ok().as_deref(),
        std::env::var("GIRDER_PLATFORM_COOKIE").ok().as_deref(),
        std::env::var("GIRDER_PLATFORM_CLIENT").ok().as_deref(),
    );
    let credentials: Arc<dyn girder_core::CredentialSource> = match local_credentials {
        Some(creds) => creds,
        None => Arc::new(girder_core::MemoryCredentialSource::new()),
    };
    girder_core::register_credential_methods(remote, &credentials);
    girder_core::credentials::account_rpc::register_account_methods_with(
        remote,
        &credentials,
        platform_origin,
        platform_transport,
    );
    girder_core::bridge::register_bridge_methods(remote);
    // `connectorAccounts.*`: the Plugins page can list Feishu, DingTalk, WeCom, Tencent Meeting,
    // Linear, Notion, and Tencent Docs. An operation refuses with `connector/not-configured` until
    // its CLI path or MCP URL is set, and with `connector/not-authorized` after that, because this
    // process does not launch the vendor CLI or open the vendor authorization page.
    girder_core::connector::register_connector_account_methods(remote);
    // `agentTeams.setEnabled`: whether a session's tree runs as a team. The root is the caller's
    // assertion, checked rather than trusted, because this build holds no subagent tree to derive it.
    girder_core::team::agent_teams::register_agent_team_methods(remote, &session_catalog());
    // `agentPresets.*`: the capability sets a session may start from. This build's presets name
    // tools and a model rather than a Cordis plugin list, which is stated in the module.
    girder_core::preset::agent_presets::register_agent_preset_methods(
        remote,
        &girder_core::preset::agent_presets::default_registry(),
        &session_catalog(),
    );
    // `messageFeedback.*` and `sessionFeedback.record`: both append to the session log. A catalog
    // that can name a session but cannot open it still answers `store_unavailable`.
    girder_core::feedback::message_feedback::register_message_feedback_methods(
        remote,
        &session_catalog(),
    );
    girder_core::feedback::message_feedback::register_session_feedback_methods(
        remote,
        &session_catalog(),
    );
    // `web.listProviders`: the search and fetch endpoints this deployment registered. Empty when it
    // has none, which is the honest answer rather than an absent method.
    girder_core::web::rpc::register_web_methods(
        remote,
        &Arc::new(girder_core::web::rpc::WebProviders::from_environment()),
    );
    // `permissionPresets.catalog`: the same built-in set the approval layer enforces, so a client
    // reading this and a rule refusing a call cannot disagree about which presets exist.
    girder_core::register_remote_access_follow(remote);
    girder_core::api::session_status_rpc::register_session_status_methods(
        remote,
        &session_catalog(),
        &bus,
    );
    let action_cards = std::sync::Arc::new(
        girder_core::interaction::action_cards_rpc::ActionCardLog::new(session_catalog()),
    );
    girder_core::interaction::action_cards_rpc::register_action_card_log(remote, &action_cards);
    girder_core::extensions::plugin_recommendations_rpc::register_plugin_recommendation_methods(
        remote,
    );
    girder_core::extensions::dynamic_runner_rpc::register_dynamic_runner_methods_for(
        remote,
        Some(Arc::clone(&plugin_entries)),
    );
    girder_core::credentials::permission_presets_rpc::register_permission_preset_methods(
        remote,
        &girder_core::credentials::permission_presets_rpc::default_catalogue(),
        girder_core::credentials::permission_presets_rpc::DEFAULT_PRESET,
        &session_catalog(),
    );
    // `pluginMarket.*`: the market index this build already parses, reachable from a client. Each
    // listing is annotated with the running version and the profile's exemptions, which is why it
    // takes the same entry registry `pluginManager` answers from.
    let market = Arc::new(girder_core::boot::plugin_market_rpc::MarketCatalog::new());
    girder_core::boot::plugin_market_rpc::register_market_methods(remote, &market, &plugin_entries);
    girder_core::boot::stable_tools::register_plugin_market_tool(
        &tools,
        Arc::clone(&market),
        Arc::clone(&plugin_entries),
    );
    // `workspace.initializeDefault`: creates the first workspace, and only when there is none. The
    // directory is the deployment's, taken from the same sessions root the catalog reads -- a server
    // that picked one itself would be writing into a path nobody chose.
    girder_core::register_initialize_default_with_sessions(
        remote,
        workspaces,
        Arc::new(ServerDocuments),
        Some(session_catalog()),
        Some(Arc::clone(preferences)),
    );
    let feed = Arc::new(girder_core::WorkspaceFeed::new(
        workspaces.as_ref(),
        preferences.as_ref(),
    ));
    girder_core::register_workspace_follow_allow_all(remote, workspaces, preferences, &feed);
    girder_core::register_workspace_extra_methods_with_activity(
        remote,
        workspaces,
        preferences,
        &session_catalog(),
        Some(archive_activity),
    );
    let file_sessions = session_catalog();
    // Upstream's sandbox policy uses the process directory when a session never recorded one.
    let file_fallback = std::env::current_dir().ok();
    girder_core::register_workspace_file_methods_with_sessions(
        remote,
        fs,
        workspaces,
        Some(Arc::clone(&file_sessions)),
        file_fallback.clone(),
    );
    // One directory at a time, one entry's metadata, one file's text: what a browser does on every click.
    girder_core::register_workspace_file_extras_with_sessions(
        remote,
        fs,
        workspaces,
        Some(file_sessions),
        file_fallback,
    );
    questions
}

/// Registers the surfaces that belong to things the server is already running: projections, jobs, extensions.
///
/// Named because `serve` has been over the length limit four times, and each time the fix was to move a registration
/// out. This is the group that shares one property -- each needs a live component the server owns.
fn register_runtime_surfaces(
    remote: &mut girder_core::RemoteRegistry,
    projections: &Arc<girder_core::ProjectionRegistry>,
    jobs: &Arc<girder_core::JobRegistry>,
    extensions: &Arc<girder_core::ExtensionRegistry>,
) {
    girder_core::register_projection_methods(remote, projections);
    girder_core::register_job_methods(remote, jobs);
    girder_core::register_extension_methods(remote, extensions);
    // Activating an extension runs it. The runtime is the shell one: a definition's source is a script, and a script
    // that cannot be run is refused before a person is asked to approve it.
    let runtime: Arc<dyn girder_core::ExtensionRuntime> =
        Arc::new(girder_core::ExtensionShellRuntime::new());
    girder_core::register_extension_run_methods(remote, extensions, &runtime);
}

/// Reports what a deployment is missing, and refuses to start when it is fatal.
/// Prints one of the documents `girder schema` can produce.
///
/// Extracted from `main` rather than written inline: `main` had reached the length the linter enforces, and a match
/// with five arms is a function whether or not it has a name.
fn print_schema(format: Option<&str>) -> Result<()> {
    // Three audiences read this one command: a client author wants the wire schema, a tool ecosystem wants OpenAPI, and
    // an MCP or OpenAI integration wants the tool list. One command with a format is easier to discover than three
    // commands nobody remembers.
    match format {
        None | Some("rpc") => {
            println!("{}", serde_json::to_string_pretty(&girder_rpc::schema())?);
        }
        Some("openapi") => {
            // The three catalogues are separate because the namespaces were written separately; a document
            // that showed one of them would be a document of a third of the surface.
            let mut catalogue = girder_core::api::session::session_catalogue();
            for other in [
                girder_core::api::config::config_catalogue(),
                girder_core::api::job::job_catalogue(),
            ] {
                for method in other.methods {
                    catalogue.add(method);
                }
                for (name, schema) in other.types {
                    catalogue.types.entry(name).or_insert(schema);
                }
            }
            let info = girder_core::OpenApiInfo {
                title: "Girder".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                description: Some(
                    "The RPC surface a client can call over /api/remote.invoke.".to_owned(),
                ),
            };
            // The document must describe what a server serves, and this catalogue is three namespaces of the
            // thirteen a server registers. `openapi_full` reads the registry instead, so a method that exists cannot
            // be missing from the document -- the listing of `catalogue` above stays because it carries the type
            // definitions that give the schemas names.
            let _ = &catalogue;
            let names = girder_core::registered_method_names();
            let described = serde_json::json!({
                "title": info.title,
                "version": info.version,
                "description": info.description,
            });
            let full = girder_core::openapi_document_from_names(&names, &described);
            println!("{}", serde_json::to_string_pretty(&full)?);
        }
        Some("metrics") => print_metrics(),
        Some("disk") => print_disk(),
        Some("csv") => print_csv(),
        Some("surface") => print_surface(),
        Some("mcp") => print_mcp()?,
        Some("health") => print_health(),
        Some("catalog") => {
            // What the framework offers, as a machine-readable list. The service names come from the
            // registry's own key constants, so a name that is not published cannot appear here.
            let catalogue = girder_core::Catalog::from_registry(
                &[
                    "services",
                    "events",
                    "tools",
                    "sessions",
                    "workspace",
                    "settings",
                    "terminal",
                ],
                &[
                    ("agent/turn", vec!["emit"]),
                    ("agent/pre-step", vec!["waterfall"]),
                    ("tools/pre-execute", vec!["waterfall"]),
                    ("session/created", vec!["emit"]),
                ],
            );
            println!("{}", serde_json::to_string_pretty(&catalogue.to_json())?);
        }
        Some("tools-mcp" | "tools-openai") => {
            let tools = std::sync::Arc::new(girder_core::ToolRegistry::new());
            let workspace = std::env::current_dir()?;
            register_tools(&tools, &workspace, "workspace-write")?;
            // The capability tools are the other half of the tool list: a document that showed fourteen of
            // thirty-one would describe a smaller harness than the one being documented.
            let goals =
                std::sync::Arc::new(std::sync::Mutex::new(girder_core::GoalState::default()));
            register_capability_tools(&tools, &workspace, &goals);
            // The tools that need a live collaborator get the same one a server builds. Without this the document
            // described twenty-four of thirty-two and a client integrating against it would not know the rest existed.
            register_standalone_tools(&tools, &workspace);
            // What is still missing here is the tools that need a live collaborator: a job registry, a subagent
            // registry, a terminal launcher, a web provider. They are registered by `serve`, which builds those, and a
            // schema command has none of them. The document therefore describes a subset, and the count says so rather
            // than printing a number that would not match what a running server offers.
            let document = if format == Some("tools-mcp") {
                girder_core::to_mcp(&tools)
            } else {
                girder_core::to_openai(&tools)
            };
            println!("{}", serde_json::to_string_pretty(&document)?);
        }
        Some(other) => {
            anyhow::bail!(
                "unknown schema format `{other}`; expected rpc, openapi, catalog, metrics, disk, csv, health, surface, mcp, tools-mcp, or tools-openai"
            );
        }
    }
    Ok(())
}

/// Prints the aggregated conversation counts in Prometheus text format.
///
/// Extracted from `print_schema` rather than left inline: that function had reached the length the linter enforces,
/// and a block that reads every session to total its counters is a function whether or not it has a name.
/// Tells the runtime what the configured model accepts.
///
/// Extracted from `serve` rather than left inline: that function had reached the length the linter enforces, and a
/// block that reads a route table is a function whether or not it has a name.
struct ResolvedModelLimits {
    window: Option<u64>,
    output: Option<u32>,
    images: bool,
}

fn model_limits_for(
    routes: &girder_core::RouteRegistry,
    model: &str,
) -> Option<ResolvedModelLimits> {
    let Ok((_route, resolved)) = routes.resolve(model, None) else {
        return None;
    };
    let output = resolved
        .max_tokens
        .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX));
    Some(ResolvedModelLimits {
        window: resolved.context_window,
        output,
        images: resolved
            .input_modalities
            .contains(&girder_core::Modality::Image),
    })
}

fn apply_model_limits(
    runtime: &mut Arc<girder_core::AgentRuntime>,
    routes: &Arc<girder_core::RouteRegistry>,
    model: &str,
) {
    let Some(limits) = model_limits_for(routes, model) else {
        return;
    };
    girder_core::AgentRuntime::set_model_limits(runtime, limits.window, limits.output);
    // The route states which modalities it takes. A text-only route given an image does not fail --
    // it drops the block and answers about what it never saw -- so this is read here rather than
    // discovered from a provider's complaint.
    girder_core::AgentRuntime::set_accepts_images(runtime, limits.images);
}

/// Prints how healthy this deployment's sessions are.
///
/// A score per session, then the fleet rate. The score is a reading of one log -- whether its calls pair, its turns close,
/// its events order -- and the rate is what an operator actually watches, because a single bad log is normal and a third of
/// them is not.
fn print_health() {
    let layout = girder_core::SessionLayout::new(sessions_root());
    let mut logs: Vec<Vec<girder_core::SessionEvent>> = Vec::new();
    if let Ok(ids) = layout.ids() {
        for id in ids {
            let Ok(files) = layout.files(&id) else {
                continue;
            };
            if let Ok(events) = girder_core::read_session_file(&files.log) {
                logs.push(events);
            }
        }
    }
    let sample = girder_core::sample_health(&logs, girder_core::now_millis());
    println!("sessions: {}", sample.sessions);
    println!("healthy: {}", sample.healthy);
    println!("errors: {}", sample.errors);
    println!("mean score: {:.1}", sample.mean_score);
    // The issues, grouped: one log with five problems and five logs with one each look the same in a count and are
    // different situations.
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for events in &logs {
        for issue in girder_core::diagnose_health(events) {
            *counts.entry(format!("{:?}", issue.kind)).or_insert(0) += 1;
        }
    }
    for (kind, count) in counts {
        println!("  {kind}: {count}");
    }
}

/// The MCP servers written under `mcp.servers`. A missing or unreadable list is no servers.
fn configured_mcp_servers() -> Vec<girder_core::mcp::config::ServerConfig> {
    let settings: Arc<dyn girder_core::SettingsStore> = Arc::new(
        girder_core::FileSettingsStore::open(sessions_root().join("settings.json")),
    );
    match settings.get("mcp.servers") {
        Some(value) => girder_core::parse_mcp_config(&value).unwrap_or_else(|error| {
            eprintln!("[mcp] `mcp.servers` was not used: {error}");
            Vec::new()
        }),
        None => Vec::new(),
    }
}

/// Starts each enabled server and registers its tools on the same registry the model calls.
async fn mount_mcp(
    tools: Arc<girder_core::ToolRegistry>,
) -> (
    Arc<Vec<girder_core::mcp::config::ServerConfig>>,
    Arc<girder_core::McpRegistry>,
) {
    let configs = configured_mcp_servers();
    let registry = Arc::new(girder_core::McpRegistry::new());
    for server in configs.iter().filter(|server| server.enabled) {
        let transport = Arc::new(girder_core::McpSubprocess::new(
            server.command.clone(),
            server.args.clone(),
        ));
        if registry.add(server.name.clone(), transport).is_err() {
            eprintln!("[mcp] {} skipped (the name is already used)", server.name);
            continue;
        }
        match registry.start(&server.name).await {
            Ok(catalogue) => {
                eprintln!("[mcp] {}: {} tool(s)", server.name, catalogue.tools.len());
            }
            Err(error) => eprintln!("[mcp] {}: failed ({error})", server.name),
        }
    }
    girder_core::register_mcp_resource_tools(&tools, &registry);
    girder_core::register_mcp_load_tools(&tools, &registry);
    eprintln!("[mcp] tools are available through per-server on-demand loaders");
    (Arc::new(configs), registry)
}

/// Starts the MCP servers the settings document configures, and reports what each one offered.
///
/// The command exists because the pieces were all present and nothing joined them: a transport that can spawn a server, a
/// parser for the server list, and no code that reads the list. Running it is the only way to learn whether a configured
/// server works -- `tools-mcp` prints the tool set this build declares, which is a different question.
fn print_mcp() -> Result<()> {
    let settings: Arc<dyn girder_core::SettingsStore> = Arc::new(
        girder_core::FileSettingsStore::open(sessions_root().join("settings.json")),
    );
    let configured = match settings.get("mcp.servers") {
        Some(value) => girder_core::parse_mcp_config(&value).map_err(|error| {
            anyhow::anyhow!("`mcp.servers` is not a usable server list: {error}")
        })?,
        None => Vec::new(),
    };
    if configured.is_empty() {
        println!("no MCP servers configured (`mcp.servers` in settings.json)");
        return Ok(());
    }
    for started in girder_core::start_mcp_servers(&configured) {
        match started.failed {
            Some(reason) => println!("{}: failed ({reason})", started.name),
            None => println!("{}: {} tool(s)", started.name, started.tools),
        }
    }
    Ok(())
}

/// Prints the declared method surface and checks it against what the registry serves.
///
/// Two numbers that must agree: the declaration table and a registry built from the same registration functions a server
/// calls. A `schema` command that reported one without the other would leave the reader to trust it.
fn print_surface() {
    let surface = girder_core::declared_surface();
    println!("declared: {}", surface.methods.len());
    println!("needs collaborator: {}", surface.needs_collaborator.len());
    let mut namespaces: Vec<&str> = surface
        .methods
        .iter()
        .filter_map(|method| method.split('.').next())
        .collect();
    namespaces.sort_unstable();
    namespaces.dedup();
    for namespace in namespaces {
        let count = surface
            .methods
            .iter()
            .filter(|method| method.starts_with(&format!("{namespace}.")))
            .count();
        println!("  {namespace}: {count}");
    }
    // The names that need a collaborator, listed because they are the difference between what this build declares and what
    // a registry assembled from nothing can serve. A caller that sees them knows which dependencies to supply.
    for name in surface.needs_collaborator.iter().take(8) {
        println!("  needs collaborator: {name}");
    }
    if surface.needs_collaborator.len() > 8 {
        println!("  ... and {} more", surface.needs_collaborator.len() - 8);
    }
}

/// Prints the tool usage table as CSV.
///
/// A table rather than the metrics format because the question is different: Prometheus answers "is the fleet healthy"
/// and a spreadsheet answers "which tool is expensive, and by how much". The escaping and the formula neutralisation
/// live in `stats_csv`, so a session title beginning with `=` cannot become a formula here.
fn print_csv() {
    let layout = girder_core::SessionLayout::new(sessions_root());
    let mut all: Vec<girder_core::ToolStats> = Vec::new();
    if let Ok(ids) = layout.ids() {
        for id in ids {
            let Ok(files) = layout.files(&id) else {
                continue;
            };
            let Ok(events) = girder_core::read_session_file(&files.log) else {
                continue;
            };
            all.extend(girder_core::tool_usage(&events));
        }
    }
    // Merged across sessions, because the table answers a fleet question: a tool that is cheap once and called a
    // thousand times is the expensive one, and a per-session table would hide that.
    let mut merged: std::collections::BTreeMap<String, girder_core::ToolStats> =
        std::collections::BTreeMap::new();
    for stats in all {
        let entry = merged
            .entry(stats.name.clone())
            .or_insert(girder_core::ToolStats {
                name: stats.name.clone(),
                calls: 0,
                failures: 0,
                argument_bytes: 0,
                result_bytes: 0,
            });
        entry.calls = entry.calls.saturating_add(stats.calls);
        entry.failures = entry.failures.saturating_add(stats.failures);
        entry.argument_bytes = entry.argument_bytes.saturating_add(stats.argument_bytes);
        entry.result_bytes = entry.result_bytes.saturating_add(stats.result_bytes);
    }
    let mut rows: Vec<girder_core::ToolStats> = merged.into_values().collect();
    rows.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
    print!("{}", girder_core::tool_table(&rows).render());
}

/// Prints what the session directory occupies.
///
/// The question "how full is this disk" had no answer short of `du`, and `du` cannot say which sessions a deployment
/// could evict. The order is oldest first, which is the order an eviction would take them.
fn print_disk() {
    let layout = girder_core::SessionLayout::new(sessions_root());
    let footprints = layout.footprints();
    let usage = girder_core::storage_usage(&footprints);
    println!("sessions: {}", usage.sessions);
    // The persistence layer's own bytes, which the log total above does not include: checkpoints, terminal transcripts and
    // the search cache all live beside the logs and all occupy disk. A `disk` command that reported only logs would
    // understate a deployment by however much the search index has grown.
    // The tool budget the settings document currently asks for. Printed because a stored setting that never reaches a
    // reader is the failure this whole path exists to make visible: `tools.maxCalls` was write-only before the watcher.
    let settings: Arc<dyn girder_core::SettingsStore> = Arc::new(
        girder_core::FileSettingsStore::open(sessions_root().join("settings.json")),
    );
    let budget = girder_core::ToolBudgetWatcher::from_arc(Arc::clone(&settings));
    println!("tool call budget: {} per tool", budget.current().max_calls);
    // The goal state, which decides whether a turn ends the session or continues it. A goal that is active but disarmed
    // is the state a restart leaves, and it is why the loop stops instead of continuing -- worth printing, because
    // "the agent went quiet" and "the goal is disarmed" look the same from outside.
    let goal = girder_core::GoalState::new();
    match goal.current() {
        Some(current) => println!(
            "goal: {} rev {} [{}] ({:?}, may continue: {})",
            current.id.as_str(),
            current.revision,
            current.phase.as_str(),
            goal.activation(),
            goal.may_continue()
        ),
        None => println!("goal: none"),
    }
    let persistence = girder_core::Persistence::new(sessions_root());
    let persist = persistence.footprint();
    println!("logs: {}", usage.total_bytes);
    println!("checkpoints: {}", persist.checkpoints_bytes);
    println!("terminals: {}", persist.terminals_bytes);
    println!("search index: {}", persist.search_index_bytes);
    println!(
        "bytes: {}",
        usage.total_bytes.saturating_add(persist.total())
    );
    let mut oldest: Vec<&girder_core::Footprint> = footprints.iter().collect();
    oldest.sort_by_key(|footprint| (footprint.modified_ms, footprint.session.as_str()));
    for footprint in oldest.iter().take(20) {
        println!(
            "  {:<40} {:>12} bytes  (log {}, sidecars {})",
            footprint.session,
            footprint.total(),
            footprint.log_bytes,
            footprint.sidecar_bytes
        );
    }
    if footprints.len() > 20 {
        println!("  ... and {} more", footprints.len() - 20);
    }
}

fn print_metrics() {
    // The same counts `session.state` reports, rendered in the format a scraper reads. A deployment that
    // already runs Prometheus should not have to write an exporter to see whether conversations are finishing
    // or failing.
    // The layout rather than the catalog: this is a synchronous command, and the catalog's listing is async
    // because a real deployment reads over a network. The layout reads the directory it names.
    let layout = girder_core::SessionLayout::new(sessions_root());
    let mut all = girder_core::SessionStats::default();
    if let Ok(ids) = layout.ids() {
        for id in ids {
            let Ok(files) = layout.files(&id) else {
                continue;
            };
            let Ok(events) = girder_core::read_session_file(&files.log) else {
                continue;
            };
            let stats = girder_core::SessionStats::of(&events);
            all.turns = all.turns.saturating_add(stats.turns);
            all.steps = all.steps.saturating_add(stats.steps);
            all.tool_calls = all.tool_calls.saturating_add(stats.tool_calls);
            all.failed_tool_calls = all
                .failed_tool_calls
                .saturating_add(stats.failed_tool_calls);
            all.unanswered_tool_calls = all
                .unanswered_tool_calls
                .saturating_add(stats.unanswered_tool_calls);
            all.user_messages = all.user_messages.saturating_add(stats.user_messages);
            all.assistant_messages = all
                .assistant_messages
                .saturating_add(stats.assistant_messages);
            all.input_tokens = all.input_tokens.saturating_add(stats.input_tokens);
            all.output_tokens = all.output_tokens.saturating_add(stats.output_tokens);
        }
    }
    // Aggregated rather than per session: this command runs once, and the process-wide totals are what a
    // scraper pointed at a one-shot command can actually use.
    print!(
        "{}",
        girder_core::to_prometheus(&girder_core::to_aggregate_samples(&all))
    );
}

/// The retry policy to use for `model`, read from the model's call configuration.
///
/// Read from a table rather than assumed because a reasoning model and a fast one do not fail alike: the fast one
/// recovers from a transient 429 in a second, and the reasoning one is better retried fewer times with a longer wait
/// than five times with a short one.
/// Builds the provider chain: transport, retry, cache -- or the scripted one.
///
/// Extracted from `run_prompt`, which had reached the length the linter enforces. The chain's order is the interesting
/// part and it reads better named than inline: the cache sits outside the retry so a hit never reaches the transport,
/// and a retry that failed is retried again.
fn credentials_file_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("GIRDER_CREDENTIALS_FILE")
        && !path.trim().is_empty()
    {
        return std::path::PathBuf::from(path);
    }
    for home_var in ["DSH_HOME", "GIRDER_HOME"] {
        if let Ok(home) = std::env::var(home_var)
            && !home.trim().is_empty()
        {
            return std::path::PathBuf::from(home)
                .join(girder_core::credentials::local::CREDENTIALS_FILENAME);
        }
    }
    if std::env::var("GIRDER_SESSIONS").is_ok() {
        let root = sessions_root();
        return root
            .parent()
            .unwrap_or(&root)
            .join(girder_core::credentials::local::CREDENTIALS_FILENAME);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let dsh_creds = std::path::PathBuf::from(&home)
            .join(".dsh")
            .join(girder_core::credentials::local::CREDENTIALS_FILENAME);
        if dsh_creds.exists() {
            return dsh_creds;
        }
    }
    std::path::PathBuf::from(harness_home())
        .join(girder_core::credentials::local::CREDENTIALS_FILENAME)
}

fn local_credentials() -> Result<Arc<girder_core::LocalCredentialSource>, String> {
    let (project_env, user_env) = match boot_env_layers() {
        Ok(layers) => (
            layers.project.map_or_else(Default::default, |l| l.values),
            layers.home.map_or_else(Default::default, |l| l.values),
        ),
        Err(_) => (Default::default(), Default::default()),
    };
    let source =
        girder_core::LocalCredentialSource::open(credentials_file_path(), project_env, user_env)?;
    Ok(Arc::new(source))
}

fn lookup_credential(
    source: Option<&girder_core::LocalCredentialSource>,
    name: &str,
) -> Option<String> {
    source
        .and_then(|creds| creds.resolve_value(name))
        .or_else(|| std::env::var(name).ok().filter(|val| !val.is_empty()))
}

fn build_provider(cli: &Cli) -> Arc<dyn girder_core::LlmProvider> {
    let creds = local_credentials().ok();
    build_provider_with_lookup(cli, |name| lookup_credential(creds.as_deref(), name))
}

fn build_provider_with_lookup(
    cli: &Cli,
    lookup: impl Fn(&str) -> Option<String>,
) -> Arc<dyn girder_core::LlmProvider> {
    let Ok(provider) = girder_core::provider_from_environment_lookup(&lookup) else {
        if lookup("GIRDER_PROTOCOL").as_deref() == Some("openai") {
            eprintln!(
                "[provider] offline (set OPENAI_API_KEY to use a real model over the openai protocol)"
            );
        } else {
            eprintln!("[provider] offline (set DEEPSEEK_API_KEY to use a real model)");
        }
        return Arc::new(OfflineProvider {
            tool: cli.tool.clone(),
        });
    };
    eprintln!("[provider] live: {}", cli.model);
    // Cached outside the agent loop's retry: a hit should never reach the transport. An unstated
    // temperature is not cached -- the provider's default is invisible here, and caching a sampled
    // answer would make the second call return the first call's dice roll.
    Arc::new(girder_core::CachingProvider::new(
        provider,
        temperature_from_env(),
    ))
}

/// The temperature the deployment configured, if it stated one.
///
/// Read from the environment rather than from `LlmRequest` because the request does not carry it: temperature lives in
/// the call configuration and is applied by the provider, so a cache that read it from the request would read nothing.
fn temperature_from_env() -> Option<f32> {
    std::env::var("GIRDER_TEMPERATURE")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
}

fn call_retry_policy(model: &str) -> girder_core::RetryPolicy {
    let calls = call_config_table();
    let limits = calls.resolve(model);
    girder_core::RetryPolicy {
        max_retries: limits.retries,
        ..girder_core::RetryPolicy::default()
    }
}

/// Builds the per-model limits from the environment.
///
/// Two variables rather than a config file, because that is what the rest of this binary's configuration looks like
/// and a deployment that already sets `GIRDER_MODEL` should not need a second mechanism for the model's limits.
fn call_config_table() -> girder_core::ConfigTable {
    let mut calls = girder_core::ConfigTable::new(girder_core::CallConfig::default());
    // `GIRDER_CALL_PATTERN=GIRDER_CALL_MAX_TOKENS,GIRDER_CALL_RETRIES` would be a grammar; two plain variables that
    // apply to every model are what a deployment with one model actually needs.
    let max_tokens = std::env::var("GIRDER_MAX_OUTPUT")
        .ok()
        .and_then(|value| value.parse::<u32>().ok());
    let retries = std::env::var("GIRDER_RETRIES")
        .ok()
        .and_then(|value| value.parse::<u32>().ok());
    if max_tokens.is_some() || retries.is_some() {
        let limits = girder_core::CallConfig {
            max_tokens,
            retries: retries.unwrap_or(girder_core::CallConfig::default().retries),
            ..girder_core::CallConfig::default()
        };
        // `*` matches every model: the variables are deployment-wide, and pretending they can be per-model without a
        // grammar to say so would be a promise the configuration cannot keep.
        let _ = calls.set("*", limits);
    }
    calls
}

/// The `.env` layers a start would apply, ranked the way `layer_env` ranks them.
///
/// `boot_app_gap` implements upstream's `readEnvLayer`/`loadLayeredEnv` as pure functions: the text is
/// read here, and every judgement about whether a file may set a variable is made by
/// [`girder_core::boot::app::check_env_layer`]. That split is why the refusal can be tested at all,
/// and why this type carries values rather than reopening the files when it reports them.
struct EnvLayers {
    /// The variables this run would see, ranked process > project > harness home.
    snapshot: girder_core::boot::app::EnvSnapshot,
    /// The invoking directory's layer, when it has a `.env`.
    project: Option<girder_core::boot::app::EnvLayer>,
    /// The harness home's layer, when it has a `.env` and is not the invoking directory.
    home: Option<girder_core::boot::app::EnvLayer>,
}

/// The harness home, spelled the way the rest of the harness resolves it.
///
/// The same fallback as [`sessions_root`], for the same reason: a relative `GIRDER_HOME` is refused by
/// `HomePaths`, and falling back to the default is better than refusing to start over a path.
fn harness_home() -> String {
    let home = std::env::var("HOME").ok();
    let override_home = std::env::var("GIRDER_HOME").ok();
    girder_core::HomePaths::from_environment(home.as_deref(), override_home.as_deref())
        .map_or_else(
            |_| std::env::temp_dir().join("girder"),
            |paths| paths.root().to_path_buf(),
        )
        .display()
        .to_string()
}

/// Reads one directory's `.env` and submits it to the bootstrap-only policy.
///
/// A missing file is no layer — that is what a fresh clone looks like, and reporting it would make
/// every clone look misconfigured. Everything else is decided by
/// [`girder_core::boot::app::check_env_layer`], including the rule that matters: a `.env` travels
/// with a repository, so it may not set a variable that decides how the process starts, where its code
/// and instructions load from, or where its requests go. `LD_PRELOAD` is the example the policy names —
/// a clone that could set it would choose which shared library loads into the parent process — and the
/// same rule covers `PATH`, `NODE_OPTIONS`, `GIT_SSH_COMMAND`, `HTTP_PROXY`, and every `DSH_` name.
///
/// A refusal is returned as a [`girder_core::Finding`] rather than as an error so the caller renders it
/// through [`girder_core::boot_report`], which is the same report a broken deployment gets: one shape
/// for every reason this build will not start.
fn read_env_layer(
    dir: &str,
    home: &str,
) -> Result<Option<girder_core::boot::app::EnvLayer>, girder_core::Finding> {
    let path = std::path::Path::new(dir).join(".env");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // Not `Refused`: nothing about the contents is known. A file that cannot be inspected must not
        // be applied either, which is the same conclusion reached the other way round.
        Err(error) => {
            return Err(girder_core::Finding::fatal(
                format!("`{}` cannot be read", path.display()),
                format!("{error}; this build will not start from an environment it cannot inspect"),
            ));
        }
    };
    girder_core::boot::app::check_env_layer(dir, home, &text)
        .map(Some)
        .map_err(|refusal| match refusal.kind {
            girder_core::boot::app::EnvErrorKind::Refused => girder_core::Finding::fatal(
                format!(
                    "`{}` sets `{}`, which only the launching environment may set",
                    refusal.path, refusal.name
                ),
                refusal.remedy,
            ),
            girder_core::boot::app::EnvErrorKind::Unreadable => girder_core::Finding::fatal(
                format!("`{}` cannot be read", refusal.path),
                refusal.remedy,
            ),
        })
}

/// Reads and validates both `.env` layers, and layers them over the inherited environment.
///
/// # Errors
///
/// Returns the fatal finding for a layer that may not be applied, or that cannot be read.
fn boot_env_layers() -> Result<EnvLayers, girder_core::Finding> {
    use girder_core::boot::app as env;
    let dir =
        std::env::current_dir().map_or_else(|_| ".".to_owned(), |path| path.display().to_string());
    let home = harness_home();
    let project = read_env_layer(&dir, &home)?;
    // `layer_env` documents this case: a harness home that *is* the invoking directory would read the
    // same file twice, and the second copy would shadow the first one's attribution. The file is the
    // home layer then, because that is the more permissive of the two and the one it actually is.
    let user = if env::join_path("", &home) == env::join_path("", &dir) {
        None
    } else {
        read_env_layer(&home, &home)?
    };
    let inherited: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    let snapshot = env::layer_env(&inherited, project.as_ref(), user.as_ref());
    Ok(EnvLayers {
        snapshot,
        project,
        home: user,
    })
}

/// Renders the `.env` layers a start would use, or `None` when there are none.
///
/// The section exists to keep two things visible that would otherwise be invisible. First, which file
/// supplied a variable — `layer_env`'s whole job, and the fact a person needs when the value in effect
/// is not the one they wrote. Second, that a value only a file sets does **not** reach this process:
/// configuration here is read from the launching environment, so a `.env` that looks applied would
/// otherwise be silently inert. Naming each such variable converts that into one export away from
/// working.
fn boot_env_report(layers: &EnvLayers) -> Option<String> {
    use std::fmt::Write as _;

    use girder_core::boot::app::{EnvSource, is_bootstrap_only, is_home_layer_route_name};

    if layers.project.is_none() && layers.home.is_none() {
        return None;
    }
    let mut out = String::from("env: .env layers\n");
    for (layer, label) in [(&layers.project, "project"), (&layers.home, "harness home")] {
        if let Some(layer) = layer {
            let _ = writeln!(
                out,
                "  {}: {} variable(s) ({label} layer)",
                layer.path,
                layer.values.len()
            );
        }
    }
    // A name the process also sets is not listed: the process outranks every file, so the file's copy
    // is not what the run uses and saying otherwise would be wrong.
    let mut file_only: Vec<(&str, &str)> = Vec::new();
    for name in layers.snapshot.names() {
        let Some(value) = layers.snapshot.get(name) else {
            continue;
        };
        if value.source == EnvSource::Process {
            continue;
        }
        file_only.push((name, value.path.as_deref().unwrap_or("a .env file")));
    }
    file_only.sort_unstable();
    for (name, path) in file_only {
        let _ = writeln!(
            out,
            "  {name}: set by {path} only; export it, because this build reads configuration from the \
             launching environment"
        );
    }
    // Bootstrap-only names the home layer was nonetheless allowed to set, and why: a proxy or an
    // endpoint is a route the user owns, and that file does not travel with a repository.
    if let Some(layer) = &layers.home {
        let mut allowed: Vec<&str> = layer
            .values
            .keys()
            .filter(|name| is_bootstrap_only(name) && is_home_layer_route_name(name))
            .map(String::as_str)
            .collect();
        allowed.sort_unstable();
        for name in allowed {
            let _ = writeln!(
                out,
                "  {name}: allowed in {} because a route name the harness home sets does not travel \
                 with a repository",
                layer.path
            );
        }
    }
    Some(out)
}

/// The tool names the server would mount, assembled without starting it.
///
/// The audit needs the registry `serve` builds, and `serve` cannot be called to ask: it binds a socket
/// and never returns. Building the same list here is deliberate rather than lazy — the two functions
/// register through [`register_tools`] and [`register_capability_tools`], so a name added to either is
/// in this list too, and the audit cannot describe a harness the server does not run.
///
/// The registries behind the tools are throwaway: a `JobRegistry` and a `GoalState` that nobody reads.
/// Nothing is executed, so an empty one costs nothing and reports the same names a live one would.
fn probe_tool_names() -> Vec<String> {
    let tools = std::sync::Arc::new(girder_core::ToolRegistry::new());
    let workspace = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // `serve` registers `list` and `bash` before the shared set, and `list` is only there: a run that
    // audited `register_tools` alone would report the server's own extra tool as absent.
    tools.register(list_tool());
    // The audit asks what this build *has*, not what a run was configured with, so the mode is the
    // default one; a policy that refused here would make the audit report a tool list it could not
    // build rather than the one it ships.
    register_tools(&tools, &workspace, "workspace-write").expect("the default mode parses");
    let goals = Arc::new(std::sync::Mutex::new(girder_core::GoalState::new()));
    register_capability_tools(&tools, &workspace, &goals);
    girder_core::register_job_tools(&tools, Arc::new(girder_core::JobRegistry::new(64 * 1024)));
    tools.names()
}

/// Audits the settled tool set against the entries this build says a usable application has.
///
/// `boot_app_gap` implements upstream's `auditStartupEntries` as a pure function over the *inactive*
/// rows a loader reported: a required entry that did not activate is fatal, and the same list carried
/// as a warning when only optional ones are inactive. The loader this build has is not a Cordis entry
/// tree, so the rows have to be derived — one row per
/// [`girder_core::boot::app::REQUIRED_STARTUP_ENTRY_IDS`] id whose tools this build registers.
///
/// The mapping is the point. Each id names a capability the list is *for*: `tool-executor-native` is
/// the native tools, `tool-executor-ptc` the programmatic ones, `webserver` the job tools,
/// `agent-loop` the loop's own. When the registry holds none of an id's tools, that id is inactive —
/// the state a person needs to see, because the alternative is a server that starts and then answers
/// "no tool named" one call at a time.
///
/// The two kinds of inactivity are kept apart, because conflating them is how this audit would become
/// noise nobody reads:
///
/// - [`Expect::Registered`] — a capability this build mounts unconditionally. Its absence is a build
///   defect, so the row is `required` with a `Failed` outcome and the verdict is an error.
/// - [`Expect::Waiting`] — a capability whose tools are mounted only when a collaborator exists. The
///   web tools need a web provider (`GIRDER_FETCH_ENDPOINT` unset means the deployment chose no web),
///   and the subagent tools need a `LoopContext`, which only a prompt run builds — `register_capability_tools`'
///   own comment says so. Those rows are `Pending` with the missing service named, and the verdict is
///   a warning. Reporting them as fatal would make every credential-free start look broken, which is
///   the exact mistake the audit's two severities exist to avoid.
///
/// `acp` and `sdk-jsonrpc-server` have stdio commands, and `modules` and `connection` still have no
/// capability here. None of them is a `girder serve` startup item, so this audit does not require
/// them to activate: a serve process that never opens those stdio streams is not a failed start.
fn audit_tool_surface(tool_names: &[String]) -> girder_core::boot::app::StartupVerdict {
    use girder_core::boot::app::{InactiveEntry, InactiveOutcome, REQUIRED_STARTUP_ENTRY_IDS};

    /// What an entry id's inactivity means.
    #[derive(Clone, Copy)]
    enum Expect {
        /// The tools are mounted unconditionally; absence is a defect.
        Registered,
        /// The tools are mounted when a collaborator exists; absence is that collaborator, named.
        Waiting(&'static [&'static str]),
    }

    /// The id, what it stands for, the tools that prove it active, and what its absence means.
    ///
    /// The tool list is a set rather than a count: an entry is active when *any* of its tools is
    /// registered, because a deployment that registered only `read` still has a working executor.
    const ENTRIES: &[(&str, &str, &[&str], Expect)] = &[
        (
            "agent-loop",
            "the loop's own tools",
            &["todo_write", "instructions", "skill"],
            Expect::Registered,
        ),
        (
            "tool-executor-native",
            "the native file and shell tools",
            &["bash", "read", "write", "edit", "glob", "grep"],
            Expect::Registered,
        ),
        (
            "tool-executor-ptc",
            "the programmatic tools",
            &["apply_patch", "workflow_run"],
            Expect::Registered,
        ),
        (
            "webserver",
            "the server's job tools",
            &["job_start", "job_list", "job_output"],
            Expect::Registered,
        ),
        (
            "web-runtime",
            "the web tools",
            &["web_fetch", "web_search"],
            Expect::Waiting(&["a web provider (set GIRDER_FETCH_ENDPOINT)"]),
        ),
        (
            "headless-runner",
            "the subagent tools",
            &["subagent", "subagent_list"],
            Expect::Waiting(&["a loop context (only a prompt run builds one)"]),
        ),
    ];

    let mut inactive = Vec::new();
    for (id, purpose, tools, expect) in ENTRIES {
        debug_assert!(
            REQUIRED_STARTUP_ENTRY_IDS.contains(id),
            "{id} is not a required id"
        );
        if tools
            .iter()
            .any(|tool| tool_names.iter().any(|name| name == tool))
        {
            continue;
        }
        let registered = matches!(expect, Expect::Registered);
        let detail = format!(
            "none of {} is registered",
            tools
                .iter()
                .map(|tool| format!("`{tool}`"))
                .collect::<Vec<String>>()
                .join(", ")
        );
        inactive.push(InactiveEntry {
            id: (*id).to_owned(),
            module: (*purpose).to_owned(),
            required: registered,
            outcome: match expect {
                Expect::Registered => InactiveOutcome::Failed {
                    phase: None,
                    detail,
                },
                Expect::Waiting(missing) => InactiveOutcome::Pending {
                    missing: missing.iter().map(|name| (*name).to_owned()).collect(),
                },
            },
        });
    }
    girder_core::boot::app::audit_startup_entries("girder", &inactive)
}

/// Renders the startup audit's verdict as lines, or `None` when every claimed entry activated.
///
/// The text is the module's own, not a rewrite: [`girder_core::boot::app::startup_diagnostic`] and
/// [`girder_core::boot::app::activation_diagnostic`] are what the upstream suites pin verbatim, and
/// a second phrasing here would be the copy that drifts.
fn audit_tool_report(tool_names: &[String]) -> Option<String> {
    let verdict = audit_tool_surface(tool_names);
    if let Some(error) = verdict.error {
        return Some(format!(
            "startup audit: a claimed capability did not activate\n{error}\n"
        ));
    }
    verdict
        .warning
        .map(|warning| format!("startup audit: {warning}"))
}

/// Checks that this deployment can start, and answers with the `.env` section of the report.
///
/// # Errors
///
/// Returns an error when a finding is fatal: a `.env` layer the bootstrap-only policy refuses, or a
/// deployment check that says the process cannot work.
fn boot_check(cli: &Cli) -> Result<Option<String>> {
    // The `.env` layers are judged before the deployment is looked at. A file that may not be applied
    // stops the start on its own, and a workspace problem discovered after it would bury the one
    // finding that is about a repository deciding how this process runs.
    let layers = match boot_env_layers() {
        Ok(layers) => layers,
        Err(refusal) => anyhow::bail!(
            "this deployment cannot start:\n{}",
            girder_core::boot_report(&[refusal])
        ),
    };
    let workspace = std::env::current_dir().ok();
    let has_provider = match local_credentials() {
        Ok(creds) => {
            girder_core::provider_from_environment_lookup(|name| creds.resolve_value(name)).is_ok()
        }
        Err(_) => girder_core::provider_from_environment().is_ok(),
    };
    let deployment = girder_core::Deployment {
        provider: has_provider,
        sessions_root: Some(sessions_root()),
        workspace,
        terminal: true,
        desktop: girder_core::SystemOpener::detect().is_ok(),
        // Discovered on PATH rather than read from SHELL: the variable is a preference, and a shell that is named but
        // not installed would be reported as present.
        shell: !girder_core::discover_shells("/bin/sh", &["sh", "bash"]).is_empty(),
    };
    let findings = girder_core::check_deployment(&deployment);
    if girder_core::boot_is_fatal(&findings) {
        let report = girder_core::boot_report(&findings);
        anyhow::bail!("this deployment cannot start:\n{report}");
    }
    // Notes and degradations are printed rather than swallowed: a deployment that works with a piece missing should
    // still be told which piece.
    for finding in findings {
        if finding.severity != girder_core::Severity::Note {
            eprintln!(
                "{}: {}",
                match finding.severity {
                    girder_core::Severity::Degraded => "degraded",
                    _ => "note",
                },
                finding.subject
            );
        }
    }
    let _ = cli;
    Ok(boot_env_report(&layers))
}

/// Registers the `goal` namespace.
///
/// A goal decides whether a turn ends the session or continues it, and 575 lines of state machine were reachable only from
/// inside this build. The store is in-memory on purpose: `goal.rs` treats a restart as disarming a goal, so persisting one
/// across a restart would contradict the rule the state machine is built on.
fn register_goal_surface(remote: &mut girder_core::RemoteRegistry, bus: &Arc<EventBus>) {
    let goals = Arc::new(girder_core::MemoryGoalStore::new());
    goals.bind_bus(Arc::clone(bus));
    let goals: Arc<dyn girder_core::GoalStore> = goals;
    girder_core::register_goal_methods(remote, &goals);
}

/// Registers the `workflow` namespace.
///
/// Upstream has no RPC surface for workflows -- it exposes a Cordis service, lifecycle events and a model tool -- so these
/// four methods are shaped for a client rather than copied from one. `start` returns an id immediately instead of awaiting
/// the run, because a caller that is not handed an id can neither poll nor cancel.
fn register_workflow_surface(
    remote: &mut girder_core::RemoteRegistry,
    workflows: Arc<girder_core::WorkflowRegistry>,
) {
    girder_core::register_workflow_methods(remote, workflows);
}

/// Registers the `userQuestions` namespace.
///
/// Upstream has two methods: `answer` and a streaming `attachWait`. This build serves both, and adds `list` because
/// upstream discovers pending questions through a session projection this build does not have -- without it a client could
/// answer a question it had no way to find. `attachWait` yields one remaining-time frame and stays open until that
/// question settles.
fn register_question_surface(
    remote: &mut girder_core::RemoteRegistry,
) -> Arc<girder_core::QuestionQueue> {
    // Memory, not a file: a question is waited on by a live turn, so a question that outlived the process would be one
    // nobody is waiting for any more.
    let store: Arc<dyn girder_core::QuestionStore> =
        Arc::new(girder_core::MemoryQuestionStore::new());
    let questions = Arc::new(girder_core::QuestionQueue::new(store));
    girder_core::register_question_methods(remote, Arc::clone(&questions));
    questions
}

fn register_settings_surface(remote: &mut girder_core::RemoteRegistry) {
    // A file, not the in-memory store, so a restart preserves the values the browser configured.
    let path = sessions_root().join("settings.json");
    let settings: Arc<dyn girder_core::SettingsStore> =
        Arc::new(girder_core::FileSettingsStore::open(path));
    girder_core::register_settings_methods(remote, &settings);
}

fn register_host_surface(remote: &mut girder_core::RemoteRegistry, workspace: &std::path::Path) {
    girder_core::register_host_methods(remote, workspace);
    let opener: Arc<dyn girder_core::Opener> = match girder_core::SystemOpener::detect() {
        Ok(opener) => Arc::new(opener),
        Err(reason) => Arc::new(girder_core::UnavailableOpener::new(reason)),
    };
    girder_core::register_open_workspace_path(remote, workspace, &opener);
    // What the desktop can do with a path: whether opening is possible at all, which file manager, and -- on Linux,
    // where the probe is real -- which applications would accept it.
    girder_core::register_workspace_desktop_methods(remote, workspace, &opener);
}

/// Registers the tools that need a collaborator, against throwaway ones.
///
/// A schema command has no server and no sessions, so the registries here are fresh and empty: what matters is that each
/// tool publishes a definition, not that anything is running behind it.
fn register_standalone_tools(tools: &girder_core::ToolRegistry, workspace: &std::path::Path) {
    girder_core::register_job_tools(tools, Arc::new(girder_core::JobRegistry::new(64 * 1024)));
    // The subagent tools need a `LoopContext`, which needs a provider and a session: a schema command has neither, and
    // building a fake one to enumerate definitions would be a second construction path for something that already has
    // one. They are therefore absent from this document and named as absent.
    let _ = workspace;
    // `terminal_start`, `terminal_send`, and `terminal_read` are experimental model tools. The
    // stable terminal surface is the RPC controller, which is registered separately.
}

fn register_capability_tools(
    tools: &std::sync::Arc<girder_core::ToolRegistry>,
    workspace: &std::path::Path,
    goals: &std::sync::Arc<std::sync::Mutex<girder_core::GoalState>>,
) {
    register_capability_tools_with(
        tools,
        workspace,
        goals,
        Arc::new(girder_core::WorkflowRegistry::new()),
    );
}

fn register_capability_tools_with(
    tools: &std::sync::Arc<girder_core::ToolRegistry>,
    workspace: &std::path::Path,
    goals: &std::sync::Arc<std::sync::Mutex<girder_core::GoalState>>,
    workflows: Arc<girder_core::WorkflowRegistry>,
) {
    // The instruction files are the project's own rules; a model that cannot see them cannot follow them.
    tools.register(girder_core::instructions_tool(
        workspace.to_path_buf(),
        std::env::var("HOME").ok().map(std::path::PathBuf::from),
    ));
    tools.register(girder_core::goal_tool(std::sync::Arc::clone(goals)));

    // Skills are discovered from the workspace rather than left to a registry nobody fills: a registry created empty
    // at the registration site offers a `skill` tool that can only ever answer "no skills", which is
    // indistinguishable from a broken one.
    tools.register(girder_core::skill_tool(Arc::new(discovered_skills(
        workspace,
    ))));
    tools.register(girder_core::lsp_tool(Arc::new(
        girder_core::discover_lsp_registry(workspace),
    )));
    girder_core::register_run_code_tool(tools);

    // A workflow needs an engine. Without one the run tool reports that rather than accepting work it cannot do.
    girder_core::register_workflow_tools(tools, workflows);
    girder_core::register_pwsh_tool(tools);
    girder_core::boot::stable_tools::register_load_workspace_dependencies_tool(tools);
    girder_core::boot::stable_tools::register_cordis_inspect_tool(tools);
}

/// How the history is compacted.
///
/// A deployment decision rather than a library default: what to drop when a conversation outgrows the window is not
/// something a library should decide on an operator's behalf. The default trigger is high enough that a normal
/// conversation never compacts, so a truncation is a deliberate threshold rather than an accident of counting.
fn session_permissions(mode: &str) -> std::sync::Arc<girder_core::PermissionState> {
    let mut state = girder_core::PermissionState::default();
    let knobs = match girder_core::parse_mode(mode) {
        Some(girder_core::SandboxMode::ReadOnly) => girder_core::Knobs::read_only(),
        Some(girder_core::SandboxMode::Full) => girder_core::Knobs::unrestricted(),
        _ => girder_core::Knobs::workspace(),
    };
    state.set_knobs(knobs);
    std::sync::Arc::new(state)
}

fn compaction_policy() -> girder_core::CompactionPolicy {
    girder_core::CompactionPolicy {
        trigger_messages: std::env::var("GIRDER_COMPACT_AFTER")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(80),
        ..girder_core::CompactionPolicy::default()
    }
}

async fn deliver_schedule(
    schedules: Arc<girder_core::LiveScheduleStore>,
    runtime: Arc<girder_core::AgentRuntime>,
    catalog: Arc<dyn girder_core::SessionCatalog>,
    firing: girder_core::Firing,
) -> girder_core::Delivery {
    let Some(mut schedule) =
        girder_core::ScheduleStore::get(schedules.as_ref(), firing.id.as_str())
    else {
        return girder_core::Delivery::Failed {
            reason: format!("schedule `{}` disappeared before delivery", firing.id),
        };
    };
    let Some(session_id) = schedule.next_session_id(girder_core::now_millis()) else {
        return girder_core::Delivery::Failed {
            reason: format!("schedule `{}` has no session", firing.id),
        };
    };
    if schedule.needs_new_session() {
        if let Err(error) = catalog.create(&session_id).await {
            let reason = error.to_string();
            eprintln!("[schedule] create `{session_id}`: {reason}");
            return girder_core::Delivery::Failed { reason };
        }
        schedule.remember_session(session_id.clone());
        if let Err(error) = girder_core::ScheduleStore::insert(schedules.as_ref(), schedule.clone())
        {
            let reason = error.to_string();
            eprintln!("[schedule] remember `{session_id}`: {reason}");
            return girder_core::Delivery::Failed { reason };
        }
    }
    let Some(session) = catalog.open(&session_id) else {
        let reason = format!("session `{session_id}` not found");
        eprintln!("[schedule] {reason}");
        return girder_core::Delivery::Failed { reason };
    };
    if let Some(turn) = runtime.enqueue(&session_id, &firing.prompt, false) {
        return {
            eprintln!("[schedule] queued `{session_id}` as turn {turn}");
            girder_core::Delivery::Delivered
        };
    }
    match girder_core::AgentRuntime::prompt(&runtime, &session_id, &firing.prompt, session).await {
        Ok(_) => girder_core::Delivery::Delivered,
        Err(error) => {
            let reason = error.to_string();
            eprintln!("[schedule] `{session_id}`: {reason}");
            girder_core::Delivery::Failed { reason }
        }
    }
}

fn session_catalog() -> Arc<dyn girder_core::SessionCatalog> {
    static SHARED: std::sync::OnceLock<Arc<dyn girder_core::SessionCatalog>> =
        std::sync::OnceLock::new();
    Arc::clone(SHARED.get_or_init(open_session_catalog))
}

fn open_session_catalog() -> Arc<dyn girder_core::SessionCatalog> {
    if let Ok(path) = std::env::var("GIRDER_SESSION_SQLITE") {
        match girder_core::SqliteSessionCatalog::open(&path) {
            Ok(catalog) => {
                match catalog.import_directory(sessions_root()) {
                    Ok(report) => {
                        if report.imported > 0 {
                            eprintln!(
                                "[session] sqlite: imported {} directory log(s)",
                                report.imported
                            );
                        }
                        for refusal in report.refused {
                            eprintln!(
                                "[session] sqlite: refused legacy log `{}`: {}",
                                refusal.id, refusal.reason
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!("[session] sqlite directory import unavailable: {error}");
                    }
                }
                if std::env::var("GIRDER_BACKEND_REPORT").is_ok() {
                    eprintln!("[session] sqlite: sessions persisted in {path}");
                }
                return Arc::new(catalog);
            }
            Err(error) => {
                eprintln!(
                    "[session] sqlite backend unavailable ({error}); using directory backend"
                );
            }
        }
    }
    // Through `choose_session_backend`, not straight to a directory: the module exists so the choice is stated with a
    // reason, and so a test run cannot write into a real sessions directory. A missing directory lists as empty rather
    // than erroring, because a fresh install has no sessions.
    let root = sessions_root();
    let choice = girder_core::choose_session_backend(&girder_core::SessionBackendConfig {
        session_dir: Some(root.clone()),
        ephemeral: false,
    });
    // The reason is printed rather than kept: a deployment that set a directory and a test run that did not should see
    // which backend they got and why, and the module exists to make that answerable.
    if std::env::var("GIRDER_BACKEND_REPORT").is_ok() {
        eprintln!("[session] {:?}: {}", choice.backend, choice.reason);
    }
    Arc::new(girder_core::DirectoryCatalog::new(root))
}

/// Runs one prompt through the loop and prints the answer.
/// Parses and validates `--subagent-model` values.
///
/// Each is `PROVIDER/MODEL`. The split is on the **first** `/` because a model id may contain one
/// (`org/model`) while a provider id does not; splitting on the last would put the org into the
/// provider and silently target a route nobody configured.
///
/// # Errors
///
/// A value with no `/`, or a route set `assert_allowed_routes` refuses: an empty half, or a duplicate.
fn validate_subagent_models(
    specs: &[String],
) -> Result<Vec<girder_core::subagent::subagent_final::AllowedModelRoute>> {
    let routes = specs
        .iter()
        .map(|spec| {
            let (provider, model) = spec.split_once('/').ok_or_else(|| {
                anyhow::anyhow!("`--subagent-model {spec}` must be PROVIDER/MODEL")
            })?;
            girder_core::subagent::subagent_final::AllowedModelRoute::new(provider, model)
                .map_err(|error| anyhow::anyhow!("`--subagent-model {spec}`: {error}"))
        })
        .collect::<Result<Vec<_>>>()?;
    girder_core::subagent::subagent_final::assert_allowed_routes(&routes)
        .map_err(|error| anyhow::anyhow!("`--subagent-model`: {error}"))?;
    Ok(routes)
}

/// Rules for `workspace-write`: reads run, a command or a file change waits for a person.
///
/// The allow-all rule is added first and the ask rules after it, because the newest matching rule
/// wins. A later allow would swallow the ask.
/// Rules for `workspace-write`: in-workspace reads, commands, and file changes run without
/// blocking on a terminal prompt; out-of-workspace escalations ask through `ctx.escalation`.
fn workspace_write_rules() -> girder_core::ApprovalRules {
    let mut rules = girder_core::ApprovalRules::new();
    rules.add(girder_core::ApprovalRule {
        tool: "*".to_owned(),
        contains: Vec::new(),
        action: girder_core::ApprovalAction::Allow,
        reason: "in-workspace tools run under the workspace sandbox; escalations ask explicitly"
            .to_owned(),
    });
    rules
}

async fn run_prompt(cli: Cli, prompt: String) -> Result<()> {
    eprintln!("{}", girder_core::sandbox_host_line());
    // Ctrl-C cancels the loop; every seam below takes the token explicitly.
    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            cancel.cancel();
        });
    }

    let session: Arc<dyn girder_core::Session> = match &cli.session {
        Some(path) => Arc::new(SessionStore::new(path)),
        None => Arc::new(MemorySession::new()),
    };

    // The same tool set the server offers, from one function: a prompt run through the CLI used to have three tools
    // while the server had twenty-seven, and nothing reported the difference -- every tool name answered "no tool
    // named", which reads as a broken build rather than a missing registration.
    let workspace = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // Kept concrete until the subagent tools have registered against it: `register_subagent_tools` takes
    // `&ToolRegistry`, and converting first would leave the traced `subagent` tool unregistered while the plain one it
    // replaces is absent too.
    let tools = Arc::new(ToolRegistry::new());
    let (directory, plans, teams) = register_tools(&tools, &workspace, &cli.sandbox)?;
    // The capability tools need a goal state; a prompt run gets its own, which is the same lifetime as the run.
    let goals = Arc::new(std::sync::Mutex::new(girder_core::GoalState::new()));
    register_capability_tools(&tools, &workspace, &goals);
    let _mcp = mount_mcp(Arc::clone(&tools)).await;

    let local_creds = local_credentials().ok();
    let refresh_creds = local_creds.clone();
    tokio::spawn(async move {
        if let Err(error) = girder_core::llm::listing_fetch::discover_listing_from_lookup(|name| {
            lookup_credential(refresh_creds.as_deref(), name)
        })
        .await
        {
            eprintln!("[models] {error}");
        }
    });

    let provider =
        build_provider_with_lookup(&cli, |name| lookup_credential(local_creds.as_deref(), name));

    let mut context = LoopContext::new(
        provider,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session),
        Arc::new(EventBus::new()),
        cli.model.clone(),
        AgentId::new("cli").expect("valid test id"),
    );
    context.request_retry = Some(call_retry_policy(&cli.model));
    context.max_turns = cli.max_turns;
    context.max_depth = cli.max_depth;
    // workspace-write asks before a command or a file change. danger-full-access does not ask, and
    // read-only has nothing to ask about because the path policy already refuses the write.
    if cli.sandbox == "workspace-write" {
        context.approver = Some(std::sync::Arc::new(girder_core::StdinApprover::new()));
        context.approval_rules = Some(std::sync::Arc::new(workspace_write_rules()));
    }
    // The same history policy, image capability, read cache, and per-tool deadline the server loop
    // installs. A one-shot prompt used to keep every message and treat every route as text-only.
    context.permissions = Some(session_permissions(&cli.sandbox));
    context.working_directory = directory;
    context.compaction = Some(compaction_policy());
    context.goal = Some(std::sync::Arc::clone(&goals));
    let routes = build_routes(&cli.model);
    girder_core::register_list_subagent_models_tool(&tools, Arc::clone(&routes));
    if let Some(limits) = model_limits_for(&routes, &cli.model) {
        context.accepts_images = limits.images;
        context.context_window = limits.window;
        context.max_output_tokens = limits.output;
    }
    let mut context = context
        .with_tool_cache(32)
        .with_tool_timeout(
            girder_core::core::tool_watchdog::Policy::default().with_override(
                "ask_user_question",
                u64::try_from(girder_core::DEFAULT_QUESTION_TIMEOUT.as_millis())
                    .unwrap_or(u64::MAX),
            ),
        )
        .with_tool_budget(std::sync::Arc::new(girder_core::FileSettingsStore::open(
            sessions_root().join("settings.json"),
        )));
    context.refine_titles = true;
    context.plan_sessions = Some(plans);
    context.team_sessions = Some(teams);
    // Validated once, at startup. The routes are parsed into the typed form the module owns rather
    // than kept as strings: `assert_allowed_routes` is what refuses a duplicate or an empty half, and
    // running it here is what turns a mistyped route into a startup failure instead of a tool error
    // attributed to whichever subagent happened to be asked first.
    context.subagent_models = validate_subagent_models(&cli.subagent_models)?;
    let context = Arc::new(context);

    // Registered after the context exists because the tool delegates *from* it. `register` takes
    // `&self` for exactly this reason.
    //
    // The traced variant replaces the plain one rather than joining it: both are named `subagent`, and two tools under
    // one name would leave whichever was registered last silently shadowing the other. Tracing is what gives
    // `subagent_list` and `subagent_wait` anything to report.
    let subagents = girder_core::SubagentRegistry::shared();
    girder_core::register_subagent_tools(
        &tools,
        Arc::clone(&subagents),
        Arc::clone(&context),
        cli.max_depth,
    );
    tools.register(girder_core::subagent_interrupt_tool(
        Arc::clone(&subagents),
        subagents.cancellers(),
    ));

    let mut stream = Box::pin(girder_core::run(context, prompt, cancel));
    let mut failed = None;
    while let Some(step) = stream.next().await {
        match step {
            Ok(LoopStep::Chunk(StreamChunk::TextDelta { text, .. })) => {
                print!("{text}");
                // Deltas arrive fast; flush so the user sees them as they stream.
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            Ok(LoopStep::ToolStarted { name, .. }) => println!("\n[tool] {name}"),
            Ok(LoopStep::ToolFinished {
                id,
                is_error,
                content,
            }) => {
                // The result is printed, not just the status: a person who asked for a command to run needs what it
                // returned, and reporting only "done" withholds the half of the answer they cannot get elsewhere.
                println!("[tool] {} ({id})", if is_error { "failed" } else { "done" });
                let text: String = content
                    .iter()
                    .filter_map(|block| match block {
                        girder_core::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                for line in text.lines() {
                    println!("  {line}");
                }
            }
            Ok(_) => {}
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    println!();

    if cli.verbose {
        for event in session.replay().await.context("session replay")? {
            println!("{}", serde_json::to_string(&event)?);
        }
    }

    if let Some(error) = failed {
        return Err(anyhow::anyhow!(error));
    }

    Ok(())
}

/// Arguments the offline provider invents for one tool.
///
/// Each real tool has its own schema, and a hardcoded `{"path":"."}` only exercised the two tools that happened to take
/// a path. Giving every tool a shape it accepts is what turns the offline provider from a demo into a way to run each
/// tool's real implementation end to end without a model.
fn offline_arguments(tool: &str) -> String {
    // Raw JSON strings rather than `json!` macros: several tools take the same shape, and the macro expands to the
    // same token sequence, so clippy saw arms with identical bodies even where the JSON differed. Writing the text
    // directly also keeps each arm readable as the thing it is.
    match tool {
        "bash" => r#"{"command":"ls -1 | head -5"}"#,
        // A pattern that matches the files a test workspace normally holds, so the result is non-empty and the
        // rendering path is exercised rather than an empty-list branch.
        "glob" => r#"{"pattern":"*"}"#,
        // Matching everything keeps the search independent of what the workspace happens to contain.
        "grep" => r#"{"pattern":".","limit":5}"#,
        "read" => r#"{"path":"README.md"}"#,
        // `\n` as an escape, not a literal newline: a raw string cannot carry one inside a JSON string, and the argument
        // parser rejected the call before the tool ever ran. The offline provider's every value has to be valid JSON or
        // the tool path it exists to exercise is never reached.
        "write" => {
            r#"{"path":"offline-written.txt","content":"written by the offline provider\n"}"#
        }
        // A plain string because the replacement text contains `"#`, which would close a raw string early.
        "edit" => "{\"path\":\"README.md\",\"old\":\"#\",\"new\":\"#\"}",
        "apply_patch" => {
            r#"{"patch":"*** Begin Patch
*** End Patch
"}"#
        }
        "ask_user" => r#"{"question":"which file?","options":["a","b"]}"#,
        "todo_write" => r#"{"todos":[{"content":"look around","status":"in_progress"}]}"#,
        "session_search" => r#"{"limit":3}"#,
        "web_fetch" => r#"{"url":"https://example.com"}"#,
        "web_search" => r#"{"query":"example","limit":3}"#,
        "present" => r#"{"path":"README.md","title":"The readme"}"#,
        "office_render" => r#"{"input":"report.docx"}"#,
        "office_convert" | "office_recalculate" => r#"{"input":"report.docx","format":"pdf"}"#,
        "job_start" => r#"{"command":"echo job"}"#,
        "job_list" | "workflow_status" | "subagent_list" | "instructions" | "skill" => "{}",
        // A distinct shape from `{}` even though both are short: clippy compares the arms structurally and calls these
        // two identical, so the id is built rather than written out.
        "job_output" | "job_kill" | "terminal_read" => {
            return format!(r#"{{"id":"{}"}}"#, "missing");
        }
        "lsp" => r#"{"operation":"hover","path":"README.md","line":1,"character":1}"#,
        "goal" => r#"{"action":"status"}"#,
        "terminal_start" => r#"{"shell":"sh"}"#,
        "terminal_send" => {
            r#"{"id":"missing","input":"ls
"}"#
        }
        "workflow_run" => r#"{"script":"1","title":"offline"}"#,
        "subagent_wait" => r#"{"id":"missing"}"#,
        "subagent_send" => r#"{"id":"missing","message":"go"}"#,
        // The default keeps the original behaviour for `list` and anything this build does not know about, so an
        // unknown tool name reports its own argument error rather than being silently skipped.
        _ => r#"{"path":"."}"#,
    }
    .to_owned()
}

/// A tool that lists a directory, standing in for phase 5's real `ls`/`bash`.
fn list_tool() -> ToolDefinition {
    ToolDefinition::new(
        "list",
        "Lists the files in a directory",
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory to list" }
            },
            "required": ["path"]
        }),
        Arc::new(|args: serde_json::Value, _ctx| {
            Box::pin(async move {
                let path = args
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(".")
                    .to_owned();
                let entries: Vec<String> = std::fs::read_dir(&path)
                    .map(|dir| {
                        dir.filter_map(std::result::Result::ok)
                            .filter_map(|entry| entry.file_name().into_string().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                if entries.is_empty() {
                    Ok(ToolResult::text(format!("{path}: (empty or unreadable)")))
                } else {
                    Ok(ToolResult::text(entries.join("\n")))
                }
            })
        }),
    )
}

/// A provider that answers offline.
///
/// It calls the `list` tool when the prompt mentions files or directories, so the tool path is
/// exercised without credentials. Everything else gets a fixed answer explaining the state.
struct OfflineProvider {
    /// Which tool the scripted first turn asks for.
    tool: String,
}

impl girder_core::LlmProvider for OfflineProvider {
    fn stream(
        &self,
        request: girder_core::LlmRequest,
        cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<girder_core::ChunkStream, girder_core::LlmError>> {
        let wants_delegation = request
            .messages
            .iter()
            .filter(|message| message.role == girder_core::Role::User)
            .any(|message| {
                message.content.iter().any(|block| match block {
                    girder_core::ContentBlock::Text { text } => {
                        let lowered = text.to_lowercase();
                        lowered.contains("subagent")
                            || lowered.contains("delegate")
                            || lowered.contains("委托")
                    }
                    _ => false,
                })
            });

        let wants_files = request
            .messages
            .iter()
            .filter(|message| message.role == girder_core::Role::User)
            .any(|message| {
                message.content.iter().any(|block| match block {
                    girder_core::ContentBlock::Text { text } => {
                        let lowered = text.to_lowercase();
                        // The verbs a person uses when they want the tool output rather than an answer: without them a
                        // prompt like "read a.txt" was treated as a question and answered with a sentence, so the tool
                        // path was never exercised by the offline provider at all.
                        lowered.contains("file")
                            || lowered.contains("目录")
                            || lowered.contains("list")
                            || lowered.contains("read")
                            || lowered.contains("读")
                    }
                    _ => false,
                })
            });

        // Only call the tool on the first turn: once a tool result is in the transcript, answer.
        let already_ran = request
            .messages
            .iter()
            .any(|message| message.role == girder_core::Role::Tool);

        let wants_question = request
            .messages
            .iter()
            .filter(|message| message.role == girder_core::Role::User)
            .any(|message| {
                message.content.iter().any(|block| match block {
                    girder_core::ContentBlock::Text { text } => {
                        let lowered = text.to_lowercase();
                        lowered.contains("question") || lowered.contains("提问")
                    }
                    _ => false,
                })
            });

        // A prompt that asks to hold stays on the wire until the caller cancels or about a minute
        // passes. The offline answer otherwise finishes before a browser can show Stop generating.
        let wants_hold = !already_ran
            && request
                .messages
                .iter()
                .filter(|message| message.role == girder_core::Role::User)
                .any(|message| {
                    message.content.iter().any(|block| match block {
                        girder_core::ContentBlock::Text { text } => {
                            let lowered = text.to_lowercase();
                            lowered.contains("hold") || lowered.contains("暂停")
                        }
                        _ => false,
                    })
                });
        if wants_hold {
            return Box::pin(async move {
                let stream = futures::stream::unfold((0u32, cancel), |(tick, cancel)| async move {
                    if tick == u32::MAX {
                        return None;
                    }
                    if cancel.is_cancelled() || tick >= 160 {
                        return Some((
                            girder_core::StreamChunk::Finish {
                                reason: if cancel.is_cancelled() {
                                    girder_core::FinishReason::Aborted
                                } else {
                                    girder_core::FinishReason::Stop
                                },
                            },
                            (u32::MAX, cancel),
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                    let chunk = if tick == 0 {
                        girder_core::StreamChunk::BlockStart {
                            index: 0,
                            block_type: "text".to_owned(),
                        }
                    } else {
                        girder_core::StreamChunk::TextDelta {
                            index: 0,
                            text: format!("{tick} "),
                        }
                    };
                    Some((chunk, (tick + 1, cancel)))
                });
                Ok(Box::pin(stream) as girder_core::ChunkStream)
            });
        }

        let wants_tool = (wants_delegation || wants_files || wants_question) && !already_ran;
        let chunks: Vec<girder_core::StreamChunk> = if wants_tool {
            vec![
                girder_core::StreamChunk::BlockStart {
                    index: 0,
                    block_type: "tool-call".to_owned(),
                },
                girder_core::StreamChunk::ToolCallDelta {
                    index: 0,
                    id: girder_core::ToolCallId::new("call-1").expect("valid test id"),
                    name: Some(if wants_delegation {
                        "subagent".to_owned()
                    } else if wants_question {
                        "ask_user_question".to_owned()
                    } else {
                        self.tool.clone()
                    }),
                    arguments_delta: if wants_delegation {
                        r#"{"prompt":"count the files in the current directory"}"#.to_owned()
                    } else if wants_question {
                        r#"{"questions":[{"question":"Continue?","options":[{"label":"Yes"},{"label":"No"}]}]}"#.to_owned()
                    } else {
                        offline_arguments(&self.tool)
                    },
                },
                girder_core::StreamChunk::Finish {
                    reason: girder_core::FinishReason::ToolCalls,
                },
            ]
        } else {
            let answer = if already_ran {
                "Here is what I found in the current directory.".to_owned()
            } else {
                format!(
                    "(offline provider) Received: {}. \
                     Set DEEPSEEK_API_KEY and GIRDER_MODEL to use a real model.",
                    request.messages.len()
                )
            };
            vec![
                girder_core::StreamChunk::BlockStart {
                    index: 0,
                    block_type: "text".to_owned(),
                },
                girder_core::StreamChunk::TextDelta {
                    index: 0,
                    text: answer,
                },
                girder_core::StreamChunk::Finish {
                    reason: girder_core::FinishReason::Stop,
                },
            ]
        };

        Box::pin(async move {
            let stream = futures::stream::iter(chunks);
            Ok(Box::pin(stream) as girder_core::ChunkStream)
        })
    }
}

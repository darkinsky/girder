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
    ToolRegistry, ToolRegistryView,
};
use tokio_util::sync::CancellationToken;

mod profile;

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

    /// Print the session events after the answer.
    #[arg(long)]
    verbose: bool,

    /// Tool the offline provider asks for when the prompt mentions files, for example `bash`, `read` or `write`.
    ///
    /// `list` was the default and the help text promised it, but `list` is only registered by `serve`: a prompt run named it
    /// and got "no tool named `list`". The default is now a tool both modes register.
    #[arg(long, default_value = "bash")]
    tool: String,

    /// Select the E2B remote execution world (`dsh-e2b` + fs + subprocess).
    ///
    /// Default remains local. A present `E2B_API_KEY` alone does **not** select E2B.
    /// Equivalent env: `GIRDER_E2B=1`. When selected, missing key / relative cwd / bad timeout
    /// fail startup before tools run.
    #[arg(long, global = true)]
    e2b: bool,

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

        /// Bind address host. Overrides the host in `--bind` when set.
        ///
        /// Wildcard addresses are rejected. Omitted keeps `--bind`.
        #[arg(long)]
        host: Option<String>,

        /// Listen port. Overrides the port in `--bind` when set.
        #[arg(long)]
        port: Option<String>,

        /// Advertised HTTP(S) root. Grants no trust by itself.
        #[arg(long)]
        public_url: Option<String>,

        /// Extra authority the browser-trust fence accepts. Repeatable.
        #[arg(long = "trusted-host")]
        trusted_host: Vec<String>,

        /// Do not open the Web UI in the default browser.
        #[arg(long)]
        no_open: bool,
    },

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

    /// Generate a Typert TypeScript artifact from the built-in Remote catalogue.
    Typert {
        #[command(subcommand)]
        command: TypertCommand,
    },
}

/// Typert generator subcommands.
#[derive(clap::Subcommand)]
enum TypertCommand {
    /// Emit Zod/TypeScript bindings for registered Remote signatures to stdout or a file.
    Generate {
        /// Write to this path instead of stdout.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

/// Web flags shared by `girder serve` and `girder --profile web`.
#[derive(Clone, Debug, Default)]
struct ServeWeb {
    /// `--host`, when named.
    host: Option<String>,
    /// `--port`, when named and numeric.
    port: Option<u16>,
    /// `--public-url`.
    public_url: Option<String>,
    /// `--trusted-host` values, plus the public URL host when one was named.
    trusted_hosts: Vec<String>,
    /// `--no-open`.
    no_open: bool,
    /// Profile web announces through the upstream handoff after the listener exists.
    profile_web: bool,
    /// Presets for `agentPresets.list`, including unresolved skill-directory status.
    presets: Option<std::sync::Arc<girder_core::preset::agent_presets::Registry>>,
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
        web: ServeWeb,
    },
    /// Explain one installation spec.
    Plugin(String),
    /// Generate Typert bindings.
    TypertGenerate {
        out: Option<std::path::PathBuf>,
    },
    /// ACP on stdio, before boot.
    Acp,
    /// SDK JSON-RPC on stdio, before boot.
    Sdk,
}

#[tokio::main]
async fn main() -> Result<()> {
    enter_landlock_launcher();
    let mut cli = match launcher_cli().await {
        Some(cli) => cli,
        None => Cli::parse(),
    };
    // **Validated here rather than where the routes are used.** `run_prompt` sets them on the loop
    // context, but `serve` never builds one -- so a bad route would start a server that silently
    // ignores the flag, and the operator would learn nothing. A flag that cannot take effect is still
    // a flag the caller gave, and a malformed one is worth refusing before any work begins.
    // The result is discarded here: this call exists so a malformed route fails *any* mode's
    // startup, including `serve`, which never builds a loop context to put routes on.
    validate_subagent_models(&cli.subagent_models)?;
    install_e2b_if_selected(cli.e2b).await?;

    let mode = match (cli.command.take(), cli.prompt.clone()) {
        (
            Some(Command::Serve {
                bind,
                watch,
                dist_index,
                gzip,
                tls_cert,
                tls_key,
                host,
                port,
                public_url,
                trusted_host,
                no_open,
            }),
            _,
        ) => {
            let port = match port.as_deref() {
                Some(text) => {
                    if !text.chars().all(|ch| ch.is_ascii_digit()) {
                        anyhow::bail!(
                            "error: --port must be a number, got {}",
                            serde_json::to_string(text).unwrap_or_else(|_| text.to_owned())
                        );
                    }
                    match text.parse::<u16>() {
                        Ok(value) => Some(value),
                        Err(_) => anyhow::bail!(
                            "error: --port must be a number, got {}",
                            serde_json::to_string(text).unwrap_or_else(|_| text.to_owned())
                        ),
                    }
                }
                None => None,
            };
            if let Some(host) = host.as_deref() {
                if girder_core::is_wildcard_host(host) {
                    anyhow::bail!(
                        "error: --host {host} is an unspecified (wildcard) address, which is not supported: binding every interface would expose remote code execution to the network; bind one concrete IPv4 or IPv6 address instead"
                    );
                }
            }
            if let Some(url) = public_url.as_deref() {
                girder_core::host::public_url::parse_public_url(url, "--public-url")
                    .map_err(|error| anyhow::anyhow!("error: {error}"))?;
            }
            Mode::Serve {
                bind,
                watch,
                dist_index,
                gzip,
                tls_cert,
                tls_key,
                web: ServeWeb {
                    host,
                    port,
                    public_url,
                    trusted_hosts: trusted_host,
                    no_open,
                    profile_web: false,
                    presets: None,
                },
            }
        }
        (Some(Command::Acp), _) => Mode::Acp,
        (Some(Command::Sdk), _) => Mode::Sdk,
        (Some(Command::Plugin { spec }), _) => Mode::Plugin(spec),
        (Some(Command::Typert { command }), _) => match command {
            TypertCommand::Generate { out } => Mode::TypertGenerate { out },
        },
        (None, Some(prompt)) => Mode::Prompt(prompt),
        (None, None) => {
            use clap::CommandFactory as _;
            Cli::command().print_help()?;
            girder_core::e2b_dispose_installed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            return Ok(());
        }
    };

    // ACP and SDK own stdout. Boot logs would corrupt the protocol stream, so they run first.
    match &mode {
        Mode::Acp => {
            // A missing key stays closed. The offline script answers a prompt by itself, and this
            // protocol must not report that invented turn as a model stop.
            let creds = match local_credentials() {
                Ok(creds) => {
                    girder_core::credentials::lookup::install(
                        Arc::clone(&creds) as Arc<dyn girder_core::CredentialSource>
                    );
                    Some(creds)
                }
                Err(error) => {
                    eprintln!("[credentials] {error}");
                    None
                }
            };
            if let Some(creds) = creds.clone() {
                let (origin, transport) =
                    girder_core::credentials::account_rpc::account_config_from_env();
                girder_core::credentials::account_rpc::bind_inference_auth(
                    creds, origin, transport,
                );
            }
            let sessions = sessions_root().join("acp");
            let catalog_bus = std::sync::Arc::new(girder_core::EventBus::new());
            girder_core::session::bind_event_bus(std::sync::Arc::clone(&catalog_bus));
            match girder_core::provider_from_environment_lookup(|name| {
                lookup_credential(creds.as_deref(), name)
            }) {
                Ok(provider) => {
                    let routes = build_routes(&cli.model);
                    let model = cli.model.clone();
                    let listing: std::sync::Arc<
                        std::sync::Mutex<Option<girder_core::llm::deepseek_files::ModelListing>>,
                    > = std::sync::Arc::new(std::sync::Mutex::new(None));
                    let listing_generation =
                        std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                    let discovered = std::sync::Arc::clone(&listing);
                    let discovered_generation = std::sync::Arc::clone(&listing_generation);
                    std::thread::spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build();
                        let Ok(runtime) = runtime else {
                            return;
                        };
                        if let Ok(Some(found)) = runtime
                            .block_on(girder_core::llm::listing_fetch::discover_listing_from_env())
                        {
                            *discovered
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(found);
                            discovered_generation
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    });
                    let seen =
                        std::sync::Arc::new(std::sync::Mutex::new((settings_mtime(), 0_u64)));
                    girder_core::bridge::serve_acp_stdio_with_provider_persistent_routes(
                        provider,
                        cli.model.clone(),
                        sessions,
                        routes,
                        cli.max_depth,
                        move |force| {
                            let mtime = settings_mtime();
                            let generation =
                                listing_generation.load(std::sync::atomic::Ordering::Relaxed);
                            let mut seen = seen
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if !force && seen.0 == mtime && seen.1 == generation {
                                return None;
                            }
                            *seen = (mtime, generation);
                            drop(seen);
                            let listing = listing
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .clone();
                            Some(build_routes_with_listing(&model, listing.as_ref()))
                        },
                    )
                    .context("acp")?;
                }
                Err(_) => {
                    girder_core::bridge::serve_acp_stdio_persistent(sessions).context("acp")?;
                }
            }
            girder_core::e2b_dispose_installed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            return Ok(());
        }
        Mode::Sdk => {
            let creds = match local_credentials() {
                Ok(creds) => {
                    girder_core::credentials::lookup::install(
                        Arc::clone(&creds) as Arc<dyn girder_core::CredentialSource>
                    );
                    Some(creds)
                }
                Err(error) => {
                    eprintln!("[credentials] {error}");
                    None
                }
            };
            if let Some(creds) = creds.clone() {
                let (origin, transport) =
                    girder_core::credentials::account_rpc::account_config_from_env();
                girder_core::credentials::account_rpc::bind_inference_auth(
                    creds, origin, transport,
                );
            }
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
            girder_core::e2b_dispose_installed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            return Ok(());
        }
        Mode::Prompt(_) | Mode::Serve { .. } | Mode::Plugin(_) | Mode::TypertGenerate { .. } => {}
    }

    // Every mode starts from the same assembled system, so a component that failed is reported once
    // rather than differently per command.
    let _booted = girder_core::boot(&girder_core::BootConfig::from_env())?;

    match mode {
        Mode::Plugin(spec) => {
            explain_spec(&spec)?;
            girder_core::e2b_dispose_installed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            return Ok(());
        }
        Mode::TypertGenerate { out } => {
            generate_typert(out.as_deref())?;
            girder_core::e2b_dispose_installed()
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            return Ok(());
        }
        Mode::Serve {
            bind,
            watch,
            dist_index,
            gzip,
            tls_cert,
            tls_key,
            web,
        } => {
            serve(cli, bind, watch, dist_index, gzip, tls_cert, tls_key, web).await?;
            return Ok(());
        }
        // Handled above, before boot, so this arm is only reached if that return is removed.
        Mode::Acp | Mode::Sdk => Ok(()),
        Mode::Prompt(prompt) => run_prompt(cli, prompt).await,
    }
}

/// `--profile`, `plugin --profile`, and the dump flags follow the `dsh` launcher split.
/// `girder serve` and a positional prompt stay on clap.
async fn launcher_cli() -> Option<Cli> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match girder_core::boot::cmdline::girder_handoff(&argv, env!("CARGO_PKG_VERSION")) {
        girder_core::boot::cmdline::Handoff::Passthrough => None,
        girder_core::boot::cmdline::Handoff::Exit(report) => {
            if !report.stdout.is_empty() {
                print!("{}", report.stdout);
            }
            if !report.stderr.is_empty() {
                eprint!("{}", report.stderr);
            }
            std::process::exit(report.code);
        }
        girder_core::boot::cmdline::Handoff::Run(
            girder_core::boot::cmdline::Invocation::Profile {
                profile,
                from_default,
                patches,
                args,
            },
        ) => {
            girder_core::boot::cmdline::record_launcher(
                &profile,
                &patches,
                from_default.as_deref(),
            );
            if profile::is_bundle_profile(&profile) {
                let code = profile::run(&profile, &args).await;
                std::process::exit(code);
            }
            let mut full = vec!["girder".to_owned()];
            full.extend(args);
            Some(Cli::parse_from(full))
        }
        girder_core::boot::cmdline::Handoff::Run(
            girder_core::boot::cmdline::Invocation::DumpConfig {
                profile,
                from_default,
                default_only,
                patches,
            },
        ) => {
            println!(
                "{}",
                girder_core::boot::cmdline::render_dump_config(
                    &profile,
                    from_default.as_deref(),
                    default_only,
                    &patches,
                )
            );
            std::process::exit(0);
        }
        girder_core::boot::cmdline::Handoff::Run(
            girder_core::boot::cmdline::Invocation::DumpSchema { .. },
        ) => {
            println!(
                "{}",
                girder_core::boot::json_schema::host_boot_schema_pretty()
            );
            std::process::exit(0);
        }
        girder_core::boot::cmdline::Handoff::Run(
            girder_core::boot::cmdline::Invocation::Plugin { profile, args },
        ) => {
            let dir = girder_core::boot::cmdline::profile_directory(&profile);
            let command = girder_core::boot::pnpm_host::configured_command();
            let run = girder_core::boot::pnpm_host::forward_plugin(&dir, &command, &args);
            if run.cause_code.as_deref() == Some("ENOENT") {
                eprintln!("code=pnpm-missing; pnpm is not installed");
                std::process::exit(1);
            }
            print!("{}", run.stdout);
            eprint!("{}", run.stderr);
            std::process::exit(run.status.unwrap_or(1));
        }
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
fn generate_typert(out: Option<&std::path::Path>) -> Result<()> {
    // Built-in Remote surface catalogue: enough for clients to generate Zod bindings without the
    // upstream Cordis typert generator. Expand as methods are registered in method_surface.
    let mut catalogue = girder_core::Catalogue::new(1);
    catalogue.add(
        girder_core::Method::new("session", "list")
            .with_docs("List sessions")
            .returning(girder_core::Schema::Any),
    );
    catalogue.add(
        girder_core::Method::new("session", "search")
            .with_docs("Search session history")
            .returning(girder_core::Schema::Any),
    );
    let typescript = girder_core::to_typescript(&catalogue);
    match out {
        Some(path) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, typescript.as_bytes())?;
            eprintln!("wrote {}", path.display());
        }
        None => print!("{typescript}"),
    }
    Ok(())
}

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
fn compose_bind(bind: &str, host: Option<&str>, port: Option<u16>) -> String {
    if host.is_none() && port.is_none() {
        return bind.to_owned();
    }
    let (bind_host, bind_port) = split_bind(bind);
    let host = host.unwrap_or(bind_host);
    let port = port.unwrap_or(bind_port);
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn split_bind(bind: &str) -> (&str, u16) {
    if let Some(rest) = bind.strip_prefix('[') {
        if let Some((host, port)) = rest.split_once("]:") {
            return (host, port.parse().unwrap_or(8787));
        }
    }
    if let Some((host, port)) = bind.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            return (host, port.parse().unwrap_or(8787));
        }
    }
    (bind, 8787)
}

fn ssh_launch_env() -> std::collections::BTreeMap<String, String> {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
        .collect()
}

fn try_open_browser(url: &str) -> Result<(), String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    match std::process::Command::new(program).arg(url).status() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!(
            "browser launcher exited with code {}",
            status.code().unwrap_or(1)
        )),
        Err(error) => Err(error.to_string()),
    }
}

fn path_policy_with_roots(
    mode: &str,
    workspace: &std::path::Path,
    extra_writable: &[std::path::PathBuf],
) -> Result<girder_core::PathPolicy> {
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
    if parsed != girder_core::SandboxMode::ReadOnly {
        for root in extra_writable {
            policy.readable.insert(root.clone());
            policy.writable.insert(root.clone());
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
        girder_core::e2b::host::current_world_blocking()
            .map(|world| world.terminal_launcher())
            .unwrap_or_else(|| Arc::new(girder_core::LocalLauncher::new()));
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
    // `terminal.retain`: holds a retention lease stream while a client keeps the terminal alive.
    girder_core::register_terminal_retain_method(remote, &terminals);
}

/// The route table: the built-in provider, plus whatever the settings file declares.
///
/// `providers` blocks are validated by `pi_ai_apply_gap` before any route registers, so a deployment
/// whose provider block cannot be honoured learns that at start rather than when a model is first
/// named. A refused block registers nothing -- half of a provider list is a list nobody wrote.
pub(crate) fn build_routes_with_listing(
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
                    info = apply_conversation_modes(
                        info,
                        facts.tool_update,
                        facts.system_prompt_update,
                    );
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
        if let Some(built) = girder_core::llm::deepseek_options::built_in_models()
            .into_iter()
            .find(|entry| entry.id == model)
        {
            if built.input_modalities.iter().any(|modality| {
                matches!(modality, girder_core::llm::deepseek_files::Modality::Image)
            }) {
                info = info.with_images();
            }
            info = apply_conversation_modes(info, built.tool_update, built.system_prompt_update);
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

fn apply_conversation_modes(
    mut info: girder_core::ModelInfo,
    tool_update: Option<girder_core::llm::deepseek_files::ToolUpdateMode>,
    system_prompt_update: Option<girder_core::llm::deepseek_files::SystemPromptMode>,
) -> girder_core::ModelInfo {
    if matches!(
        system_prompt_update,
        Some(girder_core::llm::deepseek_files::SystemPromptMode::InHistory)
    ) {
        info = info.with_system_prompt_update("in-history");
    }
    match tool_update {
        Some(girder_core::llm::deepseek_files::ToolUpdateMode::InHistory) => {
            info.with_tool_update(girder_core::ToolUpdate::InHistory)
        }
        Some(girder_core::llm::deepseek_files::ToolUpdateMode::AdditionOnly) => {
            info.with_tool_update(girder_core::ToolUpdate::AdditionOnly)
        }
        Some(girder_core::llm::deepseek_files::ToolUpdateMode::LeadingOnly) | None => info,
    }
}

pub(crate) fn build_routes(model: &str) -> Arc<girder_core::RouteRegistry> {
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
    web: ServeWeb,
) -> Result<()> {
    // Checked before binding: a deployment that cannot work should say so once instead of serving one error per
    // client. Only a fatal finding refuses to start, because a missing provider is the offline path and a missing
    // desktop is normal on a server.
    //
    // The `.env` section goes to stderr rather than into the banner stream: stdout carries the one line a client
    // parses to learn the endpoint, and a multi-line prefix in front of it would break that parse. Nothing is
    // dropped — a server that started from a `.env` layer and never said so leaves an operator reading the exported
    // environment and finding none of the values actually in force.
    if let Some(env) = boot_env_layers()
        .map_err(|msg| anyhow::anyhow!("{msg}"))
        .map(|layers| boot_env_report(&layers))?
    {
        eprint!("{env}");
    }
    let cordis = girder_core::CordisHost::new();
    let bus = cordis.bus();
    girder_core::session::bind_event_bus(Arc::clone(&bus));
    let bind = compose_bind(&bind, web.host.as_deref(), web.port);
    if let Some(host) = web.host.as_deref() {
        girder_core::host::web_glue::require_public_url_for_zone(host, web.public_url.as_deref())
            .map_err(|error| anyhow::anyhow!(error))?;
    }
    let endpoint = resolve_bind(&bind)?;
    let tls = load_tls(&tls_cert, &tls_key)?;
    let bind_host = endpoint
        .parse::<std::net::SocketAddr>()
        .ok()
        .map(|address| address.ip().to_string());
    let browser_trust = girder_core::host::request_trust::compile_browser_trust(
        &web.trusted_hosts,
        web.public_url.as_deref(),
        bind_host,
        tls.is_some(),
    )
    .map_err(|error| anyhow::anyhow!("error: {error}"))?;
    let listener = tokio::net::TcpListener::bind(&endpoint).await?;
    let address = listener.local_addr()?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    girder_core::mcp::oauth::publish_origin(format!("{scheme}://{address}"));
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
        girder_core::forwarded_event_names().to_vec()
    } else {
        resolve_watched(&watch)
    };

    eprintln!("{}", girder_core::sandbox_host_line());
    print_banner(address, &selected, tls.is_some());
    let scheme = if tls.is_some() { "https" } else { "http" };
    let base_url = format!("{scheme}://{address}/");
    let bound_host = web.host.clone().unwrap_or_else(|| address.ip().to_string());
    if let Some(warning) = girder_core::host::web_glue::plain_http_warning(
        if tls.is_some() { "https:" } else { "http:" },
        &bound_host,
    ) {
        eprintln!("{warning}");
    }
    let advertised =
        girder_core::host::web_glue::advertised_url(web.public_url.as_deref(), &base_url)
            .map_err(|error| anyhow::anyhow!(error))?;
    if web.public_url.is_some() || web.profile_web {
        girder_core::register_shell_bindings(
            girder_core::host::web_glue::web_shell_env(true, &advertised)
                .into_iter()
                .map(|binding| (binding.variable, binding.value)),
        );
    }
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
    let collected = girder_core::host::authorize::collect_entry_urls(
        &bus,
        if web.public_url.is_some() {
            advertised.clone()
        } else {
            base_url.clone()
        },
    )
    .await;
    if web.profile_web {
        // The listener is up and the startup checks above have passed, which is this process's
        // audit. Printing earlier would advertise a URL the server is not yet bound to.
        let mut entries: Vec<girder_core::host::web_glue::WebEntry> = collected
            .into_iter()
            .map(|entry| girder_core::host::web_glue::WebEntry {
                label: if entry.label == "girder web url" {
                    "dsh web".to_owned()
                } else {
                    entry.label
                },
                url: entry.url,
                open: entry.open,
            })
            .collect();
        if entries.is_empty() {
            entries.push(girder_core::host::web_glue::WebEntry {
                label: "dsh web".to_owned(),
                url: advertised.clone(),
                open: true,
            });
        }
        let effect =
            girder_core::host::web_glue::handoff(&girder_core::host::web_glue::HandoffPlan {
                print_url: true,
                open_browser: !web.no_open,
                ssh: girder_core::host::web_glue::launched_through_ssh(&ssh_launch_env()),
                loader_failed: false,
                disposed_before_ready: false,
                server_gone: false,
                audit_failed: false,
                already_announced: false,
                entries,
                open_error: None,
                open_cancelled: false,
            });
        for line in &effect.logs {
            println!("{line}");
        }
        if let Some(url) = effect.opened.clone() {
            if let Err(error) = try_open_browser(&url) {
                eprintln!(
                    "{}",
                    girder_core::host::web_glue::scrub_open_failure(&error, &url)
                );
            }
        }
    } else {
        for entry in collected {
            println!("{}: {}", entry.label, entry.url);
        }
    }
    let local_credentials = match local_credentials() {
        Ok(creds) => Some(creds),
        Err(error) => {
            eprintln!("[credentials] {error}");
            None
        }
    };
    if let Some(creds) = local_credentials.clone() {
        girder_core::credentials::lookup::install(
            Arc::clone(&creds) as Arc<dyn girder_core::CredentialSource>
        );
    }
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
    let workspace = girder_core::e2b_execution_cwd(
        &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
    );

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
    girder_core::register_list_session_tool(&tools, Arc::clone(&catalog));
    // Background jobs, with the registry the server keeps for this process. Created before tool
    // registration so `bash` shares one JobRegistry and one PersistentShell with later RPC mounts.
    let jobs = Arc::new(girder_core::JobRegistry::new(256 * 1024));
    // The same file, search, todo, and web tools a one-shot prompt registers. The server used to
    // stop at `list` and `bash`, so a client turn could not read or edit a file.
    let (directory, plans, teams) = register_tools_with_bus(
        &tools,
        &workspace,
        &cli.sandbox,
        &[],
        Some(Arc::clone(&bus)),
        Arc::clone(&schedules),
        Some(Arc::clone(&jobs)),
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
        },
        Some(Arc::clone(&goals)),
        Some(compaction_policy()),
    );

    girder_core::AgentRuntime::set_routes(&mut runtime, Arc::clone(&routes));
    let default_model_path = sessions_root().join("agent-default-model.json");
    let default_model = std::sync::Arc::new(
        girder_core::AgentDefaultModel::new(girder_core::ModelSelection::new(
            "deepseek",
            cli.model.clone(),
        ))
        .with_path(default_model_path),
    );
    girder_core::AgentRuntime::set_default_model(&mut runtime, default_model);
    girder_core::AgentRuntime::register_provider(&mut runtime, "deepseek", provider);
    register_settings_adapters(&mut runtime);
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
    girder_core::AgentRuntime::set_session_catalog(&mut runtime, Arc::clone(&catalog));
    if let Some(directory) = directory {
        girder_core::AgentRuntime::set_working_directory(&mut runtime, directory);
    }
    let settings_file = Arc::new(girder_core::FileSettingsStore::open(
        sessions_root().join("settings.json"),
    ));
    settings_file.spawn_hot_reload(std::time::Duration::from_secs(2), cordis.cancellation());
    let settings_store: Arc<dyn girder_core::SettingsStore> = Arc::clone(&settings_file) as _;
    let _ =
        cordis.provide::<girder_core::SessionCatalogKey>("session-catalog", Arc::clone(&catalog));
    let _ = cordis.provide::<girder_core::ToolsKey>(
        "core-tools",
        Arc::clone(&tools) as Arc<dyn girder_core::ToolRegistryView>,
    );
    let _ = cordis
        .provide::<girder_core::SettingsStoreKey>("settings-file", Arc::clone(&settings_store));
    let _ = cordis.provide::<girder_core::SettingsSchemasKey>(
        "settings-schemas",
        Arc::new(std::sync::Mutex::new(
            girder_core::SettingsSchemaRegistry::new(),
        )),
    );
    let prompt_scope = Arc::new(std::sync::Mutex::new(
        girder_core::ScopedPromptRegistry::default(),
    ));
    let _ =
        cordis.provide::<girder_core::SystemPromptKey>("system-prompt", Arc::clone(&prompt_scope));
    girder_core::AgentRuntime::set_prompt_scope(&mut runtime, prompt_scope);
    girder_core::AgentRuntime::set_request_retry(&mut runtime, call_retry_policy(&cli.model));
    girder_core::AgentRuntime::set_refine_titles(&mut runtime, true);
    girder_core::AgentRuntime::set_plan_sessions(&mut runtime, Arc::clone(&plans));
    girder_core::AgentRuntime::set_team_sessions(&mut runtime, teams);
    girder_core::AgentRuntime::set_live_parents(&mut runtime, parents);
    girder_core::AgentRuntime::set_max_depth(&mut runtime, cli.max_depth);
    girder_core::AgentRuntime::set_subagent_models(
        &mut runtime,
        validate_subagent_models(&cli.subagent_models)?,
    );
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

    register_runtime_surfaces(&mut remote, &projections, &jobs);

    // Terminals are listed and driven over RPC. The launcher is the same one the tools get, so a terminal a client
    // opens is one a model can see: two launchers would produce two sets of terminals.
    // Local process launcher: Unix PTY, non-Unix pipes (ConPTY intentionally out of tree; see
    // `terminal/local.rs` and docs/PROJECT_STATUS.md). Scripts and non-interactive
    // commands work on every host; interactive TTY programs need Unix.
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
    let (mcp_servers, mcp_live) = mount_mcp(
        Arc::clone(&tools),
        settings_store.as_ref(),
        local_credentials
            .clone()
            .map(|creds| creds as Arc<dyn girder_core::CredentialSource>),
    )
    .await;
    if let Err(error) = select_tool_executor(&tools) {
        anyhow::bail!("{error}");
    }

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
    let fs: Arc<dyn girder_core::FileSystem> = girder_core::e2b_current_world()
        .await
        .map(|world| world.filesystem())
        .unwrap_or_else(|| Arc::new(girder_core::LocalFileSystem));
    let presets = web
        .presets
        .clone()
        .unwrap_or_else(girder_core::preset::agent_presets::default_registry);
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
        &tools,
        &settings_store,
        &goals,
        &presets,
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
        remote.set_enforce_resolved_resources(true);
        let peer_feed = Arc::new(girder_core::WorkspaceFeed::new(
            workspaces.as_ref(),
            preferences.as_ref(),
        ));
        girder_core::register_workspace_follow_with_peers(
            &mut remote,
            &workspaces,
            &preferences,
            &peer_feed,
            Arc::clone(directory),
        );
    }

    let remote_connection = Arc::new(girder_core::RemoteConnectionService::default());
    girder_core::register_remote_connection_methods(&mut remote, &remote_connection);
    let _ = cordis.provide::<girder_core::AgentRuntimeKey>("agent-runtime", Arc::clone(&runtime));
    let _ = cordis.provide::<girder_core::RemoteConnectionKey>(
        "remote-connection",
        Arc::clone(&remote_connection),
    );

    let remote = Arc::new(remote);
    let _ = cordis.provide::<girder_core::RemoteKey>("remote-gateway", Arc::clone(&remote));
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

    let cancel = cordis.cancellation();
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
    let workspace_changes = Arc::new(girder_rpc::routes::WorkspaceChangesStore::default());
    let plugin_detail_files = Arc::new(girder_rpc::routes::PluginDetailFilesStore::default());
    let mcp_oauth_callbacks = Arc::new(girder_rpc::routes::McpOAuthCallbacks::default());
    let mut rpc_server = girder_rpc::RpcServer::new(Arc::clone(&bus))
        .watching(selected)
        .with_remote(Arc::clone(&remote))
        .with_session_catalog(session_catalog())
        .with_workspace_root(workspace.clone())
        .with_file_uploads(
            session_catalog(),
            Arc::clone(&attachments),
            Arc::clone(&staged_uploads),
        )
        .with_workspace_changes(workspace_changes)
        .with_plugin_detail_files(plugin_detail_files)
        .with_mcp_oauth_callbacks(mcp_oauth_callbacks)
        .with_remote_connection(Arc::clone(&remote_connection))
        .with_shutdown(cancel.clone());
    if let Some(directory) = directory {
        rpc_server = rpc_server.with_peer_directory(directory);
    }
    if let Some(static_frontend) = static_frontend {
        if let Some(boot) = girder_rpc::discover_from_dist(&static_frontend.dist_index) {
            rpc_server = rpc_server.with_client_boot(Arc::new(boot));
        }
        rpc_server = rpc_server.with_static_frontend(static_frontend);
    }
    if let Some(browser_auth) = browser_auth {
        rpc_server = rpc_server.with_browser_auth(browser_auth);
    }
    if let Some((level, threshold)) = gzip {
        rpc_server = rpc_server.with_gzip(level, threshold);
    }
    if let Some((cert, key)) = tls {
        rpc_server = rpc_server.with_tls(cert, key);
    }
    rpc_server = rpc_server.with_browser_trust(browser_trust);
    girder_core::deliverables::ensure_host(bus.as_ref()).await;
    let serve_result = girder_rpc::serve_server(listener, rpc_server, cancel).await;
    cordis.dispose().await;
    let dispose_result = girder_core::e2b_dispose_installed().await;
    serve_result?;
    dispose_result.map_err(|error| anyhow::anyhow!(error))?;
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
    if let Ok(path) = std::env::var("GIRDER_SESSION_SQLITE") {
        let catalog = girder_core::SqliteSessionCatalog::open(&path).unwrap_or_else(|error| {
            panic!("[session] sqlite backend unavailable at `{path}`: {error}");
        });
        return std::sync::Arc::new(catalog);
    }
    std::sync::Arc::new(girder_core::DirectoryCatalog::new(sessions_root()))
}

pub(crate) async fn install_e2b_if_selected(flag: bool) -> Result<()> {
    match girder_core::e2b_install_from_cli(flag).await {
        Ok(_) => Ok(()),
        Err(error) => anyhow::bail!("{error}"),
    }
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

fn settings_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(sessions_root().join("settings.json"))
        .and_then(|meta| meta.modified())
        .ok()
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
    let registry = girder_core::load_skill_registry(&girder_core::skill_roots(workspace, &homes));
    girder_core::connector::register_skills(
        &registry,
        &girder_core::connector::ConnectorConfig::from_env(),
    );
    girder_core::document::skill::register_bundled(&registry);
    registry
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
    register_tools_with_roots(tools, workspace, sandbox, &[])
}

fn register_tools_with_roots(
    tools: &girder_core::ToolRegistry,
    workspace: &std::path::Path,
    sandbox: &str,
    extra_writable: &[std::path::PathBuf],
) -> Result<(
    Option<Arc<tokio::sync::Mutex<girder_core::shell::working_dir::WorkingDirectory>>>,
    Arc<girder_core::core::plan_mode::PlanSessions>,
    Arc<girder_core::team::tools::TeamSessions>,
)> {
    register_tools_with_bus(
        tools,
        workspace,
        sandbox,
        extra_writable,
        None,
        Arc::new(girder_core::MemoryScheduleStore::new()),
        None,
    )
}

fn register_tools_with_bus(
    tools: &girder_core::ToolRegistry,
    workspace: &std::path::Path,
    sandbox: &str,
    extra_writable: &[std::path::PathBuf],
    bus: Option<Arc<girder_core::EventBus>>,
    schedules: Arc<dyn girder_core::schedule::rpc::ScheduleStore>,
    jobs: Option<Arc<girder_core::JobRegistry>>,
) -> Result<(
    Option<Arc<tokio::sync::Mutex<girder_core::shell::working_dir::WorkingDirectory>>>,
    Arc<girder_core::core::plan_mode::PlanSessions>,
    Arc<girder_core::team::tools::TeamSessions>,
)> {
    // Persistent bash carries cwd/env across foreground, unconfined calls — matching DSH
    // `tool-bash-persistent`. Start failure falls back to one-shot bash rather than refusing boot.
    // E2B owns the execution world, so a local persistent shell must not start.
    let persistent_bash = if girder_core::e2b::host::current_world_blocking().is_some() {
        None
    } else {
        match girder_core::PersistentShell::start(girder_core::PersistentShellConfig::new(
            workspace,
        )) {
            Ok(shell) => Some(Arc::new(tokio::sync::Mutex::new(shell))),
            Err(error) => {
                eprintln!("warning: persistent bash unavailable ({error}); using one-shot bash");
                None
            }
        }
    };
    tools.register(girder_core::bash_tool_with_persistent_shell(
        path_policy_with_roots(sandbox, workspace, extra_writable)?,
        jobs,
        persistent_bash,
    ));
    // Fail-closed Cordis probe on every tool table (serve also mounts the full plugin surface).
    girder_core::boot::stable_tools::register_cordis_inspect_tool(tools);
    girder_core::boot::extra_tools::register_extra_tools(tools);
    tools.register(girder_core::read_tool(workspace.to_path_buf()));
    tools.register(girder_core::write_tool(workspace.to_path_buf()));
    tools.register(girder_core::edit_tool(workspace.to_path_buf()));
    tools.register(girder_core::patch_tool(workspace.to_path_buf()));
    tools.register(girder_core::glob_tool(workspace.to_path_buf()));
    tools.register(girder_core::grep_tool(workspace.to_path_buf()));
    girder_core::e2b_overlay_tools(tools, workspace.to_path_buf());
    let image_store = Arc::new(girder_core::AttachmentFileStore::open(
        girder_core::attachment::file::environment_root(),
    )?);
    girder_core::document::tools::register_office_tools_with_images(
        tools,
        Some(Arc::clone(&image_store) as Arc<girder_core::attachment::FileStore>),
    );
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
    girder_core::e2b_overlay_tools(tools, workspace.to_path_buf());
    Ok((directory, plans, teams))
}

/// The directory a session starts in, shared by the tool and the loop.
///
/// Absolute, because a relative fallback would resolve against whatever directory the process
/// happened to have. Local sessions canonicalize when the path exists. E2B keeps the remote spelling.
fn session_directory(
    workspace: &std::path::Path,
) -> Option<Arc<tokio::sync::Mutex<girder_core::shell::working_dir::WorkingDirectory>>> {
    let absolute = if girder_core::e2b::host::e2b_active() {
        let spelled = girder_core::e2b::tool_io::session_cwd_spelling(workspace);
        if spelled.is_absolute() {
            spelled
        } else {
            return None;
        }
    } else {
        match workspace.canonicalize() {
            Ok(path) => path,
            Err(_) if workspace.is_absolute() => workspace.to_path_buf(),
            Err(_) => return None,
        }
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
    let _ = (bus, archive);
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
    tools: &Arc<girder_core::ToolRegistry>,
    settings: &Arc<dyn girder_core::SettingsStore>,
    live_goals: &Arc<std::sync::Mutex<girder_core::GoalState>>,
    presets: &Arc<girder_core::preset::agent_presets::Registry>,
) -> Arc<girder_core::QuestionQueue> {
    // Settings share this function rather than `serve` because they are the other half of what a client configures --
    // and because `serve` has been at the length limit three times now, which is the lint saying the same thing.
    register_settings_surface(remote, settings, bus);
    register_goal_surface(remote, bus, live_goals);
    let questions = register_question_surface(remote);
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
        bundled: skill_homes
            .bundled
            .or_else(|| Some(girder_core::document::skill::bundled_root())),
    };
    girder_core::skill::skill_final::register_skill_methods(
        remote,
        Arc::new(
            girder_core::skill::skill_final::FilesystemHost::new(
                Arc::new(CatalogSkillSessions(skill_catalog)),
                girder_core::e2b_execution_cwd(
                    &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
                )
                .to_string_lossy()
                .into_owned(),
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
            .filter(|cwd| !cwd.is_empty())
            .map(std::path::PathBuf::from)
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
        entries.mount_builtin_document();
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
    let plugin_events = Arc::new(girder_core::PluginEventsHub::default());
    girder_core::register_plugin_events_methods(remote, &plugin_events);
    let registry_probe = Arc::new(girder_core::PluginRegistryProbe::default());
    girder_core::register_plugin_registry_probe_methods(remote, &registry_probe);
    let tool_results = Arc::new(girder_core::ToolResultsStore::default());
    tool_results.bind_bus(&bus);
    girder_core::register_tool_results_methods(remote, &tool_results);
    let product_analytics = Arc::new(girder_core::ProductAnalyticsService::default());
    girder_core::register_product_analytics_methods(remote, &product_analytics);
    girder_core::boot::stable_tools::register_plugin_manager_tool(
        &tools,
        Arc::clone(&plugin_entries),
    );
    girder_core::boot::plugin_manager_rpc::register_plugin_inventory_methods(
        remote,
        &plugin_entries,
    );
    // `officeKit.*`: generation is a provider-lifetime string; render authorizes through the same
    // Session/workspaceFiles scope as file preview and returns PDF bytes.
    girder_core::document::office_kit::register_office_kit_methods_with_sessions(
        remote,
        Some(Arc::clone(workspaces)),
        Some(session_catalog()),
        std::env::current_dir().ok(),
    );
    girder_core::document::office_kit::bind_output_lifetime(&bus);
    // `account.*`: `getState` comes from the credential store. `GIRDER_PLATFORM_ORIGIN` is the
    // Platform site `startSignIn` posts PKCE to. The browser returns to `/oauth/callback`, which
    // exchanges the code and stores the grant. Without an origin, `startSignIn` rejects so the
    // dialog shows a failure instead of treating a resolved body as an attempt.
    let (platform_origin, platform_transport) =
        girder_core::credentials::account_rpc::account_config_from_env();
    let credentials: Arc<dyn girder_core::CredentialSource> = match local_credentials {
        Some(creds) => creds,
        None => Arc::new(
            girder_core::credentials::account::UnavailableCredentialSource::new(
                "credentials file could not be opened; writes are refused",
            ),
        ),
    };
    girder_core::register_credential_methods(remote, &credentials);
    install_authorization(Arc::clone(&credentials));
    girder_core::credentials::account_rpc::register_account_methods_with(
        remote,
        &credentials,
        platform_origin,
        platform_transport,
    );
    // `connectorAccounts.*`: the Plugins page lists Feishu, DingTalk, WeCom, Tencent Meeting,
    // Linear, Notion, and Tencent Docs. Unconfigured accounts answer `connector/not-configured`.
    // A configured CLI runs the upstream argv and returns an operation id. An MCP connect without
    // an OAuth client answers `connector/not-authorized` and does not probe the URL.
    let connector_oauth = girder_core::connector_oauth::global();
    let connector_config = girder_core::connector::ConnectorConfig::from_env()
        .with_credentials(Arc::clone(&credentials))
        .with_oauth(Arc::clone(connector_oauth))
        .with_mcp(Arc::clone(mcp_live), Some(Arc::clone(tools)));
    connector_oauth.load_from_env(connector_config.credentials().as_ref());
    girder_core::connector::attach_prompt_mcp(Arc::clone(mcp_live));
    girder_core::connector::register_connector_account_methods_with(remote, &connector_config);
    // `storageDomain.*`: schema-checked domains already open in this process. An empty catalog still
    // registers the methods and answers `domain-not-open` rather than inventing records.
    let storage_domains = Arc::new(girder_core::DomainCatalog::new());
    girder_core::register_storage_domain_methods(remote, &storage_domains);
    // `agentTeams.setEnabled`: whether a session's tree runs as a team. The root is the caller's
    // assertion, checked rather than trusted, because this build holds no subagent tree to derive it.
    girder_core::team::agent_teams::register_agent_team_methods(remote, &session_catalog());
    // `agentPresets.*`: the capability sets a session may start from. This build's presets name
    // tools and a model rather than a Cordis plugin list, which is stated in the module.
    // A profile that recorded an unresolved skill directory keeps that status on `broken`.
    girder_core::preset::agent_presets::register_agent_preset_methods(
        remote,
        presets,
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
    market.publish();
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
    let file_fallback = std::env::current_dir()
        .ok()
        .map(|cwd| girder_core::e2b_execution_cwd(&cwd));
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
) {
    girder_core::register_projection_methods(remote, projections);
    girder_core::register_job_methods(remote, jobs);
}

/// Tells the runtime what the configured model accepts.
///
/// Extracted from `serve` rather than left inline: that function had reached the length the linter enforces, and a
/// block that reads a route table is a function whether or not it has a name.
struct ResolvedModelLimits {
    window: Option<u64>,
    output: Option<u32>,
    images: bool,
}

pub(crate) fn model_limits_for(
    routes: &girder_core::RouteRegistry,
    model: &str,
) -> Option<ResolvedModelLimits> {
    let resolved = if let Ok((_route, info)) = routes.resolve("deepseek", Some(model)) {
        info
    } else if let Ok((_route, info)) = routes.resolve(model, None) {
        info
    } else {
        let mut found = None;
        for name in routes.names() {
            if let Ok((_route, info)) = routes.resolve(&name, Some(model)) {
                found = Some(info);
                break;
            }
        }
        found?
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

/// The MCP servers written under `mcp.servers`. A missing or unreadable list is no servers.
fn configured_mcp_servers(
    settings: &dyn girder_core::SettingsStore,
) -> Vec<girder_core::mcp::config::ServerConfig> {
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
    settings: &dyn girder_core::SettingsStore,
    credentials: Option<Arc<dyn girder_core::CredentialSource>>,
) -> (
    Arc<Vec<girder_core::mcp::config::ServerConfig>>,
    Arc<girder_core::McpRegistry>,
) {
    let configs = configured_mcp_servers(settings);
    let registry = Arc::new(girder_core::McpRegistry::new());
    for server in configs.iter().filter(|server| server.enabled) {
        let transport: Arc<dyn girder_core::McpTransport> = if let Some(url) = &server.url {
            let headers = girder_core::http_headers_with_grant(server, credentials.as_deref());
            match girder_core::McpHttp::with_timeout(
                server.name.clone(),
                url.clone(),
                headers,
                Some(std::time::Duration::from_secs(20)),
            ) {
                Ok(http) => Arc::new(http),
                Err(error) => {
                    eprintln!("[mcp] {}: {error}", server.name);
                    continue;
                }
            }
        } else {
            Arc::new(girder_core::McpSubprocess::new(
                server.command.clone(),
                server.args.clone(),
            ))
        };
        if registry.add(server.name.clone(), transport).is_err() {
            eprintln!("[mcp] {} skipped (the name is already used)", server.name);
            continue;
        }
        registry.set_tool_loading(&server.name, server.tool_loading);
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

fn register_settings_adapters(runtime: &mut Arc<girder_core::AgentRuntime>) {
    let path = sessions_root().join("settings.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(providers) = document.get("providers") else {
        return;
    };
    let installed = girder_core::llm::pi_ai_apply::InstalledRoutes::new();
    let Ok(profiles) = girder_core::llm::pi_ai_apply::resolve_profiles_from_json(
        providers,
        &installed,
        girder_core::llm::provider_catalog::Validation::Deferred,
    ) else {
        return;
    };
    for (name, profile) in profiles {
        match girder_core::llm::pi_ai_apply::adapter_from_profile(&profile) {
            Ok(adapter) => {
                girder_core::AgentRuntime::register_provider(runtime, name, adapter);
            }
            Err(error) => eprintln!("[settings] adapter `{name}` skipped: {error}"),
        }
    }
}

fn install_authorization(store: Arc<dyn girder_core::CredentialSource>) {
    let service = Arc::new(girder_core::AuthorizationService::new(Arc::clone(&store)));
    girder_core::credentials::authorization::register_host_flows(&service, store);
    girder_core::credentials::authorization::install(service);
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
    Arc::new(girder_core::RetryingProvider::new(
        provider,
        call_retry_policy(&cli.model),
    ))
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
) -> Result<Option<girder_core::boot::app::EnvLayer>, String> {
    let path = std::path::Path::new(dir).join(".env");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "`{}` cannot be read: {error}; this build will not start from an environment it cannot inspect",
                path.display()
            ));
        }
    };
    girder_core::boot::app::check_env_layer(dir, home, &text)
        .map(Some)
        .map_err(|refusal| match refusal.kind {
            girder_core::boot::app::EnvErrorKind::Refused => format!(
                "`{}` sets `{}`, which only the launching environment may set: {}",
                refusal.path, refusal.name, refusal.remedy
            ),
            girder_core::boot::app::EnvErrorKind::Unreadable => {
                format!("`{}` cannot be read: {}", refusal.path, refusal.remedy)
            }
        })
}

/// Reads and validates both `.env` layers, and layers them over the inherited environment.
fn boot_env_layers() -> Result<EnvLayers, String> {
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
/// Registers the `goal` namespace.
///
/// A goal decides whether a turn ends the session or continues it, and 575 lines of state machine were reachable only from
/// inside this build. The store is in-memory on purpose: `goal.rs` treats a restart as disarming a goal, so persisting one
/// across a restart would contradict the rule the state machine is built on.
fn register_goal_surface(
    remote: &mut girder_core::RemoteRegistry,
    bus: &Arc<EventBus>,
    live_goals: &Arc<std::sync::Mutex<girder_core::GoalState>>,
) {
    let goals = Arc::new(girder_core::MemoryGoalStore::new());
    goals.bind_bus(Arc::clone(bus));
    goals.bind_live_state(Arc::clone(live_goals));
    let goals: Arc<dyn girder_core::GoalStore> = goals;
    girder_core::register_goal_methods(remote, &goals);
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

fn register_settings_surface(
    remote: &mut girder_core::RemoteRegistry,
    settings: &Arc<dyn girder_core::SettingsStore>,
    bus: &Arc<EventBus>,
) {
    girder_core::register_settings_methods_with_bus(remote, settings, Some(Arc::clone(bus)));
}

fn register_host_surface(remote: &mut girder_core::RemoteRegistry, workspace: &std::path::Path) {
    let opener: Arc<dyn girder_core::Opener> = match girder_core::SystemOpener::detect() {
        Ok(opener) => Arc::new(opener),
        Err(reason) => Arc::new(girder_core::UnavailableOpener::new(reason)),
    };
    girder_core::register_open_workspace_path(remote, workspace, &opener);
    // What the desktop can do with a path: whether opening is possible at all, which file manager, and -- on Linux,
    // where the probe is real -- which applications would accept it.
    girder_core::register_workspace_desktop_methods(remote, workspace, &opener);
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
    girder_core::register_goal_tools(tools, std::sync::Arc::clone(goals));

    // Skills are discovered from the workspace rather than left to a registry nobody fills: a registry created empty
    // at the registration site offers a `skill` tool that can only ever answer "no skills", which is
    // indistinguishable from a broken one.
    tools.register(girder_core::skill_tool(Arc::new(discovered_skills(
        workspace,
    ))));
    tools.register(girder_core::lsp_tool(Arc::new(
        girder_core::discover_lsp_registry(workspace),
    )));

    // A workflow needs an engine. Without one the run tool reports that rather than accepting work it cannot do.
    girder_core::register_workflow_tools(tools, workflows);
    #[cfg(windows)]
    girder_core::register_pwsh_tool(tools);
    girder_core::boot::stable_tools::register_load_workspace_dependencies_tool(tools);
    girder_core::boot::stable_tools::register_cordis_inspect_tool(tools);
}

/// Selects native or PTC execution. PTC fails closed when the TypeScript runtime is missing.
fn select_tool_executor(tools: &std::sync::Arc<girder_core::ToolRegistry>) -> Result<(), String> {
    match std::env::var("GIRDER_TOOL_EXECUTOR")
        .unwrap_or_else(|_| "native".to_owned())
        .as_str()
    {
        "native" => {
            tools.set_executor(girder_core::ToolExecutorKind::Native);
            // Keep the reserved transport installed so a later `ptc` preset can select it.
            girder_core::register_run_code_tool(tools);
        }
        "ptc" => {
            girder_core::require_typescript_runtime()?;
            tools.set_executor(girder_core::ToolExecutorKind::Ptc);
            girder_core::register_run_code_tool(tools);
        }
        other => {
            return Err(format!(
                "GIRDER_TOOL_EXECUTOR must be `native` or `ptc`, not `{other}`"
            ));
        }
    }
    if let Ok(order) = std::env::var("GIRDER_TOOL_ORDER") {
        let names: Vec<String> = order
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        tools
            .set_tool_order(names)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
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

/// Production compaction measures token pressure (threshold 0.8, retain 0.16, headroom 65536).
///
/// `GIRDER_COMPACT_AFTER` is the explicit message-count override. A value that does not parse
/// falls back to 80 messages, the historical count. Unset, the loop uses the context window and
/// does not compact by message count.
fn compaction_policy() -> girder_core::CompactionPolicy {
    match std::env::var("GIRDER_COMPACT_AFTER") {
        Ok(value) => {
            let trigger = value.parse::<usize>().unwrap_or(80);
            girder_core::CompactionPolicy::new(
                trigger,
                girder_core::CompactionPolicy::default().keep_recent,
            )
        }
        Err(_) => girder_core::CompactionPolicy::token_pressure(),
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
        // An explicit SQLite path is a deployment contract: falling back to the directory
        // backend would make a restart look like every session vanished while still accepting
        // writes to a different store. Fail hard so the operator fixes the database.
        let catalog = girder_core::SqliteSessionCatalog::open(&path).unwrap_or_else(|error| {
            panic!("[session] sqlite backend unavailable at `{path}`: {error}");
        });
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
    let workspace = girder_core::e2b_execution_cwd(
        &std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
    );
    // Kept concrete until the subagent tools have registered against it: `register_subagent_tools` takes
    // `&ToolRegistry`, and converting first would leave the traced `subagent` tool unregistered while the plain one it
    // replaces is absent too.
    let tools = Arc::new(ToolRegistry::new());
    let (directory, plans, teams) = register_tools(&tools, &workspace, &cli.sandbox)?;
    // The capability tools need a goal state; a prompt run gets its own, which is the same lifetime as the run.
    let goals = Arc::new(std::sync::Mutex::new(girder_core::GoalState::new()));
    register_capability_tools(&tools, &workspace, &goals);
    let prompt_settings =
        girder_core::FileSettingsStore::open(sessions_root().join("settings.json"));
    let local_creds = match local_credentials() {
        Ok(creds) => {
            girder_core::credentials::lookup::install(
                Arc::clone(&creds) as Arc<dyn girder_core::CredentialSource>
            );
            Some(creds)
        }
        Err(error) => {
            eprintln!("[credentials] {error}");
            None
        }
    };
    let _mcp = mount_mcp(
        Arc::clone(&tools),
        &prompt_settings,
        local_creds
            .clone()
            .map(|creds| creds as Arc<dyn girder_core::CredentialSource>),
    )
    .await;
    if let Some(creds) = local_creds.clone() {
        let (origin, transport) = girder_core::credentials::account_rpc::account_config_from_env();
        girder_core::credentials::account_rpc::bind_inference_auth(creds, origin, transport);
    }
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

    let bus = Arc::new(EventBus::new());
    girder_core::document::office_kit::bind_output_lifetime(&bus);
    let mut context = LoopContext::new(
        provider,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session),
        bus,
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
    girder_core::deliverables::ensure_host(context.bus.as_ref()).await;
    context.session_catalog = Some(session_catalog());
    context.enable_host_context();
    context.compaction = Some(compaction_policy());
    context.goal = Some(std::sync::Arc::clone(&goals));
    let routes = build_routes(&cli.model);
    girder_core::register_list_subagent_models_tool(&tools, Arc::clone(&routes));
    if let Err(error) = select_tool_executor(&tools) {
        anyhow::bail!("{error}");
    }
    if let Some(limits) = model_limits_for(&routes, &cli.model) {
        context.accepts_images = limits.images;
        context.context_window = limits.window;
        context.max_output_tokens = limits.output;
    }
    context.provider_name = Some("deepseek".to_owned());
    context.routes = Some(Arc::clone(&routes));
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

    let dispose_result = girder_core::e2b_dispose_installed().await;

    if let Some(error) = failed {
        return Err(anyhow::anyhow!(error));
    }
    dispose_result.map_err(|error| anyhow::anyhow!(error))?;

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
        "bash" => r#"{"description":"list workspace files","command":"ls -1 | head -5"}"#,
        "glob" => r#"{"pattern":"*"}"#,
        "grep" => r#"{"pattern":"."}"#,
        "read" => r#"{"file_path":"README.md"}"#,
        "write" => {
            r#"{"file_path":"offline-written.txt","content":"written by the offline provider\n"}"#
        }
        "edit" => "{\"file_path\":\"README.md\",\"old_string\":\"#\",\"new_string\":\"# \"}",
        "apply_patch" => {
            r#"{"input":"*** Begin Patch
*** End Patch
"}"#
        }
        "todo_write" => r#"{"todos":[{"content":"look around","status":"in_progress"}]}"#,
        "web_fetch" => r#"{"url":"https://example.com"}"#,
        "web_search" => r#"{"queries":["example"]}"#,
        "present" => r#"{"files":[{"path":"README.md"}]}"#,
        "office_render" => r#"{"input":"report.docx"}"#,
        "office_convert" | "office_recalculate" => r#"{"input":"report.docx","format":"pdf"}"#,
        "job_list" | "list_agents" | "get_goal" => "{}",
        "job_output" | "job_kill" => r#"{"job_id":"missing"}"#,
        "lsp" => r#"{"operation":"hover","file_path":"README.md","line":1,"character":1}"#,
        // The default keeps the original behaviour for `list` and anything this build does not know about, so an
        // unknown tool name reports its own argument error rather than being silently skipped.
        _ => r#"{"path":"."}"#,
    }
    .to_owned()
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

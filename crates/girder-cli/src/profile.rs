//! Host entry points for the six bundle profiles.
//!
//! `girder --profile headless|web|acp|sdk|sdk-minimal` does not fall through to clap. Help stays a
//! usage message, and a zero-argument ACP or SDK invocation is what claims stdin.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser as _;
use futures::StreamExt as _;
use girder_core::{
    AgentId, EventBus, FinishReason, LoopContext, LoopStep, StreamChunk, ToolRegistry,
    ToolRegistryView,
};
use tokio_util::sync::CancellationToken;

use crate::{Cli, ServeWeb};

/// Profiles whose command line is the bundle contract rather than `girder`'s clap grammar.
pub fn is_bundle_profile(profile: &str) -> bool {
    matches!(profile, "headless" | "web" | "acp" | "sdk" | "sdk-minimal")
}

/// Run one bundle profile on the caller's runtime. The value is the process exit code.
pub async fn run(profile: &str, args: &[String]) -> i32 {
    let selected = args.iter().any(|arg| arg == "--e2b");
    if let Err(error) = crate::install_e2b_if_selected(selected).await {
        eprintln!("{error}");
        return 1;
    }
    let code = match profile {
        "headless" => run_headless(args).await,
        "web" => run_web(args).await,
        "acp" | "sdk" | "sdk-minimal" => run_stdio(profile, args),
        _ => 2,
    };
    if let Err(error) = girder_core::e2b_dispose_installed().await {
        eprintln!("{error}");
        if code == 0 {
            return 1;
        }
    }
    code
}

fn run_stdio(profile: &str, args: &[String]) -> i32 {
    let gate = if profile == "acp" {
        girder_core::bridge::parse_acp(args)
    } else {
        girder_core::bridge::parse_sdk(profile, args)
    };
    match gate {
        girder_core::bridge::StdioGate::Help { text } => {
            print!("{text}");
            0
        }
        girder_core::bridge::StdioGate::Error { message } => {
            eprintln!("{message}");
            1
        }
        girder_core::bridge::StdioGate::Accepted { .. } => {
            if let Err(error) = start_stdio(profile) {
                eprintln!("dsh: {error}");
                1
            } else {
                0
            }
        }
    }
}

fn start_stdio(profile: &str) -> anyhow::Result<()> {
    announce_unresolved(profile);
    if profile == "sdk" || profile == "sdk-minimal" {
        let flag = if profile == "sdk-minimal" {
            false
        } else {
            match std::env::var("DSH_MAX_TOKENS_AS_SUCCESS") {
                Ok(value) => serde_json::from_str(&value).unwrap_or(true),
                Err(_) => true,
            }
        };
        let policy = if profile == "sdk-minimal" {
            let persona = std::env::var("DSH_SYSTEM_PROMPT")
                .unwrap_or_else(|_| "You are a helpful software engineer assistant.".to_owned());
            girder_core::PromptPolicy::sdk_minimal(persona)
        } else {
            girder_core::PromptPolicy::default()
        };
        girder_core::bridge::install_sdk_bundle(flag, policy);
    }
    let model = std::env::var("GIRDER_MODEL").unwrap_or_else(|_| {
        if profile == "acp" {
            "deepseek-v4-flash".to_owned()
        } else {
            "deepseek-flash".to_owned()
        }
    });
    let creds = match crate::local_credentials() {
        Ok(creds) => {
            girder_core::credentials::lookup::install(
                std::sync::Arc::clone(&creds) as std::sync::Arc<dyn girder_core::CredentialSource>
            );
            Some(creds)
        }
        Err(error) => {
            eprintln!("[credentials] {error}");
            None
        }
    };
    let lookup = |name: &str| crate::lookup_credential(creds.as_deref(), name);
    let sessions = crate::sessions_root().join(profile);
    if profile == "acp" {
        match girder_core::provider_from_environment_lookup(lookup) {
            Ok(provider) => {
                girder_core::bridge::serve_acp_stdio_with_provider_persistent(
                    provider, model, sessions,
                )?;
            }
            Err(_) => girder_core::bridge::serve_acp_stdio_persistent(sessions)?,
        }
    } else {
        let catalog = crate::sdk_session_catalog();
        let attachments = Arc::new(girder_core::AttachmentFileStore::open(
            crate::attachments_root(),
        )?);
        match girder_core::provider_from_environment_lookup(lookup) {
            Ok(provider) => {
                girder_core::bridge::serve_sdk_stdio_with_provider_persistent_and_attachments(
                    provider,
                    model,
                    catalog,
                    attachments,
                )?;
            }
            Err(_) => {
                girder_core::bridge::serve_sdk_stdio_persistent_with_attachments(
                    catalog,
                    attachments,
                )?;
            }
        }
    }
    Ok(())
}

async fn run_web(args: &[String]) -> i32 {
    match girder_core::host::web_glue::parse_web(args) {
        girder_core::host::web_glue::WebParse::Help(text) => {
            print!("{text}");
            0
        }
        girder_core::host::web_glue::WebParse::Error(message) => {
            eprintln!("{message}");
            1
        }
        girder_core::host::web_glue::WebParse::Ready(ready) => {
            let host = ready.host.clone().unwrap_or_else(|| "127.0.0.1".to_owned());
            let port = u16::try_from(ready.port.unwrap_or(3080)).unwrap_or(3080);
            let bind = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            let cli = Cli::parse_from(["girder", "serve"]);
            let mut bundle_env = girder_core::boot::bundle::BundleEnv::for_profile("web");
            bundle_env.web.host = ready.host.clone();
            bundle_env.web.port = ready.port;
            bundle_env.web.public_url = ready.public_url.clone();
            bundle_env.web.trusted_hosts = ready.trusted_hosts.clone();
            bundle_env.web.open_browser = ready.open_browser;
            let presets = match girder_core::boot::bundle::compose("web", &bundle_env) {
                Ok(tree) => {
                    announce_tree(&tree);
                    girder_core::boot::bundle::agent_presets_from_profile(&tree)
                }
                Err(error) => {
                    eprintln!("dsh: {error}");
                    None
                }
            };
            let web = ServeWeb {
                host: ready.host.clone(),
                port: Some(port),
                public_url: ready.public_url.clone(),
                trusted_hosts: ready.trusted_hosts.clone(),
                no_open: !ready.open_browser,
                profile_web: true,
                presets,
            };
            let tls_cert = ready.tls.as_ref().map(|tls| PathBuf::from(&tls.cert_file));
            let tls_key = ready.tls.as_ref().map(|tls| PathBuf::from(&tls.key_file));
            if let Err(error) =
                crate::serve(cli, bind, Vec::new(), None, false, tls_cert, tls_key, web).await
            {
                eprintln!("dsh: {error}");
                1
            } else {
                0
            }
        }
    }
}

async fn run_headless(args: &[String]) -> i32 {
    let parsed = girder_core::headless::parse_headless(args, std::io::stdin().is_terminal());
    match &parsed {
        girder_core::headless::HeadlessParse::Help(text) => {
            print!("{text}");
            return 0;
        }
        girder_core::headless::HeadlessParse::Error { .. } => {
            print!("{}", parsed.stdout());
            eprint!("{}", parsed.stderr());
            return parsed.exit_code();
        }
        girder_core::headless::HeadlessParse::Ready(_) => {}
    }
    let girder_core::headless::HeadlessParse::Ready(startup) = parsed else {
        return 1;
    };
    let mut bundle_env = girder_core::boot::bundle::BundleEnv::for_profile("headless");
    bundle_env.headless = startup.clone();
    let tree = match girder_core::boot::bundle::compose("headless", &bundle_env) {
        Ok(tree) => tree,
        Err(error) => {
            fail_headless(&startup, &error);
            return 1;
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(path) => path.display().to_string(),
        Err(error) => {
            fail_headless(&startup, &error.to_string());
            return 1;
        }
    };
    announce_tree(&tree);
    let (session_found, header, events) = match &startup.session_id {
        Some(session_id) => {
            let path = crate::sessions_root().join(format!("{session_id}.jsonl.zst"));
            match girder_core::headless::load_adoption_log(&path) {
                Ok(Some(log)) => (true, log.header, log.events),
                Ok(None) => (
                    false,
                    girder_core::headless::AdoptionHeader::default(),
                    Vec::new(),
                ),
                Err(error) => {
                    fail_headless(&startup, &error);
                    return 1;
                }
            }
        }
        None => (
            true,
            girder_core::headless::AdoptionHeader::default(),
            Vec::new(),
        ),
    };
    let stdin = match startup.task.as_deref() {
        None | Some("-") => {
            let mut buffer = String::new();
            if let Err(error) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer) {
                fail_headless(&startup, &error.to_string());
                return 1;
            }
            buffer
        }
        Some(_) => String::new(),
    };
    let enabled = |id: &str| tree.row(id).is_some_and(|row| row.enabled);
    let known_presets = tree
        .row("permission")
        .and_then(|row| row.config.as_ref())
        .and_then(|config| config.get("presets"))
        .and_then(|presets| presets.as_object())
        .map(|presets| presets.keys().cloned().collect())
        .unwrap_or_else(|| {
            vec![
                "read-only".to_owned(),
                "workspace-write".to_owned(),
                "danger-full-access".to_owned(),
            ]
        });
    let sandbox_roots = tree
        .row("sandbox-policy")
        .and_then(|row| row.config.as_ref())
        .and_then(|config| config.get("additionalWritableRoots"))
        .and_then(|roots| roots.as_array())
        .map(|roots| {
            roots
                .iter()
                .filter_map(|root| root.as_str().map(str::to_owned))
                .collect()
        });
    let services = girder_core::headless::HeadlessServices {
        core_ready: enabled("agent-loop")
            && enabled("agent-default-model")
            && enabled("session-persistence-jsonl"),
        session_persistence: enabled("session-persistence-jsonl"),
        session_query: enabled("session-query-sqlite"),
        permission_presets: enabled("permission"),
        known_presets,
        approval: enabled("approval"),
        sandbox_roots,
        session_found,
        header: header.clone(),
        events: events.clone(),
        live_agent: startup
            .session_id
            .as_deref()
            .is_some_and(|id| girder_core::headless::LiveTable::process().contains(id)),
        stdin: stdin.clone(),
        cwd: cwd.clone(),
        ..girder_core::headless::HeadlessServices::default()
    };
    if let Err(report) = girder_core::headless::gate_headless(&startup, &services) {
        print!("{}", report.stdout);
        eprint!("{}", report.stderr);
        return match report.effect {
            girder_core::headless::RunEffect::Exit(code) => code,
            girder_core::headless::RunEffect::ReturnedWithoutExit => 0,
        };
    }
    let task = match startup.task.as_deref() {
        None | Some("-") => stdin,
        Some(task) => task.to_owned(),
    };
    let session_id = startup.session_id.clone().unwrap_or_else(fresh_session_id);
    let adopting = startup.session_id.is_some();
    let claim = if adopting {
        match girder_core::headless::LiveClaim::try_process(&session_id) {
            Some(claim) => Some(claim),
            None => {
                if let Err(issue) =
                    girder_core::headless::assert_adoptable(&header, &events, &session_id, &cwd)
                {
                    fail_headless(&startup, &issue.message);
                    return 1;
                }
                fail_headless(
                    &startup,
                    &format!(
                        "session \"{session_id}\" is live in this process, so the one-shot runner cannot own an exclusive run interval"
                    ),
                );
                return 1;
            }
        }
    } else {
        None
    };
    let code = match drive_headless(&startup, &task, &session_id, adopting, &cwd).await {
        Ok(code) => code,
        Err(error) => {
            fail_headless(&startup, &error.to_string());
            1
        }
    };
    drop(claim);
    code
}

fn fresh_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(
        "session-{}-{}-{n}",
        std::process::id(),
        girder_core::now_millis()
    )
}

fn announce_unresolved(profile: &str) {
    let env = girder_core::boot::bundle::BundleEnv::for_profile(profile);
    if let Ok(tree) = girder_core::boot::bundle::compose(profile, &env) {
        announce_tree(&tree);
    }
}

fn announce_tree(tree: &girder_core::boot::bundle::ProfileTree) {
    if let Some(diagnostic) = girder_core::boot::bundle::unresolved_skill_diagnostic(tree) {
        for line in diagnostic.lines() {
            eprintln!("dsh: {line}");
        }
    }
}

fn fail_headless(startup: &girder_core::headless::HeadlessStartup, message: &str) {
    if startup.json {
        let line = girder_core::headless::error_event_line(message);
        println!("{line}");
    }
    eprintln!("dsh: {message}");
}

async fn drive_headless(
    startup: &girder_core::headless::HeadlessStartup,
    task: &str,
    session_id: &str,
    adopting: bool,
    cwd: &str,
) -> anyhow::Result<i32> {
    let path = crate::sessions_root().join(format!("{session_id}.jsonl.zst"));
    if adopting {
        let Some(log) = girder_core::headless::load_adoption_log(&path)
            .map_err(|error| anyhow::anyhow!(error))?
        else {
            anyhow::bail!(
                "session \"{session_id}\" does not exist; omit --session-id to start a new Session"
            );
        };
        girder_core::headless::assert_adoptable(&log.header, &log.events, session_id, cwd)
            .map_err(|issue| anyhow::anyhow!(issue.message))?;
    }
    let workspace = girder_core::e2b_execution_cwd(&PathBuf::from(cwd));
    let mode = startup
        .permission_mode
        .clone()
        .unwrap_or_else(|| "workspace-write".to_owned());
    let roots: Vec<PathBuf> = startup
        .additional_writable_roots
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let tools = Arc::new(ToolRegistry::new());
    let (directory, plans, teams) =
        crate::register_tools_with_roots(&tools, &workspace, &mode, &roots)?;
    let parents = Arc::new(girder_core::LiveParents::new());
    let children = Arc::new(girder_core::subagent::rpc::RunningChildren::new());
    let model = std::env::var("GIRDER_MODEL").unwrap_or_else(|_| "deepseek-flash".to_owned());
    let cli = Cli {
        command: None,
        prompt: None,
        session: None,
        model: model.clone(),
        max_turns: 16,
        sandbox: mode.clone(),
        verbose: false,
        tool: "bash".to_owned(),
        e2b: false,
        max_depth: 2,
        subagent_models: Vec::new(),
    };
    girder_core::register_live_subagent_tools(
        &tools,
        girder_core::SubagentRegistry::shared(),
        Arc::clone(&parents),
        Arc::clone(&children),
        cli.max_depth,
    );
    let provider = crate::build_provider_with_lookup(&cli, |name| {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    });
    let session = open_headless_session(&path, session_id, adopting, cwd)?;
    let agent_key =
        AgentId::new(session_id).unwrap_or_else(|_| AgentId::new("headless").expect("valid id"));
    let session_brand = girder_core::SessionId::new(session_id)
        .unwrap_or_else(|_| girder_core::SessionId::new("headless").expect("valid id"));
    let agent = Arc::new(girder_core::Agent::new(
        girder_core::AgentSpec::root(
            session_brand,
            girder_core::AgentOptions::new("deepseek", &model),
        )
        .with_cwd(workspace.display().to_string()),
    ));
    agent.bind_handle();
    agent.bind_session(Arc::clone(&session) as Arc<dyn girder_core::Session>);
    let bus = Arc::new(EventBus::new());
    girder_core::document::office_kit::bind_output_lifetime(&bus);
    let mut context = LoopContext::new(
        provider,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session),
        bus,
        model.clone(),
        agent_key.clone(),
    );
    context.refine_titles = true;
    context.working_directory = directory;
    context.session_catalog = Some(crate::session_catalog());
    context.enable_host_context();
    context.plan_sessions = Some(plans);
    context.team_sessions = Some(teams);
    context.max_turns = cli.max_turns;
    let routes = crate::build_routes(&model);
    if let Some(limits) = crate::model_limits_for(&routes, &model) {
        context.accepts_images = limits.images;
        context.context_window = limits.window;
        context.max_output_tokens = limits.output;
    }
    context.provider_name = Some("deepseek".to_owned());
    context.routes = Some(routes);
    context = context.with_agent(Arc::clone(&agent));
    let context = Arc::new(context);
    let _parent = parents.publish(agent_key.as_str(), Arc::clone(&context));
    let mut sink = Vec::new();
    let mut projection = startup
        .json
        .then(|| girder_core::headless::project_json_run(&mut sink, session_id, cwd, None));
    let cancel = CancellationToken::new();
    agent.begin_running();
    let mut stream = Box::pin(girder_core::run(
        Arc::clone(&context),
        task.to_owned(),
        cancel,
    ));
    let mut last_reason = None;
    let mut text = String::new();
    let mut reasoning_open = false;
    while let Some(step) = stream.next().await {
        let step = match step {
            Ok(step) => step,
            Err(error) => {
                agent.finish_running();
                settle_parent(&agent, &children, agent_key.as_str(), session.as_ref()).await;
                return Err(anyhow::anyhow!(error));
            }
        };
        match step {
            LoopStep::TurnStarted { turn } => {
                if let Some(projection) = projection.as_mut() {
                    projection.push(&girder_core::headless::ProjectEvent::TurnStart { turn });
                }
            }
            LoopStep::Chunk(StreamChunk::ReasoningDelta { text: delta, .. }) if !startup.json => {
                if delta.is_empty() {
                    continue;
                }
                if !reasoning_open {
                    eprint!("dsh: reasoning:\n");
                    reasoning_open = true;
                }
                eprint!("{delta}");
            }
            LoopStep::Chunk(StreamChunk::TextDelta { .. })
            | LoopStep::Chunk(StreamChunk::BlockStart { .. })
            | LoopStep::Chunk(StreamChunk::BlockEnd { .. })
            | LoopStep::Chunk(StreamChunk::ToolCallDelta { .. })
            | LoopStep::Chunk(StreamChunk::Finish { .. })
                if !startup.json && reasoning_open =>
            {
                eprintln!();
                reasoning_open = false;
            }
            LoopStep::AssistantMessage(message) => {
                let mut blocks = Vec::new();
                for block in &message.content {
                    match block {
                        girder_core::ContentBlock::Text { text: body } => {
                            if !body.is_empty() {
                                text = body.clone();
                            }
                            blocks.push(girder_core::headless::AssistantBlock::Text(body.clone()));
                        }
                        girder_core::ContentBlock::Reasoning { text: body } => {
                            blocks.push(girder_core::headless::AssistantBlock::Reasoning(
                                body.clone(),
                            ));
                        }
                        _ => {}
                    }
                }
                if let Some(projection) = projection.as_mut() {
                    projection.push(&girder_core::headless::ProjectEvent::AssistantMessage {
                        content: blocks,
                        usage: message.usage.map(|usage| girder_core::headless::StepUsage {
                            input_tokens: usage.input,
                            output_tokens: usage.output,
                            total_tokens: None,
                            cache_read_tokens: Some(usage.cached),
                            cache_write_tokens: None,
                            reasoning_tokens: None,
                        }),
                        stream: Vec::new(),
                    });
                }
            }
            LoopStep::ToolStarted {
                id,
                name,
                arguments,
            } => {
                if let Some(projection) = projection.as_mut() {
                    projection.push(&girder_core::headless::ProjectEvent::ToolCall {
                        call_id: id,
                        name,
                        arguments,
                    });
                }
            }
            LoopStep::ToolFinished {
                id,
                is_error,
                content,
            } => {
                if let Some(projection) = projection.as_mut() {
                    let result = content
                        .iter()
                        .filter_map(|block| match block {
                            girder_core::ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>();
                    projection.push(&girder_core::headless::ProjectEvent::ToolResult {
                        append: true,
                        call_id: id,
                        is_error,
                        result,
                        error: None,
                    });
                }
            }
            LoopStep::TurnEnded { turn, reason } => {
                let projected = match &reason {
                    FinishReason::Stop => girder_core::headless::TurnReason::Completed,
                    FinishReason::Error { message } => girder_core::headless::TurnReason::Error {
                        code: "MODEL".to_owned(),
                        message: message.clone(),
                    },
                    other => girder_core::headless::TurnReason::Other(
                        serde_json::json!({ "kind": format!("{other:?}") }),
                    ),
                };
                if let Some(projection) = projection.as_mut() {
                    projection.push(&girder_core::headless::ProjectEvent::TurnEnd {
                        turn,
                        reason: projected.clone(),
                    });
                }
                last_reason = Some(projected);
            }
            LoopStep::Chunk(_) => {}
        }
    }
    if reasoning_open {
        eprintln!();
    }
    agent.finish_running();
    settle_parent(&agent, &children, agent_key.as_str(), session.as_ref()).await;
    let code = match &last_reason {
        Some(girder_core::headless::TurnReason::Completed) => 0,
        _ => 1,
    };
    if let Some(girder_core::headless::TurnReason::Error {
        code: error_code,
        message,
    }) = &last_reason
    {
        eprintln!("dsh: {error_code}: {message}");
    }
    if let Some(mut projection) = projection {
        projection.finish(&text, last_reason.as_ref());
        drop(projection);
        print!("{}", String::from_utf8_lossy(&sink));
    } else {
        println!("{text}");
    }
    Ok(code)
}

fn open_headless_session(
    path: &std::path::Path,
    session_id: &str,
    adopting: bool,
    cwd: &str,
) -> anyhow::Result<Arc<dyn girder_core::Session>> {
    let store = girder_core::SessionStore::new(path);
    if !adopting {
        let mut header =
            girder_core::session::extra::StorageHeader::new(session_id, girder_core::now_millis());
        header.cwd = Some(cwd.to_owned());
        let meta = girder_core::session::extra::StorageMeta::new(header, None)
            .map_err(|error| anyhow::anyhow!(error))?;
        let created = store
            .touch_with_header(&meta.record())
            .map_err(|error| anyhow::anyhow!(error))?;
        if !created {
            anyhow::bail!("session \"{session_id}\" already exists; pass --session-id to adopt it");
        }
    }
    Ok(Arc::new(store))
}

async fn settle_parent(
    agent: &girder_core::Agent,
    children: &Arc<girder_core::subagent::rpc::RunningChildren>,
    session_id: &str,
    session: &dyn girder_core::Session,
) {
    loop {
        agent.when_idle().await;
        let idle_seq = session_seq(session).await;
        let waiting = Arc::clone(children);
        let root = session_id.to_owned();
        let child_work = tokio::task::spawn_blocking(move || waiting.wait_for_tree_work(&root))
            .await
            .unwrap_or(false);
        let parent_idle = agent.phase() == girder_core::AgentPhase::Idle;
        let unchanged = session_seq(session).await == idle_seq;
        if girder_core::headless::observation_settled(child_work, parent_idle, unchanged) {
            break;
        }
    }
}

async fn session_seq(session: &dyn girder_core::Session) -> usize {
    session
        .replay()
        .await
        .map(|events| events.len())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn headless_route_limits_follow_built_in_image_modality() {
        let flash = crate::build_routes("deepseek-flash");
        let flash_limits = crate::model_limits_for(&flash, "deepseek-flash").expect("flash");
        assert!(flash_limits.images);
        let pro = crate::build_routes("deepseek-v4-pro");
        let pro_limits = crate::model_limits_for(&pro, "deepseek-v4-pro").expect("pro");
        assert!(!pro_limits.images);
    }
}

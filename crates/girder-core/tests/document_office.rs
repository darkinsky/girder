//! Host `packages/document` parity: generation, authorized render, skill gate, images, cache, outputs.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use girder_core::api::config::WorkspaceRegistry;
use girder_core::document::office_kit::{self, NAMESPACE};
use girder_core::document::office_outputs::{DEFAULT_MAX_BYTES, DEFAULT_RETENTION, OutputStore};
use girder_core::document::tools::{self, mark_activated, register_office_tools_with_images};
use girder_core::{
    AgentId, AttachmentFileStore, ContentBlock, EventBus, LoopContext, MemorySession, RemoteCall,
    RemoteRegistry, ToolCallId, ToolExecution, ToolRegistry, ToolRegistryView, ToolRunContext,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn kit_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "girder-document-{name}-{}-{}",
        std::process::id(),
        girder_core::now_millis()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

fn tiny_png() -> Vec<u8> {
    // 1x1 PNG.
    base64_decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
    )
}

fn base64_decode(value: &str) -> Vec<u8> {
    fn decode_char(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let a = decode_char(bytes[index]).expect("b64");
        let b = decode_char(bytes[index + 1]).expect("b64");
        let c = bytes.get(index + 2).copied().unwrap_or(b'=');
        let d = bytes.get(index + 3).copied().unwrap_or(b'=');
        out.push((a << 2) | (b >> 4));
        if c != b'=' {
            out.push((b << 4) | (decode_char(c).expect("b64") >> 2));
        }
        if d != b'=' {
            out.push(((decode_char(c).expect("b64") & 0x03) << 6) | decode_char(d).expect("b64"));
        }
        index += 4;
    }
    out
}

fn write_fake_kit(dir: &Path) -> PathBuf {
    let module = dir.join("kit.mjs");
    let png = tiny_png();
    let png_list = png.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    std::fs::write(
        &module,
        format!(
            r#"
import {{ writeFileSync }} from 'node:fs';
export async function createConverter() {{
  return {{
    async render({{ outputPath }}) {{
      writeFileSync(outputPath, '%PDF-1.4\n%%EOF\n');
      return {{ missingFonts: ['Missing Serif'] }};
    }},
    async renderImages({{ outputDir }}) {{
      const path = outputDir + '/page-1.png';
      writeFileSync(path, Buffer.from([{png_list}]));
      return {{ images: [{{ index: 0, path, width: 1, height: 1, page: 1, byteLength: {len} }}], pageCount: 1, dpi: 144, missingFonts: [] }};
    }},
    async convert({{ outputPath }}) {{
      writeFileSync(outputPath, '%PDF-1.4\n%%EOF\n');
      return {{ pageCount: 1, missingFonts: [] }};
    }},
    async recalculate({{ outputPath }}) {{
      writeFileSync(outputPath, 'xlsx');
      return {{ pageCount: 1, missingFonts: [] }};
    }},
  }};
}}
"#,
            len = png.len()
        ),
    )
    .expect("kit");
    module
}

fn require_node() {
    assert!(
        std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok(),
        "node is required for Office kit tests"
    );
}

struct KitGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl KitGuard {
    fn install(module: &Path) -> Self {
        let lock = kit_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        girder_core::document::office_engine::set_test_kit(Some(module.to_path_buf()));
        Self { _lock: lock }
    }

    fn missing() -> Self {
        let lock = kit_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        girder_core::document::office_engine::set_test_kit(Some(PathBuf::from(
            "/no/such/girder-office-kit.mjs",
        )));
        Self { _lock: lock }
    }
}

impl Drop for KitGuard {
    fn drop(&mut self) {
        girder_core::document::office_engine::set_test_kit(None);
    }
}

fn authorized_registry(workspace: &Path) -> (RemoteRegistry, Arc<WorkspaceRegistry>) {
    let workspaces = Arc::new(WorkspaceRegistry::new());
    workspaces
        .register("ws-1", workspace, Some("test".to_owned()), 0)
        .expect("workspace");
    let mut registry = RemoteRegistry::new();
    office_kit::register_office_kit_methods_with_sessions(
        &mut registry,
        Some(Arc::clone(&workspaces)),
        None,
        None,
    );
    (registry, workspaces)
}

#[tokio::test]
async fn generation_is_a_string() {
    let mut registry = RemoteRegistry::new();
    office_kit::register_office_kit_methods(&mut registry);
    let value = registry
        .dispatch(
            NAMESPACE,
            "generation",
            RemoteCall {
                args: json!({}),
                peer: String::new(),
            },
        )
        .await
        .expect("generation");
    assert!(value.is_string(), "{value}");
    assert_eq!(value.as_str(), Some(office_kit::generation().as_str()));
}

#[tokio::test]
async fn render_without_authorization_is_document_render_failed() {
    let mut registry = RemoteRegistry::new();
    office_kit::register_office_kit_methods(&mut registry);
    let error = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("no workspace");
    assert_eq!(error.wire_code(), "document-render/failed");
    assert_eq!(
        error
            .wire_details()
            .and_then(|details| details.get("reason").cloned()),
        Some(json!("unavailable"))
    );
}

#[tokio::test]
async fn render_refuses_a_path_outside_the_workspace() {
    let dir = scratch("outside");
    let outside = scratch("outside-source");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    std::fs::write(outside.join("secret.docx"), "outside OOXML").expect("outside");
    let (registry, _) = authorized_registry(&dir);
    let error = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": outside.join("secret.docx").to_string_lossy(),
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("outside");
    assert!(
        error.wire_code().contains("outside-workspace") || error.to_string().contains("outside"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

#[tokio::test]
async fn render_missing_file_keeps_workspace_file_error() {
    let dir = scratch("missing");
    let (registry, _) = authorized_registry(&dir);
    let error = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "missing.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("missing");
    assert_eq!(error.wire_code(), "workspace-file/not-found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn authorized_render_returns_pdf_bytes_and_metadata() {
    require_node();
    let dir = scratch("render-ok");
    std::fs::write(dir.join("report.docx"), "authorized OOXML").expect("source");
    let kit = write_fake_kit(&dir);
    let _guard = KitGuard::install(&kit);
    let (registry, _) = authorized_registry(&dir);
    let result = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect("render");
    assert_eq!(result.value["eof"], true);
    assert_eq!(result.value["offset"], 0);
    assert_eq!(result.value["generation"], office_kit::generation());
    assert_eq!(result.value["missingFonts"], json!(["Missing Serif"]));
    assert_eq!(result.attachments.len(), 1);
    assert!(result.attachments[0].bytes.starts_with(b"%PDF-"));
    let again = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect("cache");
    assert_eq!(again.attachments[0].bytes, result.attachments[0].bytes);
    std::fs::remove_file(dir.join("report.docx")).expect("removed");
    let gone = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("re-authorize");
    assert_eq!(gone.wire_code(), "workspace-file/not-found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_kit_after_authorization_is_unavailable() {
    let dir = scratch("no-kit");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    let _guard = KitGuard::missing();
    let (registry, _) = authorized_registry(&dir);
    let error = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("kit");
    assert_eq!(error.wire_code(), "document-render/failed");
    assert_eq!(
        error
            .wire_details()
            .and_then(|details| details.get("reason").cloned()),
        Some(json!("unavailable"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unactivated_office_call_is_unknown_tool() {
    let tools = ToolRegistry::new();
    tools::register_office_tools(&tools);
    let ctx = LoopContext::new(
        Arc::new(SilentProvider),
        Arc::new(tools) as Arc<dyn ToolRegistryView>,
        Arc::new(MemorySession::new()),
        Arc::new(EventBus::new()),
        "m",
        AgentId::new("office-agent").expect("id"),
    );
    let result = girder_core::dispatch(
        &ctx,
        ToolExecution {
            call_id: ToolCallId::new("c1").expect("id"),
            name: "office_render".to_owned(),
            arguments: json!({"input": "report.docx"}).to_string(),
            agent_id: AgentId::new("office-agent").expect("id"),
        },
        CancellationToken::new(),
    )
    .await
    .expect("dispatch");
    assert_eq!(result.error_code(), Some("UNKNOWN_TOOL"));
}

#[tokio::test]
async fn office_render_saves_image_attachments() {
    require_node();
    let dir = scratch("images");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    let kit = write_fake_kit(&dir);
    let _guard = KitGuard::install(&kit);
    let store = Arc::new(AttachmentFileStore::open(dir.join("attachments")).expect("store"));
    let tools = ToolRegistry::new();
    register_office_tools_with_images(&tools, Some(store));
    mark_activated("img-agent");
    let tool = tools.get("office_render").expect("render");
    let mut context = ToolRunContext::new(
        ToolExecution {
            call_id: ToolCallId::new("c").expect("id"),
            name: "office_render".to_owned(),
            arguments: "{}".to_owned(),
            agent_id: AgentId::new("img-agent").expect("id"),
        },
        CancellationToken::new(),
    );
    context.workspace = Some(dir.clone());
    context.cwd = Some(dir.clone());
    context.accepts_images = Some(true);
    let result = (tool.execute)(json!({"input": "report.docx"}), context)
        .await
        .expect("render");
    assert!(!result.is_error, "{:?}", result.content);
    assert!(
        result
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "{:?}",
        result.content
    );
    let canonical = std::fs::canonicalize(dir.join("report.docx")).expect("canonical");
    let expected = canonical.to_string_lossy().replace('\\', "/");
    assert_eq!(
        result.meta.as_ref().and_then(|meta| meta.get("path")),
        Some(&json!(expected)),
        "{:?}",
        result.meta
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_dispose_releases_converted_outputs() {
    let bus = EventBus::new();
    office_kit::bind_output_lifetime(&bus);
    let store = girder_core::document::office_outputs::shared();
    let saved = store
        .save("dispose-session", "report.pdf", b"%PDF-1.4\n%%EOF\n")
        .expect("save");
    assert!(saved.is_file());
    bus.emit::<girder_core::session::SessionDisposed>(girder_core::session::SessionLifecycleArgs {
        session_id: "dispose-session".to_owned(),
    });
    assert!(!saved.exists());
}

#[test]
fn output_store_releases_one_session_only() {
    let root = scratch("outputs");
    let store = OutputStore::new(root.clone(), DEFAULT_RETENTION, DEFAULT_MAX_BYTES);
    let first = store
        .save("session-a", "report.pdf", b"%PDF-1.4\n%%EOF\n")
        .expect("save");
    let second = store
        .save("session-b", "other.pdf", b"%PDF-1.4\n%%EOF\n")
        .expect("save");
    store.release("session-a");
    assert!(!first.exists());
    assert!(second.is_file());
    store.release("session-b");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn unsupported_preview_extension_refuses_before_reading_source() {
    let dir = scratch("unsupported");
    let (registry, _) = authorized_registry(&dir);
    let error = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "notes.txt",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("unsupported");
    assert_eq!(error.wire_code(), "document-render/failed");
    assert_eq!(
        error
            .wire_details()
            .and_then(|details| details.get("reason").cloned()),
        Some(json!("unsupported-format"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn source_changed_after_authorize_is_refused() {
    require_node();
    let dir = scratch("changed");
    std::fs::write(dir.join("report.docx"), "unique-changed-source").expect("source");
    let started = dir.join("convert-started");
    let module = dir.join("slow-kit.mjs");
    std::fs::write(
        &module,
        format!(
            r#"
import {{ writeFileSync }} from 'node:fs';
export async function createConverter() {{
  return {{
    async render({{ outputPath }}) {{
      writeFileSync({started:?}, '1');
      await new Promise((resolve) => setTimeout(resolve, 250));
      writeFileSync(outputPath, '%PDF-1.4\n%%EOF\n');
      return {{ missingFonts: [] }};
    }},
  }};
}}
"#,
            started = started.display().to_string()
        ),
    )
    .expect("kit");
    let _guard = KitGuard::install(&module);
    let (registry, _) = authorized_registry(&dir);
    let source = dir.join("report.docx");
    let changer = source.clone();
    let started_flag = started.clone();
    let handle = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !started_flag.is_file() {
            if std::time::Instant::now() > deadline {
                panic!("conversion did not start");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        std::fs::write(&changer, "changed OOXML content now").expect("rewrite");
    });
    let error = registry
        .dispatch_binary(
            NAMESPACE,
            "render",
            RemoteCall {
                args: json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect_err("changed");
    handle.await.expect("changer");
    assert_eq!(error.wire_code(), "document-render/failed");
    assert_eq!(
        error
            .wire_details()
            .and_then(|details| details.get("reason").cloned()),
        Some(json!("source-changed"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn office_convert_saves_under_the_root_session() {
    require_node();
    let dir = scratch("convert-ok");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    let kit = write_fake_kit(&dir);
    let _guard = KitGuard::install(&kit);
    office_kit::note_subagent_parent("convert-child", "convert-root");
    let tools = ToolRegistry::new();
    tools::register_office_tools(&tools);
    mark_activated("convert-child");
    let tool = tools.get("office_convert").expect("convert");
    let mut context = ToolRunContext::new(
        ToolExecution {
            call_id: ToolCallId::new("c").expect("id"),
            name: "office_convert".to_owned(),
            arguments: "{}".to_owned(),
            agent_id: AgentId::new("convert-child").expect("id"),
        },
        CancellationToken::new(),
    );
    context.workspace = Some(dir.clone());
    context.cwd = Some(dir.clone());
    let result = (tool.execute)(json!({"input": "report.docx", "format": "pdf"}), context)
        .await
        .expect("convert");
    assert!(!result.is_error, "{:?}", result.error);
    let file = result
        .value
        .as_ref()
        .and_then(|value| match value {
            girder_core::ToolValue::Json(json) => json.get("file").and_then(|file| file.as_str()),
            _ => None,
        })
        .expect("file");
    assert!(Path::new(file).is_file(), "{file}");
    let canonical = std::fs::canonicalize(dir.join("report.docx")).expect("canonical");
    let expected = canonical.to_string_lossy().replace('\\', "/");
    assert_eq!(
        result.meta.as_ref().and_then(|meta| meta.get("path")),
        Some(&json!(expected)),
        "{:?}",
        result.meta
    );
    assert_eq!(
        result.meta.as_ref().and_then(|meta| meta.get("file")),
        Some(&json!(file)),
        "{:?}",
        result.meta
    );
    office_kit::release_session("convert-root");
    assert!(!Path::new(file).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_kit_tool_failure_carries_office_unavailable_info() {
    let dir = scratch("tool-no-kit");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    let _guard = KitGuard::missing();
    let tools = ToolRegistry::new();
    tools::register_office_tools(&tools);
    mark_activated("kit-agent");
    let tool = tools.get("office_convert").expect("convert");
    let mut context = ToolRunContext::new(
        ToolExecution {
            call_id: ToolCallId::new("c").expect("id"),
            name: "office_convert".to_owned(),
            arguments: "{}".to_owned(),
            agent_id: AgentId::new("kit-agent").expect("id"),
        },
        CancellationToken::new(),
    );
    context.workspace = Some(dir.clone());
    context.cwd = Some(dir.clone());
    let result = (tool.execute)(json!({"input": "report.docx", "format": "pdf"}), context)
        .await
        .expect("coded");
    assert_eq!(result.error_code(), Some("OFFICE_UNAVAILABLE"));
    assert_eq!(
        result
            .error
            .as_ref()
            .and_then(|error| error.info.as_ref())
            .map(|info| info.name.as_str()),
        Some("OfficeToolError")
    );
    assert!(result.meta.is_none(), "{:?}", result.meta);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dispatch_uses_the_current_route_image_capability() {
    let tools = ToolRegistry::new();
    tools::register_office_tools(&tools);
    mark_activated("route-agent");
    let mut routes = girder_core::RouteRegistry::new();
    routes
        .register(
            girder_core::Route::new("deepseek", "deepseek")
                .with_model(girder_core::ModelInfo::text("vision", 1_000, 100).with_images())
                .with_model(girder_core::ModelInfo::text("plain", 1_000, 100)),
        )
        .expect("route");
    let mut ctx = LoopContext::new(
        Arc::new(SilentProvider),
        Arc::new(tools) as Arc<dyn ToolRegistryView>,
        Arc::new(MemorySession::new()),
        Arc::new(EventBus::new()),
        "plain",
        AgentId::new("route-agent").expect("id"),
    );
    ctx.provider_name = Some("deepseek".to_owned());
    ctx.routes = Some(Arc::new(routes));
    ctx.accepts_images = true;
    let refused = girder_core::dispatch(
        &ctx,
        ToolExecution {
            call_id: ToolCallId::new("c-plain").expect("id"),
            name: "office_render".to_owned(),
            arguments: json!({"input": "report.docx"}).to_string(),
            agent_id: AgentId::new("route-agent").expect("id"),
        },
        CancellationToken::new(),
    )
    .await
    .expect("dispatch");
    assert_eq!(
        refused.error_code(),
        Some("MODEL_DOES_NOT_SUPPORT_IMAGES"),
        "{:?}",
        refused.error
    );

    ctx.model = "vision".to_owned();
    ctx.accepts_images = false;
    let allowed = girder_core::dispatch(
        &ctx,
        ToolExecution {
            call_id: ToolCallId::new("c-vision").expect("id"),
            name: "office_render".to_owned(),
            arguments: json!({"input": "missing.docx"}).to_string(),
            agent_id: AgentId::new("route-agent").expect("id"),
        },
        CancellationToken::new(),
    )
    .await
    .expect("dispatch");
    assert_ne!(
        allowed.error_code(),
        Some("MODEL_DOES_NOT_SUPPORT_IMAGES"),
        "{:?}",
        allowed.error
    );
    assert_ne!(allowed.error_code(), Some("TOOL_CONTEXT_UNAVAILABLE"));
}

#[tokio::test]
async fn unknown_route_refuses_office_render() {
    let tools = ToolRegistry::new();
    tools::register_office_tools(&tools);
    mark_activated("unknown-route-agent");
    let mut ctx = LoopContext::new(
        Arc::new(SilentProvider),
        Arc::new(tools) as Arc<dyn ToolRegistryView>,
        Arc::new(MemorySession::new()),
        Arc::new(EventBus::new()),
        "missing-model",
        AgentId::new("unknown-route-agent").expect("id"),
    );
    ctx.provider_name = Some("deepseek".to_owned());
    ctx.routes = Some(Arc::new(girder_core::RouteRegistry::new()));
    ctx.accepts_images = true;
    let result = girder_core::dispatch(
        &ctx,
        ToolExecution {
            call_id: ToolCallId::new("c-unknown").expect("id"),
            name: "office_render".to_owned(),
            arguments: json!({"input": "report.docx"}).to_string(),
            agent_id: AgentId::new("unknown-route-agent").expect("id"),
        },
        CancellationToken::new(),
    )
    .await
    .expect("dispatch");
    assert_eq!(result.error_code(), Some("TOOL_CONTEXT_UNAVAILABLE"));
}

#[test]
fn agent_dispose_clears_office_activation() {
    let bus = EventBus::new();
    office_kit::bind_output_lifetime(&bus);
    mark_activated("dispose-agent");
    assert!(tools::is_activated("dispose-agent"));
    bus.emit::<girder_core::core::agent_loop::AgentDisposed>(
        girder_core::core::agent_loop::AgentDisposedArgs {
            session_id: "dispose-agent".to_owned(),
            agent_id: "dispose-agent".to_owned(),
        },
    );
    assert!(!tools::is_activated("dispose-agent"));
}

#[tokio::test]
async fn office_recalculate_success_attaches_path_and_file_meta() {
    require_node();
    let dir = scratch("recalc-ok");
    std::fs::write(dir.join("book.xlsx"), "xlsx").expect("source");
    let kit = write_fake_kit(&dir);
    let _guard = KitGuard::install(&kit);
    let tools = ToolRegistry::new();
    tools::register_office_tools(&tools);
    mark_activated("recalc-agent");
    let tool = tools.get("office_recalculate").expect("recalculate");
    let mut context = ToolRunContext::new(
        ToolExecution {
            call_id: ToolCallId::new("c").expect("id"),
            name: "office_recalculate".to_owned(),
            arguments: "{}".to_owned(),
            agent_id: AgentId::new("recalc-agent").expect("id"),
        },
        CancellationToken::new(),
    );
    context.workspace = Some(dir.clone());
    context.cwd = Some(dir.clone());
    let result = (tool.execute)(json!({"input": "book.xlsx", "format": "xlsx"}), context)
        .await
        .expect("recalculate");
    assert!(!result.is_error, "{:?}", result.error);
    let canonical = std::fs::canonicalize(dir.join("book.xlsx")).expect("canonical");
    let expected = canonical.to_string_lossy().replace('\\', "/");
    let file = result
        .value
        .as_ref()
        .and_then(|value| match value {
            girder_core::ToolValue::Json(json) => json.get("file").and_then(|file| file.as_str()),
            _ => None,
        })
        .expect("file");
    assert_eq!(
        result.meta,
        Some(json!({ "path": expected, "file": file })),
        "{:?}",
        result.meta
    );
    office_kit::release_session("recalc-agent");
    let _ = std::fs::remove_dir_all(&dir);
}

struct OfficeCaller {
    emitted: std::sync::atomic::AtomicBool,
    name: &'static str,
    arguments: String,
}

impl girder_core::LlmProvider for OfficeCaller {
    fn stream(
        &self,
        _request: girder_core::LlmRequest,
        _cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<girder_core::ChunkStream, girder_core::LlmError>> {
        let first = !self.emitted.swap(true, std::sync::atomic::Ordering::SeqCst);
        let name = self.name.to_owned();
        let arguments = self.arguments.clone();
        Box::pin(async move {
            let mut chunks = vec![girder_core::StreamChunk::BlockStart {
                index: 0,
                block_type: if first { "tool_use" } else { "text" }.to_owned(),
            }];
            if first {
                chunks.push(girder_core::StreamChunk::ToolCallDelta {
                    index: 0,
                    id: ToolCallId::new("c-office").expect("id"),
                    name: Some(name.clone()),
                    arguments_delta: arguments.clone(),
                });
                chunks.push(girder_core::StreamChunk::BlockEnd {
                    index: 0,
                    block: ContentBlock::ToolCall {
                        id: ToolCallId::new("c-office").expect("id"),
                        name,
                        arguments,
                    },
                });
                chunks.push(girder_core::StreamChunk::Finish {
                    reason: girder_core::FinishReason::ToolCalls,
                });
            } else {
                chunks.push(girder_core::StreamChunk::TextDelta {
                    index: 0,
                    text: "done".to_owned(),
                });
                chunks.push(girder_core::StreamChunk::BlockEnd {
                    index: 0,
                    block: ContentBlock::Text {
                        text: "done".to_owned(),
                    },
                });
                chunks.push(girder_core::StreamChunk::Finish {
                    reason: girder_core::FinishReason::Stop,
                });
            }
            Ok(Box::pin(futures::stream::iter(chunks)) as girder_core::ChunkStream)
        })
    }
}

async fn persist_office_call(
    dir: &Path,
    agent: &str,
    name: &'static str,
    arguments: serde_json::Value,
    images: bool,
) -> (Vec<girder_core::SessionEvent>, serde_json::Value) {
    let tools = ToolRegistry::new();
    if images {
        let store = Arc::new(AttachmentFileStore::open(dir.join("attachments")).expect("store"));
        register_office_tools_with_images(&tools, Some(store));
    } else {
        tools::register_office_tools(&tools);
    }
    mark_activated(agent);
    let session = Arc::new(MemorySession::new());
    let mut context = LoopContext::new(
        Arc::new(OfficeCaller {
            emitted: std::sync::atomic::AtomicBool::new(false),
            name,
            arguments: arguments.to_string(),
        }),
        Arc::new(tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn girder_core::Session>,
        Arc::new(EventBus::new()),
        "m",
        AgentId::new(agent).expect("id"),
    );
    context.accepts_images = true;
    context.working_directory = Some(Arc::new(tokio::sync::Mutex::new(
        girder_core::shell::working_dir::WorkingDirectory::new(dir.to_string_lossy().into_owned())
            .expect("cwd"),
    )));
    let mut stream = std::pin::pin!(girder_core::run(
        Arc::new(context),
        "go",
        CancellationToken::new(),
    ));
    while let Some(step) = futures::StreamExt::next(&mut stream).await {
        step.expect("loop step");
    }
    let events = girder_core::Session::replay(session.as_ref())
        .await
        .expect("replay");
    let logged = events
        .iter()
        .find(|event| matches!(event, girder_core::SessionEvent::ToolResult { .. }))
        .cloned()
        .expect("tool/result");
    let wire = girder_core::api::remote::session_wire_record(&logged, 1).expect("wire");
    (events, wire)
}

#[tokio::test]
async fn office_convert_success_persists_and_projects_meta() {
    require_node();
    let dir = scratch("convert-meta");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    let kit = write_fake_kit(&dir);
    let _guard = KitGuard::install(&kit);
    let (events, wire) = persist_office_call(
        &dir,
        "convert-meta-agent",
        "office_convert",
        json!({"input": "report.docx", "format": "pdf"}),
        false,
    )
    .await;
    let meta = events.iter().find_map(|event| match event {
        girder_core::SessionEvent::ToolResult { meta, is_error, .. } => {
            assert!(!is_error, "{event:?}");
            meta.clone()
        }
        _ => None,
    });
    let canonical = std::fs::canonicalize(dir.join("report.docx")).expect("canonical");
    let expected = canonical.to_string_lossy().replace('\\', "/");
    let meta = meta.expect("persisted meta");
    assert_eq!(meta.get("path"), Some(&json!(expected)), "{meta}");
    let file = meta
        .get("file")
        .and_then(|file| file.as_str())
        .expect("file");
    assert!(Path::new(file).is_absolute(), "{file}");
    assert_eq!(wire["event"]["data"]["meta"], meta);
    let model = events.iter().find_map(|event| match event {
        girder_core::SessionEvent::ToolResult { content, .. } => Some(content.clone()),
        _ => None,
    });
    let model = format!("{model:?}");
    assert!(!model.contains("\"meta\""), "{model}");
    office_kit::release_session("convert-meta-agent");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn office_render_success_persists_and_projects_meta() {
    require_node();
    let dir = scratch("render-meta");
    std::fs::write(dir.join("report.docx"), "docx").expect("source");
    let kit = write_fake_kit(&dir);
    let _guard = KitGuard::install(&kit);
    let (events, wire) = persist_office_call(
        &dir,
        "render-meta-agent",
        "office_render",
        json!({"input": "report.docx"}),
        true,
    )
    .await;
    let meta = events.iter().find_map(|event| match event {
        girder_core::SessionEvent::ToolResult { meta, is_error, .. } => {
            assert!(!is_error, "{event:?}");
            meta.clone()
        }
        _ => None,
    });
    let canonical = std::fs::canonicalize(dir.join("report.docx")).expect("canonical");
    let expected = canonical.to_string_lossy().replace('\\', "/");
    assert_eq!(meta, Some(json!({ "path": expected })), "{meta:?}");
    assert_eq!(wire["event"]["data"]["meta"]["path"], json!(expected));
    office_kit::release_session("render-meta-agent");
    let _ = std::fs::remove_dir_all(&dir);
}

struct SilentProvider;

impl girder_core::LlmProvider for SilentProvider {
    fn stream(
        &self,
        _request: girder_core::LlmRequest,
        _cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<girder_core::ChunkStream, girder_core::LlmError>> {
        Box::pin(async { Err(girder_core::LlmError::Provider("unused".to_owned())) })
    }
}

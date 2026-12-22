//! Core primitives for the Girder harness.
//!
//! Girder is a Rust rewrite of `DeepSeek Harness`. Upstream is built on Cordis, where "everything
//! is a plugin": each capability is contributed by a plugin, and plugins reach each other by
//! resolving *services* from a shared context rather than by importing implementations.
//!
//! [`ServiceKey`] and [`Registry`] replace Cordis' dynamic context lookup with a typed key over a
//! type-erased table. [`Scope`] records every contribution and disposes them in reverse
//! registration order. The rest of this crate is the harness built on those primitives: the agent
//! loop, sessions, tools, providers, and the Remote methods a client calls.
//!
//! # Example
//!
//! ```
//! use std::sync::Arc;
//!
//! use girder_core::{Registry, ServiceKey};
//!
//! trait Greeter: Send + Sync {
//!     fn greet(&self) -> String;
//! }
//!
//! struct GreeterKey;
//!
//! impl ServiceKey for GreeterKey {
//!     type Service = dyn Greeter;
//!     const ID: &'static str = "greeter";
//! }
//!
//! struct English;
//!
//! impl Greeter for English {
//!     fn greet(&self) -> String {
//!         "hello".to_owned()
//!     }
//! }
//!
//! let registry = Registry::new();
//! let ctx = registry.context("greeter-plugin");
//! ctx.register::<GreeterKey>(Arc::new(English)).unwrap();
//!
//! let greeter = registry.get::<GreeterKey>().unwrap();
//! assert_eq!(greeter.greet(), "hello");
//! ```

// The derive emits `::girder_core::…`, which cannot resolve inside `girder-core` itself. This alias
// lets generated code compile here as well as downstream; it is the supported way to name a crate
// from within itself.
extern crate self as girder_core;

pub mod api;
pub mod attachment;
pub mod boot;
pub mod bridge;
pub mod browser_use;
pub mod code_runtime;
pub mod compaction;
pub mod connector;
pub mod connector_oauth;
pub mod context;
pub mod core;
pub mod credentials;
pub mod deliverables;
pub mod document;
pub mod e2b;
pub mod extensions;
pub mod feedback;
pub mod fs;
pub mod goal;
pub mod guard;
pub mod headless;
pub mod host;
pub mod identity;
pub mod interaction;
pub mod jobs;
pub mod llm;
pub mod lsp;
pub mod mcp;
pub mod preset;
pub mod ptc;
pub mod sandbox;
pub mod schedule;
pub mod session;
pub mod settings;
pub mod shell;
pub mod skill;
pub mod spill;
pub mod ssh;
pub mod storage;
pub mod subagent;
pub mod team;
pub mod terminal;
pub mod todo;
pub mod typert;
pub mod util;
pub mod web;
pub mod workflow;
pub mod workspace;

pub use boot::install::{
    InstallFailureKind, ParsedSpec, SpecKind, is_registry_package_name, parse_install_spec,
    pinned_git_origin,
};

pub use credentials::account::{
    CredentialSource, MemoryCredentialSource, register_credential_methods,
};
pub use credentials::authorization::Service as AuthorizationService;
pub use credentials::local::{LocalCredentialSource, mask_credential};
pub use host::open_in_app::{
    HostFacts as OpenInAppHostFacts, LaunchOutcome as OpenInAppLaunchOutcome, OpenInAppIcon,
    OpenInAppLaunch, OpenInAppService, ResolvedApp as OpenInAppResolvedApp,
    launched_through_ssh as open_in_app_launched_through_ssh, scrubbed_launch_env,
};
pub use host::webserver::{
    BindAddress, bind_url_host, is_loopback_host, is_wildcard_host, listen_endpoint,
    normalize_bind_address, parse_bind_address,
};
pub use schedule::reminder::{Admission as ScheduleAdmission, render as render_schedule_reminder};

pub use api::access_follow::{
    AccessSnapshot, Capability, CapabilityGraph, WhenAllowedHandle, when_allowed,
};
pub use api::config::WorkspaceRegistry;
pub use api::inbox::{Inbox, InboxError, Splice, Target as InboxTarget, replay as replay_inbox};
pub use api::method_surface::{
    Discrepancy as SurfaceDiscrepancy, Surface as MethodSurface, declared as declared_surface,
    reconcile as reconcile_surface, registration_of as surface_registration_of,
};
pub use api::product_analytics_rpc::{
    ProductAnalyticsService, ProductEvent, register_product_analytics_methods,
};
pub use api::remote::{
    BinaryRemoteMethod, BinaryRemoteResult, DirectoryCatalog, RemoteAttachment,
    RemoteAttachmentSegment, RemoteCall, RemoteError, RemoteMethod, RemoteRegistry,
    RemoteStreamMethod, SessionAddress, SessionCatalog, SessionCreateRequest, SessionCreateValue,
    SessionEventsPage, SessionHeaderMeta, SessionHistoryRecord, SessionListValue,
    SessionPageRequest, SessionPromptRequest, SessionPromptValue, SessionRecord, SessionSummary,
    StreamOpen, StreamYield, bind_session_places, bind_session_places_with_bus,
    bind_session_places_with_bus_and_archive, call_cancel, declared_gaps, default_registry,
    register_attachment_method, register_command_methods, register_job_methods,
    register_model_catalog, register_projection_methods, register_select_model,
    register_session_methods, register_workspace_methods, registered_method_names,
    registry_with_routes, registry_with_runtime, with_call_cancel,
};
pub use api::remote_access::{
    CallRequest as AccessCallRequest, MethodAccessResolver, NO_ALLOW, RESOURCE_INVALID,
    Refused as AccessRefused, Resolved, ResolvedResource, ResourceIds, all_allowed, declaration,
    kinds_of, reader, resolve_event_resources,
};
pub use api::remote_connection_rpc::{
    PairingDecision, PairingDecisionResult, PairingStatus, PairingTicket, PendingPairingRequest,
    RemoteAvailability, RemoteConnectionConfig, RemoteConnectionService, RemoteLoginState,
    register_remote_connection_methods,
};
pub use api::remote_follow::{
    DirectoryPolicy, RemoteAccessSnapshot, register_remote_access_follow,
    register_remote_access_follow_with, snapshot_for_directory,
};
pub use api::remote_service::{
    Endpoint, Handler as RemoteHandler, RemoteService, endpoint_names, register_remote_service,
};
pub use api::remotes::{
    ABANDONED_INVOCATION, AGENT_FIELD, AllowlistError, Delivery as ForwardDelivery,
    Dispatch as QueueEvent, Dispatch, EventQueue, FORWARDED_EVENTS, ForwardError, ForwardedEvent,
    Frame, GLOBAL_RESOURCE_KIND, Outcome, ProjectedRequest, Push, Resource, SESSION_RESOURCE_KIND,
    SIGNAL_FIELD, SourceEnd, UNEXPECTED_SOURCE_END, WaterfallSlot, WaterfallTicket,
    forward_waterfall, forwarded_event, forwarded_event_names, is_forwardable, project_request,
    resources_of, source_end_reason, validate_allowlist, validate_args,
};
/// The session Remote surface, namespaced because its wire types share names with the
/// service-side request types in `remote`.
pub use api::session as session_api;
pub use api::tool_results_rpc::{ToolResultsStore, register_tool_results_methods};
pub use attachment::rpc::register_file_uploads_method;
pub use attachment::{
    ACCEPTED_IMAGE_TYPES, AttachmentError, AttachmentStore,
    DEFAULT_CAPACITY as ATTACHMENT_CAPACITY, DEFAULT_MAX_IMAGE_DIMENSION, DEFAULT_MAX_IMAGE_PIXELS,
    DEFAULT_NORMALIZED_MAX_BYTES, DEFAULT_NORMALIZED_MAX_DIMENSION, DEFAULT_NORMALIZED_MAX_PIXELS,
    DEFAULT_REQUEST_LONG_EDGE, DecodedImage, EncodedImage, FileStore as AttachmentFileStore,
    ImageRef, ImageShelf, Limits as AttachmentLimits, MemoryStore, NormalizationPolicy,
    NormalizeError, NormalizedImage, PromptReceiptGuard, StagedAttachment, StagedUploadRegistry,
    StoredFileRef, StoredImageMeta, admit_batch, admit_image, decode_base64_canonical,
    detect_media_type, encode_base64, image_dimensions, initial_dimensions, long_edge_dimensions,
    normalize_image, normalize_image_dimensions, request_image_dimensions,
    storage_key as attachment_storage_key, store_batch,
};
pub use boot::plugin_entries::{
    PluginInstallLog, PluginInstallState, PluginManagerChanged, PluginOperation, PluginUpdateState,
};
pub use boot::plugin_hot::{HotPlugin, PluginHotRegistry};
pub use boot::plugin_market_rpc::PluginMarketChanged;
pub use boot::{
    BootConfig, BootError, BootReport, Booted, DEFAULT_ENDPOINT, DEFAULT_MODEL,
    Outcome as BootOutcome, boot,
};
pub use browser_use::{
    BrowserUseError, BrowserUseKey, BrowserUseProviderName, BrowserUseRegistry,
    Registration as BrowserUseRegistration,
};
pub use code_runtime::{
    AbortSignal, CodeBindingErrorClass, CodeBindingFunction, CodeBindingNamespace, CodeJsonValue,
    CodeRunFailure, CodeRunFailureKind, CodeRunRequest, CodeRunResult, CodeRuntime,
    CodeRuntimeError, WorkerThreadCodeRuntime, WorkerThreadConfig, binding_fn,
};
pub use compaction::hook::{CompactionPolicy, Plan as CompactionPlan, history_cost, message_cost};
pub use compaction::summary::{
    Segment as CompactionSegment, render as render_compaction,
    summarize as summarize_for_compaction,
};
pub use compaction::{
    CHECKPOINT_PREAMBLE, COMPACTION_INSTRUCTION, CompactionError, CompactionOutcome,
    CompactionRequest, CompactionTrigger, PairingBalance, SUMMARY_CLOSE_TAG, SUMMARY_OPEN_TAG,
    Selection, SummaryError, SurfaceEntry, balances, checkpoint_message, extract_summary,
    is_checkpoint, needs_compaction, pairing_balanced_at, select as select_compaction,
    summary_request, transcript_for_summary,
};
pub use connector_oauth::{OAUTH_CONNECTORS, OAuthClientConfig, OAuthRegistry};
pub use context::budget::{
    Budget as ContextBudget, Decision as BudgetDecision, Usage as ContextUsage,
    check as check_context_budget,
};
pub use context::context::{
    ErrorCode as ReferenceErrorCode, Limits as ReferenceLimits, ParsedText, ReferenceError,
    decode_uri, encode_uri, format_mention, normalize_references, parse_text,
    project as project_references, rank_candidates, reference_budget, render_omissions,
    render_reference_prompt, retain as retain_references, stringify_tag_safe_json,
    truncate_with_notice, validate_limits,
};
pub use context::instructions::{
    DEFAULT_MAX_BYTES_PER_FILE, DEFAULT_MAX_TOTAL_BYTES, HARNESS_GLOBAL_DIRECTORY,
    INSTRUCTION_FILE_NAME, InstructionFile, InstructionLimits, InstructionState, LoadedInstruction,
    RenderedInstructions, TruncatedInstruction, USER_GLOBAL_DIRECTORY, digest,
    discover as discover_instructions, load as load_instructions, render as render_instructions,
};
pub use core::agent::{
    Agent, AgentHandle, AgentOptions, AgentPhase, AgentSpec, ModelSelection, ModelSelectionState,
    ModelSelectionView, SelectionError, SelectionSource, inbox_changes,
    validate as validate_model_selection,
};
pub use core::agent_default_model::AgentDefaultModel;
pub use core::agent_loop::{
    AgentErrorNotice, AgentErrorPayload, AgentPreStep, AgentPreStepArgs, AgentRequest,
    AgentRequestArgs, AgentRequestConfig, AgentRunStatus, AgentStatusNotice, AgentStatusPayload,
    LiveParents, LoopContext, LoopError, LoopStep, PreStepDecision, PromptPolicy, dispatch, run,
};
pub use core::agent_scope::{
    Binding as ScopeBinding, ConsumedWork, EndedTurn, Event as ConsumedWorkEvent, ScopeError,
    ScopeGraph, ScopeKey as ScopeGraphKey, SpliceOutcome, accounts_for_claim, fold_consumed_work,
};
pub use core::ask::{
    ApprovalOutcome, TOOL_ABORTED, TOOL_ABORTED_BEFORE_DISPATCH, aborted_outcome,
    aborted_outcome_advising, to_tool_result,
};
pub use core::container::{
    AgentRuntimeKey, CordisHost, EventBusKey, RemoteConnectionKey, RemoteKey, SessionCatalogKey,
    SettingsSchemasKey, SettingsStoreKey, SystemPromptKey,
};
pub use core::events::{
    Bail, Chain, DispatchError, Event, EventBus, Layer, ListenerId, ListenerScope, Next,
    ObservedEvent, Order, Parallel, ScopeKey, Serial, Terminal, Waterfall, agent_scope,
    child_scope,
};
pub use core::fiber::{Disposer, Fiber, FiberError, FiberState, PluginBody, PluginSpec};
pub use core::initiator::{current_initiator, require_initiator, with_initiator};
pub use core::observation::{
    Conflict as ObservationConflict, EditError, Observation, Session as ObservationSession,
    Version as FileVersion, replace_exactly_once, replace_lines, version_of,
};
pub use core::present_tool::{present_tool, present_tool_with_max_files, session_deliverables};
pub use core::presentation::{CallKind, CallView, ResultView};
pub use core::registry::{Label, Registry, RegistryContext, RegistryError};
pub use core::runtime::{
    AgentRuntime, RuntimeConfig, RuntimeError, SessionActivity, SessionAdded, SessionAgentError,
    SessionRemoved, SessionStatus,
};
pub use core::scope::{BoxDisposer, BoxFut, Scope};
pub use core::service::ServiceKey;
pub use core::surface::{
    EncodedSeq, OpenTurnCloseCause, SeqRangeError, SurfaceEnvelope, SurfaceError, SurfaceFold,
    SurfaceOp, SurfaceReplacement, SyntheticToolResult, TOOL_NOT_STARTED, TOOL_OUTCOME_UNKNOWN,
    ToolCallRecovery, decode_seq_ranges, derive_event_message, encode_seq_ranges, fold_surface,
    interrupted_turn_closers, interrupted_turn_closers_over_events, is_append_surface_event,
    is_replacement_surface_event, is_surface_eligible_type, needs_message_projection,
    open_step_closers, open_turn_closers, open_turn_closers_over_events, tool_result_content,
    validate_surface_metadata,
};
pub use core::system_prompt::{
    AssembledContext as PromptAssembledContext, AssembledSection as PromptAssembledSection,
    CommittedSections as PromptCommittedSections,
    ContextSnapshotSection as PromptContextSnapshotSection, ContextSpec as PromptContextSpec,
    Parts as PromptParts, PromptError, PromptPresentation, Registry as PromptRegistry,
    ScopedRegistry as ScopedPromptRegistry, SectionSpec as PromptSectionSpec,
    assemble as assemble_prompt, context_order as prompt_context_order, contribute_dev_context,
    contribute_mounted, contribute_persona, join_context_sections,
    section_order as prompt_section_order,
};
pub use core::tool_result_pruning::{
    Presentation, apply as apply_pruning, decide as decide_pruning,
};
pub use core::tools::{
    NestedToolDispatch, PostExecuteArgs, PostToolDecision, PreToolDecision, RUN_CODE_NAME,
    ResolvedToolSet, TOOL_ORDER_REST, ToolBody, ToolDefinition, ToolError, ToolExecute,
    ToolExecution, ToolExecutorKind, ToolFailureInfo, ToolPostExecute, ToolPreExecute,
    ToolPtcDispatchLog, ToolRegistry, ToolRegistryError, ToolRegistryView, ToolRestriction,
    ToolResult, ToolResultError, ToolRunContext, ToolValue, ToolsKey,
};
pub use credentials::account::{ModelSignInRequired, SessionExpired};
pub use credentials::permission_presets_rpc::PermissionPresetsCatalogChanged;
pub use credentials::permissions::{
    Approval, Catalogue as PermissionCatalogue, Entry as PermissionEntry, Knobs, PermissionError,
    Preset, State as PermissionState,
};
pub use credentials::{
    CredentialError, CredentialRef, Info as CredentialInfo, Record as CredentialRecord,
    Store as CredentialStore, valid_environment,
};
pub use deliverables::deliverable::{Deliverable, Kind as DeliverableKind, Set as DeliverableSet};
pub use deliverables::{
    LiveWorkspaceChanges, commit_if_success as commit_present_delivery, mount_workspace_changes,
};
pub use e2b::host::{
    current_world as e2b_current_world, dispose_installed as e2b_dispose_installed,
    execution_cwd as e2b_execution_cwd, install_from_cli as e2b_install_from_cli,
    overlay_tools as e2b_overlay_tools, selected_from_env as e2b_selected,
};
pub use e2b::{Config as E2BConfig, E2BError, E2BFileSystem, E2BMount, Runtime as E2BRuntime};
pub use extensions::plugin_events_rpc::{PluginEventsHub, register_plugin_events_methods};
pub use extensions::registry_probe_rpc::{
    PluginRegistryProbe, register_plugin_registry_probe_methods,
};
pub use extensions::{
    CordisDynamicPackage, CordisDynamicRetract, CordisInspectQuery, CordisInspectQueryResolved,
    CordisRequestRun, CordisRequestRunResolved,
};
pub use fs::file_tools::{MAX_READ_BYTES, edit_tool, patch_tool, read_tool, write_tool};
pub use fs::file_watch::{
    Change as FileChange, ChangeKind as FileChangeKind, PollingWatcher, snapshot as watch_snapshot,
    stamp as watch_stamp,
};
pub use fs::patch::{
    Applied as PatchApplied, Failure as PatchFailure, Hunk as PatchHunk,
    Operation as PatchOperation, ParseError as PatchParseError, Reason as PatchFailureReason,
    apply as apply_patch, parse as parse_patch,
};
pub use fs::search_tools::{DEFAULT_LIMIT as SEARCH_DEFAULT_LIMIT, glob_tool, grep_tool};
pub use fs::search_view::{
    FileMatches, GLOB_MAX_RESULTS, GREP_MAX_LINE_BYTES, GREP_MAX_MATCHES, GlobSample, GrepMatch,
    LineMatch, SEARCH_META_MAX_BYTES, SearchMeta, format_glob_output, format_grep_matches,
    format_grep_output, format_retained_grep, glob_search_meta, grep_search_meta,
    group_matches_by_file, preview_line, render_glob_paths, retain_glob_paths, retain_grep_matches,
    sample_across_top_level, to_workdir_relative,
};
pub use fs::str_replace_editor::{
    EditFailure as ReplaceFailure, Replacement, apply as apply_replacements,
};
pub use fs::{
    FileSystem, FsDirEntry, FsError, FsInfo, FsTarget, FsTargetKey, FsType, FsVersion,
    LocalFileSystem, read_file as read_file_via_fs, target_at,
};
pub use girder_macros::{Typert, remote};
pub use goal::rpc::{
    GoalStore, METHODS as GOAL_METHODS, MemoryGoalStore, STARTS_ROUNDS, UnavailableGoalStore,
    register_goal_methods,
};
pub use goal::tool::{
    DEFAULT_BLOCKED_AFTER_CONSECUTIVE_ROUNDS, create_goal_tool, get_goal_tool, register_goal_tools,
    update_goal_tool,
};
pub use goal::{
    Activation, BlockReason, DEFAULT_MAX_GOAL_ROUNDS, Goal, GoalError, GoalId, GoalRef, GoalState,
    Phase, check_reference as check_goal_reference,
};
pub use guard::access::{
    Access, AllowList, Decision as AccessDecision, Declaration, DenyAll, Policy, ReadOnly,
    Request as AccessRequest, Resource as AccessResource,
};
pub use host::rpc::{Opener, SystemOpener, UnavailableOpener, application_launch_plan};
pub use identity::{
    ANONYMOUS_USER_ID_FILE_NAME, get_or_create_anonymous_user_id, get_or_create_from_environment,
};
pub use interaction::action_cards_rpc::{
    ActionCards, register_action_card_methods, register_action_card_methods_with,
};
pub use interaction::approval::{
    ApprovalError, ApprovalRequestBody, ApprovalRequestEvent, Approver,
    DEFAULT_TIMEOUT as DEFAULT_APPROVAL_TIMEOUT, DecidedBy, Decision, EventBusApprover,
    Record as ApprovalRecord, Request as ApprovalRequest, Scripted as ScriptedApprover,
    StdinApprover, Unavailable as UnavailableApprover, complete_approval,
};
pub use interaction::approval_rules::{
    Action as ApprovalAction, Decision as ApprovalDecision, Rule as ApprovalRule,
    Rules as ApprovalRules,
};
pub use interaction::commands::{
    Arguments as CommandArguments, CommandError, CommandId, CommandResult,
    Definition as CommandDefinition, DefinitionId as CommandDefinitionId,
    Handler as CommandHandler, Input as CommandInput, Registry as CommandRegistry,
};
pub use interaction::questions::{
    Answer, AnsweredBy, DEFAULT_TIMEOUT as DEFAULT_QUESTION_TIMEOUT, Option_ as QuestionOption,
    Question, QuestionError, Reply as QuestionReply, Responder, Scripted as ScriptedResponder,
    Shape as QuestionShape, Unavailable as UnavailableResponder,
};
pub use interaction::questions_rpc::{
    MemoryQuestionStore, QuestionQueue, QuestionStore,
    UNSERVED_METHODS as UNSERVED_QUESTION_METHODS, UnavailableQuestionStore, UserQuestionRequest,
    ask_user_question_tool, ask_user_question_tool_with_bus, complete_user_question,
    register_question_answers, register_question_methods, wait_user_question,
};
pub use jobs::job_follow_rpc::register_job_follow;
pub use jobs::job_tools::{job_kill_tool, job_list_tool, job_output_tool, register_job_tools};
pub use jobs::{
    Channel as JobChannel, Job, JobChunk, JobError, JobId, JobProducer, JobRegistry,
    JobRegistryHandle, Outcome as JobOutcome, OutputRing, Status as JobStatus, spawn_job,
};
pub use llm::block_assembler::{Assembler as BlockAssembler, AssemblyError};
pub use llm::deepseek::{
    DeepSeekConfig, DeepSeekProvider, ImageUploadPlan, SseEvent, SseParser, Translator,
    UploadDecision, provider_from_env, provider_from_lookup,
};
pub use llm::image_block::{
    ImageError, ImagePayload, MAX_BYTES as MAX_IMAGE_BYTES, SUPPORTED_TYPES as IMAGE_TYPES,
    decode as decode_image, encode as encode_image, sniff_type as sniff_image_type,
};
pub use llm::image_tokens::{
    Dimensions as ImageDimensions, ImageRequestPrice, MAX_IMAGE_TOKENS, MIN_PIXELS, PATCH_SIZE,
    image_tokens, price_request_image, request_dimensions,
};
pub use llm::openai::{
    DEFAULT_BASE_URL as OPENAI_DEFAULT_BASE_URL, OpenAiConfig, OpenAiProvider,
    SseParser as OpenAiSseParser, Translator as OpenAiTranslator,
    provider_from_env as provider_from_environment,
    provider_from_lookup as provider_from_environment_lookup,
};
pub use llm::providers::{
    Modality, ModelInfo, MountedProvider, ProviderRoute, Providers, Route, RouteError,
    RouteRegistry, deepseek_route, deepseek_route_with_models, fits as model_fits, window_of,
};
pub use llm::remote::ModelsUpdated;
pub use llm::remote::{LlmRuntimeKey, register_llm_remote};
pub use llm::retry::{Backoff, FailureCode, RetryError, RetryMode, RetryPolicy, run_with_retry};
pub use llm::retrying_provider::RetryingProvider;
pub use llm::stream_blocks::{StreamObserver, assemble_message};
pub use llm::stream_method::{StreamError, StreamHandle, StreamMethod, Streams};
pub use llm::stream_stall::{
    Detector as StallDetector, Health as StreamHealth, Policy as StallPolicy,
};
pub use llm::token_meter::{
    Price, cost as token_cost, estimate_blocks, estimate_message, estimate_text, price_for,
};
pub use llm::{
    AssembleError, AssistantMessage, ChunkStream, ContentBlock, FinishReason, ImageContentRef,
    ImageOriginalDimensions, LlmError, LlmKey, LlmProvider, LlmRequest, Message, Role, StreamChunk,
    TokenUsage, ToolSchema, ToolUpdate,
};
pub use lsp::stdio::{
    commands_present as lsp_commands_present, discover_registry as discover_lsp_registry,
};
pub use lsp::tool::{character_to_utf16_column, lsp_tool, utf16_column_to_character};
pub use lsp::{
    Answer as LspAnswer, Location as LspLocation, LspError, Operation as LspOperation,
    Position as LspPosition, Provider as LspProvider, Range as LspRange, Registry as LspRegistry,
    Request as LspRequest, Static as StaticLsp, utf16_column_to_byte,
};
pub use mcp::client::{
    IdAllocator, McpError as McpProtocolError, McpResponse, McpTool as McpProtocolTool,
    NAMESPACE_SEPARATOR, PROTOCOL_VERSION, RpcError, ServerConfig, call_tool_request,
    initialize_request, list_tools_request, parse_response, parse_tools, qualified_name,
    split_qualified_name, validate_server_name,
};
pub use mcp::config::{
    ConfigError as McpConfigError, McpOAuthConfig, McpTransportConfig,
    ServerConfig as McpServerConfig, StartedServer as StartedMcpServer, grant_access_token,
    http_headers_with_grant, parse_config as parse_mcp_config, start_all as start_mcp_servers,
};
pub use mcp::http::Http as McpHttp;
pub use mcp::stdio::{FrameBuffer, StdioConfig, decode_frames, encode_frame};
pub use mcp::subprocess::Subprocess as McpSubprocess;
pub use mcp::tools::{
    MAX_BRIDGED_TOOLS, on_demand_catalog, register_mcp_load_tools, register_mcp_loader_for,
    register_mcp_resource_tools, register_mcp_tools, render_resource,
};
pub use mcp::{
    CallResult as McpCallResult, Catalogue as McpCatalogue, McpError, Registry as McpRegistry,
    Status as McpStatus, Tool as McpTool, Transport as McpTransport,
};
pub use mcp::{Resource as McpResource, ResourceContent as McpResourceContent};
pub use ptc::policy::{
    Decision as PtcDecision, ExecRequest, Limits as PtcLimits, Policy as PtcPolicy,
};
pub use ptc::pool::{PoolConfig, PoolError, PooledWorker, WorkerPool};
pub use ptc::tools::{
    PtcConfig, create_run_code_tool, register_run_code_tool, require_typescript_runtime,
    reset_ptc_environment,
};
pub use sandbox::path::{Sandbox as PathSandbox, SandboxError, Verdict as SandboxVerdict};
pub use sandbox::policy::{
    ConfineError as SandboxConfineError, ConfinedArgv, ESCALATION_TARGETS, EscalationApproval,
    EscalationApprover, EscalationAsk, EscalationDisplayReason, EscalationError,
    EscalationErrorCode, EscalationOutcome, EscalationRequest, ExecutionPolicy as SandboxPolicy,
    LANDLOCK_LAUNCHER_FAILURE_EXIT, LandlockGrants, PolicyRequest, PolicyResolver,
    Runner as SandboxRunner, SANDBOX_MODES, SandboxRootError, SelectedRunner,
    WINDOWS_ACL_RUNNER_FAILURE_EXIT, approve_escalation, assert_temp_root_outside_workspace,
    bwrap_profile_args, canonical_path as sandbox_canonical_path,
    configured_runner_denial_signatures, confine, denial_signatures, escalation_audit_reason,
    escalation_display_reason, host_temp_root, is_execution_world_path, is_strictly_wider,
    landlock_grants, parse_mode, platform_chain, render_policy_context, runner_failure_rules,
    sandbox_permissions_description, seatbelt_profile_args, select_runner, session_override,
    set_sandbox_mode, static_enforcement, temp_root_inside_workspace, unavailable_message,
    validate_escalation_args, validate_runner_config, wider_modes, workspace_writable_roots,
    writable_roots,
};
pub use schedule::live::{AsyncDeliverer, LiveScheduleStore};
pub use schedule::rpc::{
    MemoryScheduleStore, ScheduleStore, UnavailableScheduleStore, register_schedule_methods,
};
pub use schedule::runner::{
    Deliverer, Delivery, IDLE_WAIT, MAX_WAIT, Pass, Runner, pass as run_schedule_pass,
    wait_for as schedule_wait_for,
};
pub use schedule::{
    CreateError, CronExpression, DeliveryRecord, Firing, Instant as ScheduleInstant,
    MAX_TITLE_CHARS, MIN_INTERVAL, Offset, PendingDelivery, Rule, Schedule, ScheduleError,
    ScheduleId, ScheduleTarget, Scheduler, Tick, TimeOfDay, create as create_schedule, next_fire,
    now_millis, pause as pause_schedule, resume as resume_schedule, run_scheduler,
};
pub use session::backend::{
    Backend as SessionBackend, Capabilities as BackendCapabilities, Choice as BackendChoice,
    Config as SessionBackendConfig, choose as choose_session_backend,
};
pub use session::export::{
    ATTACHMENTS_MISSING_FILENAME, ExportSessionHeader, MissingAttachment, SESSION_FORMAT_VERSION,
    SESSION_LOG_FILENAME, SubagentExportLog, ZipEntry, attachment_ids_in_events, file_entry_path,
    serialize_session_log_jsonl, session_log_zip, session_log_zip_bundle, session_log_zip_filename,
    session_log_zip_with_attachments, zip_entries,
};
pub use session::filter::{
    Filter as SessionFilter, Order as SessionOrder, SessionSummary as FilterSummary,
    apply as apply_session_filter,
};
pub use session::layout::{
    Layout as SessionLayout, LayoutError as SessionLayoutError, SessionFiles,
};
pub use session::lifecycle_rpc::{
    ArchiveError, ArchiveStore, MemoryArchiveStore, UnavailableArchiveStore, retain_visible,
};
pub use session::message::{
    CONTEXT_SUMMARY_MAX_CHARS, ContextForm, ContextSnapshotSection, Message as ChatMessage,
    MessageError, MessageSource, Role as ChatRole, SystemPromptSection, bound_context_summary,
    check_history,
};
pub use session::migration::{
    FormatVersion, Migration, MigrationError, Migrator, detect as detect_format,
    upgrade as upgrade_event, upgrade_in_session,
};
pub use session::migration_chain::{RestoredSession, read_session_artifact};
pub use session::model_tools::{register_list_session_tool, register_session_send_message_tool};
pub use session::otel::{OtelError, export_records as export_otel_records};
pub use session::projection::{
    ModelSelectionProjection, ProjectedSession, Projection, ProjectionError, ProjectionHandle,
    ProjectionRegistry, Seq as ProjectionSeq, TitleProjection, TurnBoundary,
};
pub use session::projection_extra::{
    CacheError, Checkpoint, CheckpointRow, ProjectionCache, Snapshot as ProjectionSnapshot,
    Versioned, VersionedProjection,
};
pub use session::projection_host::{HostError, ProjectionHost, Registry as ProjectionHosts};
pub use session::query::{
    Candidate, CatalogCatalogue, Catalogue as SearchCatalogue, FileCatalogue, Hit,
    Kind as SearchKind, Query as SearchQuery, Results as SearchResults, excerpt as session_excerpt,
    matches as search_matches, query as search_sessions, run as run_query, search_files,
    searchable_text,
};
pub use session::query_rpc::{
    DEFAULT_LIMIT as SESSION_SEARCH_DEFAULT_LIMIT, MAX_TEXT_CHARS as SESSION_SEARCH_MAX_TEXT_CHARS,
    register_session_query_catalog, register_session_query_methods,
};
pub use session::queue_rpc::{
    AgentQueueMap, DECLARED_ACCESS as SESSION_QUEUE_ACCESS, QueueAgentSource, QueueError,
    register_session_queue_methods, register_session_queue_methods_with_uploads,
};
pub use session::retention::{
    ItemRetainer, ItemStrategy, Omitted, RetainedItems, RetainedText, TextRetainer, TextStrategy,
};
pub use session::sqlite_catalog::{
    FtsHit, SessionImportFailure, SessionImportReport, SqliteSessionCatalog,
};
pub use session::state_rpc::{
    LiveTurns, NoLiveTurns, NoPendingInputs, PendingInputs, register_session_state_method,
    register_session_state_method_observing, register_session_state_method_with,
    register_session_state_method_with_attachments,
};
pub use session::stream::{EndReason as StreamEndReason, Frame as SessionFrame, SessionStream};
pub use session::telemetry::{
    Attribute as TelemetryAttribute, Channel as TelemetryChannel, Policy as TelemetryPolicy,
    Record as TelemetryRecord, SessionFacts as TelemetrySessionFacts,
    Severity as TelemetrySeverity, SharingStatus, Verdict as TelemetryVerdict,
    agent_error as telemetry_agent_error, apply_policies as apply_telemetry_policies,
    body_of as telemetry_body, body_texts as telemetry_body_texts, capture as capture_telemetry,
    error_detail, escalate as telemetry_escalate, is_exported as telemetry_is_exported,
    plan_export_batches as plan_telemetry_export, redact_literal,
    resume_after as telemetry_resume_after, severity_of as telemetry_severity,
    shutdown as telemetry_shutdown, starts_history as telemetry_starts_history,
};
pub use session::title::{Source as TitleSource, derive as derive_title};
pub use session::workspace::{
    Association as WorkspaceAssociation, Index as WorkspaceIndex,
    WorkspaceError as WorkspacePathError, WorkspaceId as WorkspaceRoot,
};
pub use session::{
    MemorySession, Session, SessionError, SessionEvent, SessionKey, SessionStore, TurnEndReason,
    read_session_file, read_session_header,
};
pub use settings::call_config::{CallConfig, ConfigError as CallConfigError, ConfigTable};
pub use settings::config::{
    ConfigError, ConfigSchema, ConfigValue, Entry, EntryList, Environment, FieldError, FieldRule,
    FieldSchema, Owner, Patch, PatchWarning, Template, When, parse_entries, parse_patches,
};
pub use settings::config_schema::SettingsSchemaRegistry;
pub use settings::file::DocumentUpdated;
pub use settings::file::FileSettingsStore;
pub use settings::rpc::{
    MemorySettingsStore, SettingsStore, UnavailableSettingsStore, register_settings_methods,
    register_settings_methods_with_bus,
};
pub use shell::exec::{
    AdvisorySandbox, Enforcement, ExecError, ExecOptions, ExecOutput, PathPolicy, Sandbox,
    bash_tool, bash_tool_with_jobs, bash_tool_with_persistent_shell, bwrap_usable, has_program,
    landlock_abi, read_file, register_pwsh_tool, run_bash, run_shell, sandbox_host_line,
};
pub use shell::process_group::{GroupError, GroupGuard, run_isolated};
pub use shell::render::{
    Channel as ShellChannel, Chunk as ShellChunk, CollectedOutput, ParsedExit, ParsedExitStatus,
    RunOutcome as ShellRunOutcome, RunnerFailureRule, SandboxEnforcement, ShellSandboxInfo,
    classify_denial, classify_runner_failure, escalation_hint_marker, matches_signature,
    parse_exit_status, render_job_read, render_promoted, render_result, ring_delta,
    runner_failure_notice, sandbox_denial_marker, stream_text,
};
pub use shell::subprocess::{
    ProcessError, ProcessOutcome, SpawnOptions, has_program as has_program_in_path,
    run as run_process, spawn as spawn_process,
};
pub use shell::{
    DEFAULT_MAX_BYTES, DEFAULT_TIMEOUT, ENV_PREFIX, Environment as ShellEnvironment, Program,
    Request as ShellRequest, RunResult as ShellRunResult, SandboxMode,
    Specification as ShellSpecification, register_bindings as register_shell_bindings, split_words,
    which,
};
pub use skill::catalog::{
    SkillHomes, SkillMeta, SkillRoot, discover as discover_skills, load_skill_registry,
    parse_frontmatter, parse_invocation, render_list as render_skill_list, skill_roots,
};
pub use skill::tool::skill_tool;
pub use skill::{
    Definition as SkillDefinition, Provider as SkillProvider, Registry as SkillRegistry,
    SkillError, Static as StaticSkills, Summary as SkillSummary,
};
pub use spill::policy::{
    Action as SpillAction, Context as SpillContext, Reason as SpillReason, decide as decide_spill,
    omitted as spill_omitted,
};
pub use spill::{
    LocalStore as LocalSpillStore, Reference as SpillReference, SaveRequest as SpillSaveRequest,
    SpillError, Store as SpillStore, Unavailable as UnavailableSpillStore, should_spill,
};
pub use ssh::{
    Client as SshClient, Command as SshCommand, DEFAULT_PORT as SSH_DEFAULT_PORT,
    DEFAULT_TIMEOUT as SSH_DEFAULT_TIMEOUT, Host as SshHost, Outcome as SshOutcome, SshError,
    Transport as SshTransport, Unavailable as UnavailableSsh,
};
pub use storage::domain::{
    Change as DomainChange, Domain, DomainFailure, DomainSpec, Facility as DomainFacility,
    Global as DomainGlobal, RecordSchema, Table as DomainTable, define_domain,
};
pub use storage::domain_rpc::{
    DomainCatalog, NAMESPACE as STORAGE_DOMAIN_NAMESPACE, register_storage_domain_methods,
};
pub use storage::per_record::{
    Descriptor as RecordDescriptor, GLOBAL_DOCUMENT, Loaded as LoadedRecords, PerRecordUnit,
    RECORD_SUFFIX, RecordError, STAGED_SUFFIX, format_backup_stamp, global_path,
    is_safe_record_key, is_valid_unit_name as is_safe_unit_name, parse_record, record_path,
    serialize_record, unit_directory,
};
pub use storage::sqlite::SqliteBackend;
pub use storage::{
    FileBackend, KvBackend, Layout, Records, Snapshot, StorageError, Unit, UnitDescriptor,
    is_valid_record_key, is_valid_unit_name,
};
pub use subagent::depth::{
    Depth as SubagentDepth, DepthError as SubagentDepthError, Limit as SubagentDepthLimit,
};
pub use subagent::external::{ExternalBackend, ExternalError, available_backends, run_external};
pub use subagent::interrupt::{
    Armed as InterruptArmed, Cancellers, InterruptOutcome, Interrupter, default_interrupter,
    subagent_interrupt_tool,
};
pub use subagent::model_tool::register_list_subagent_models_tool;
pub use subagent::providers::{
    Capabilities as SubagentCapabilities, ChildHandle, ProviderHandle, ProviderRegistry,
    StartError, StartRequest, SubagentProvider,
};
pub use subagent::structured::{
    STRUCTURED_OUTPUT_INSTRUCTION, STRUCTURED_OUTPUT_TOOL, StructuredAttachment,
    structured_output_tool,
};
pub use subagent::tools::{
    DEFAULT_CONCURRENCY, StartRefusal, Status as SubagentStatus, SubagentEntry, SubagentRegistry,
    WaitError, register_live_subagent_tools, register_subagent_tools, subagent_fork_tool,
    subagent_list_tool, subagent_send_tool, subagent_wait_tool, traced_subagent_tool,
    wait_timeout_ms,
};
pub use subagent::{
    DelegationResult, Depth, DepthLimitedTools, ScriptedDelegator, SubagentError, delegate,
    delegate_with, subagent_tool,
};
pub use terminal::conpty::{ConptyError, ConptySession};
pub use terminal::env::{
    Environment as TerminalEnvironment, Shell as AvailableShell, detect as detect_terminal_env,
    detect_shells,
};
pub use terminal::local::{LocalLauncher, ProcessShell};
pub use terminal::rpc::{
    DEFAULT_READ_WAIT_MS as TERMINAL_DEFAULT_READ_WAIT_MS, MAX_WAIT_MS as TERMINAL_MAX_WAIT_MS,
    register_terminal_methods as register_terminal_rpc_methods,
    register_terminal_methods_with_sessions as register_terminal_rpc_methods_with_sessions,
    register_terminal_rename_method, register_terminal_retain_method,
};
pub use terminal::rpc_extra::{
    TerminalShell, discover_shells, discover_shells_for_execution, register_terminal_extra_methods,
    register_terminal_extra_methods_with_sessions, resolve_shell_for_execution,
};
pub use terminal::tool::{TerminalLauncher, UnavailableLauncher};
pub use terminal::{
    DEFAULT_MAX_BYTES as DEFAULT_TRANSCRIPT_BYTES, Launch as TerminalLaunch,
    Registry as TerminalRegistry, Session as TerminalSession, Shell,
    ShellMetadata as TerminalShellMetadata, Size as TerminalSize, Status as TerminalStatus,
    TerminalError, Transcript,
};
pub use todo::tool::{Status as TodoStatus, Todo, read_todos, todo_tool, todo_tool_with_options};
pub use tokio_util::sync::CancellationToken;
pub use typert::json::{catalogue_to_json_schema, method_to_json_schema, to_json_schema};
pub use typert::loader::{
    ArtifactError as TypertArtifactError, TypertArtifact, load_into as load_typert_artifact,
};
pub use typert::{
    Catalogue, Field, Method, ObjectSchema, Parameter, Schema, Variant, to_typescript,
};
pub use util::atomic_write::{
    AtomicError, DEFAULT_LOCK_WAIT, Mode, with_lock, with_lock_sync, write_atomic,
    write_text_atomic,
};
pub use util::brand::{
    AgentId, AgentIdBrand, Brand, Id, IdError, MAX_ID_LEN, MessageId, MessageIdBrand, SessionId,
    SessionIdBrand, ToolCallId, ToolCallIdBrand, WorkspaceId, WorkspaceIdBrand,
};
pub use util::canonical::{Encoder, canonical_json, key_of};
pub use util::chunked_list::{CHUNK_CAPACITY, List as ChunkedList};
pub use util::code_language::{for_extension, for_path, read_hint};
pub use util::home_paths::Paths as HomePaths;
pub use util::json::{
    JsonHazard, MAX_SAFE_INTEGER, MIN_SAFE_INTEGER, hazards, is_lossless, normalize,
    number_from_f64, number_from_u64,
};
pub use util::launch_environment::{
    AMBIENT as AMBIENT_VARIABLES, NEVER as NEVER_VARIABLES, Resolved as LaunchEnvironment,
    is_ambient, is_forbidden, resolve as resolve_launch_environment,
};
pub use util::partial_json::{PartialArguments, deep_equal_json, is_json_value, utf16_len};
pub use util::paths::{
    AGENTS_HOME_DISPLAY, AGENTS_HOME_ENV, HARNESS_HOME_DISPLAY, HARNESS_HOME_ENV, Root,
    RootEnvironment, RootError, abbreviate_home, agents_home, expand_home, harness_home, home_dir,
    join_within,
};
pub use util::time::{
    Instant as TimeInstant, MAX_FOUR_DIGIT_YEAR, MIN_FOUR_DIGIT_YEAR, MS_PER_DAY, MS_PER_HOUR,
    MS_PER_MINUTE, MS_PER_SECOND, Span, SpanParts, TimeError, WallClock, civil_from_days,
    days_from_civil, days_in_month, format_instant, format_span, is_four_digit_year, is_leap_year,
    parse_instant,
};
pub use web::tools::{DEFAULT_SOURCES as WEB_DEFAULT_SOURCES, fetch_tool, search_tool};
pub use web::{
    DeepSeekSearchProvider, EndpointProvider, FetchBody, FetchProvider, FetchRequest, FetchResult,
    HttpFetchProvider, SearchProvider, SearchRequest, SearchResult, SearchSource, Web, WebError,
    WebProvidersChanged, build_web_from_env,
};
pub use workflow::node::NodeScriptEngine;
pub use workflow::tool::{register_workflow_tools, workflow_run_tool, workflow_tool};
pub use workflow::{
    AgentRecord as WorkflowAgentRecord, Engine as WorkflowEngine, Event as WorkflowEvent,
    Phase as WorkflowPhase, Registry as WorkflowRegistry, Run as WorkflowRun, RunId,
    StartRequest as WorkflowStartRequest, Status as WorkflowStatus, WorkflowError,
};
pub use workspace::controller::{
    AllowAll, ConfiguredDocuments, DEFAULT_FOLLOW_FRAMES, DEFAULT_JOURNAL_CAPACITY,
    DEFAULT_WORKSPACE_DIRECTORY, DirectoryEntry, DirectoryListing, DirectoryPickerBackend,
    DocumentsDirectory, FollowAccess, FollowPage, HARNESS_DIRECTORY, Hidden, LocalDirectoryPicker,
    MAX_DIRECTORY_ENTRIES, MutableAccess, PickerCapability, PickerError, SystemDocuments,
    WorkspaceFeed, default_workspace_path, is_default_workspace_title, register_directory_picker,
    register_initialize_default, register_initialize_default_with_sessions,
    register_workspace_follow, register_workspace_follow_allow_all,
    register_workspace_follow_with_peers, validate_directory_name, validate_documents_directory,
    validate_documents_directory_for, workspace_display_title, workspace_id_for_path,
};
pub use workspace::desktop_rpc::{
    DesktopEnvironment, FileApplication, FileApplicationProber, FileManager,
    GioFileApplicationProber, HostPlatform, register_workspace_desktop_methods,
    register_workspace_desktop_methods_with,
};
pub use workspace::files_extra::{
    DEFAULT_READ_BYTES as WORKSPACE_READ_BYTES, DEFAULT_SEARCH_HITS as WORKSPACE_SEARCH_HITS,
    MAX_READ_BYTES as WORKSPACE_MAX_READ_BYTES, register_workspace_file_extras,
    register_workspace_file_extras_with_sessions, workspace_file_root,
};
pub use workspace::files_rpc::{
    register_workspace_file_methods, register_workspace_file_methods_with_sessions,
};
pub use workspace::model_tools::register_list_workspace_tool;
pub use workspace::native_picker::{NativePickerError, pick_directory};
pub use workspace::open_rpc::register_open_workspace_path;
pub use workspace::path::{
    contains as workspace_contains, display as workspace_display, has_drive_prefix, is_absolute,
    is_unc, normalize as normalize_path, relative_to, resolve as resolve_in_workspace,
};
pub use workspace::rpc_extra::{
    FilePreferences, InMemoryPreferences, SessionActivityControl, UnavailablePreferences,
    WorkspacePreferences, register_workspace_extra_methods,
    register_workspace_extra_methods_with_activity,
    register_workspace_extra_methods_without_preferences,
};

pub use shell::persistent_shell::{
    Config as PersistentShellConfig, Output as PersistentShellOutput, PersistentShell,
    ShellError as PersistentShellError,
};

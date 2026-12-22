//! Remote method dispatch: the `namespace.method` surface a real client calls.
//!
//! Upstream generates these from TypeScript decorators — `@Remote('list')` on a service method —
//! and Typert projects each one into a client-side `remote.<namespace>.<method>()`. This module is
//! the Rust equivalent without the code generation: a method is registered by name, and dispatch is
//! a lookup.
//!
//! # What dispatch does
//!
//! A method is a name in a namespace. Dispatch looks it up, and the method parses its own JSON
//! arguments. An unknown name is `UNKNOWN_METHOD`. A handler that cannot do the work returns a
//! structured result, so a client can tell a refusal from a typo.
//!
//! # Why arguments stay JSON
//!
//! Each method parses its own argument object into a typed request. Validating centrally would mean
//! a schema language, which is what Typert exists to avoid reimplementing; per-method `serde`
//! parsing puts the error message next to the field it is about.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;

use crate::session::SessionEvent;

/// A failure a Remote method may report.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// No method is registered under that name.
    #[error("unknown method `{namespace}.{method}`")]
    UnknownMethod {
        /// Requested namespace.
        namespace: String,
        /// Requested method.
        method: String,
    },

    /// The method exists but this build does not implement it.
    ///
    /// Distinct from [`RemoteError::UnknownMethod`] because the two mean different things to a
    /// client author: one is a typo, the other is a gap.
    #[error("`{namespace}.{method}` is not implemented in this build")]
    NotImplemented {
        /// Requested namespace.
        namespace: String,
        /// Requested method.
        method: String,
    },

    /// The access policy refused the call.
    ///
    /// Distinct from `UnknownMethod` and `InvalidArguments`: the method exists and the arguments are fine, and the
    /// caller needs to know that it is not permitted rather than that it got something wrong. A client that saw a
    /// generic failure would retry; this one can show the reason to its operator.
    #[error("`{namespace}.{method}` refused: {reason}")]
    Refused {
        /// Requested namespace.
        namespace: String,
        /// Requested method.
        method: String,
        /// Why, in words the caller can show.
        reason: String,
    },

    /// The arguments did not match the method's request type.
    #[error("invalid arguments for `{namespace}.{method}`: {message}")]
    InvalidArguments {
        /// Requested namespace.
        namespace: String,
        /// Requested method.
        method: String,
        /// What was wrong.
        message: String,
    },

    /// The method failed while running.
    #[error("{0}")]
    Failed(String),

    /// A typed Remote failure whose wire code and details are part of the contract.
    ///
    /// Used when a client branches on both `code` and `details`, as `document-render/failed`
    /// does with `details.reason`.
    #[error("{message}")]
    Typed {
        /// Stable wire code, for example `document-render/failed`.
        code: String,
        /// Message a client may show.
        message: String,
        /// JSON-safe details, for example `{ "reason": "unavailable" }`.
        details: serde_json::Value,
    },
}

impl RemoteError {
    /// The stable code a client may branch on.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownMethod { .. } => "UNKNOWN_METHOD",
            Self::NotImplemented { .. } => "NOT_IMPLEMENTED",
            Self::InvalidArguments { .. } => "INVALID_ARGUMENTS",
            // Its own code rather than FAILED: a client that branches on this one can stop retrying, which is the whole
            // difference between a permission problem and a transient one.
            Self::Refused { .. } => "REFUSED",
            Self::Failed(_) | Self::Typed { .. } => "FAILED",
        }
    }

    /// The code carried on the wire (DSH gateway / remote-access vocabulary).
    ///
    /// Internal [`Self::code`] stays `UNKNOWN_METHOD` / `NOT_IMPLEMENTED` / … for Rust callers;
    /// the mux and HTTP invoke path emit these gateway spellings so a Client can branch.
    /// A typed filesystem or gateway failure keeps its upstream code in the `Failed` message
    /// prefix (`workspace-file/not-found: …`).
    #[must_use]
    pub fn wire_code(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::UnknownMethod { .. } => {
                std::borrow::Cow::Borrowed("gateway/invocation-unavailable")
            }
            Self::NotImplemented { .. } => std::borrow::Cow::Borrowed("gateway/method-unavailable"),
            Self::InvalidArguments { .. } => {
                std::borrow::Cow::Borrowed("gateway/arguments-invalid")
            }
            Self::Refused { .. } => std::borrow::Cow::Borrowed("remote-access/denied"),
            Self::Failed(message) => {
                if let Some(code) = message.split(':').next() {
                    let typed = code.contains('/')
                        && code.chars().all(|character| {
                            character.is_ascii_alphanumeric()
                                || character == '/'
                                || character == '-'
                        });
                    if typed {
                        return std::borrow::Cow::Borrowed(code);
                    }
                }
                std::borrow::Cow::Borrowed("gateway/internal")
            }
            Self::Typed { code, .. } => std::borrow::Cow::Owned(code.clone()),
        }
    }

    /// JSON-safe details a client may branch on, when this failure carried any.
    #[must_use]
    pub fn wire_details(&self) -> Option<serde_json::Value> {
        match self {
            Self::Typed { details, .. } => Some(details.clone()),
            Self::Refused { .. } => self.access_denied_details(),
            _ => None,
        }
    }

    /// `remote-access/denied` details: `{ action, reason }` when this is a refusal.
    #[must_use]
    pub fn access_denied_details(&self) -> Option<serde_json::Value> {
        match self {
            Self::Refused {
                namespace,
                method,
                reason,
            } => Some(serde_json::json!({
                "action": format!("{namespace}/{method}"),
                "reason": reason,
            })),
            _ => None,
        }
    }
}

/// One session list row.
///
/// Mirrors upstream's `SessionSummary` for the fields a list view renders. The optional ones are
/// omitted when unknown rather than sent as `null`, because a client that distinguishes "no value"
/// from "null value" would otherwise mis-render.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Session identity.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// When the session last advanced, in milliseconds since the epoch.
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
    /// Whether an agent is currently attached.
    #[serde(rename = "agentAvailable")]
    pub agent_available: bool,
    /// Whether the agent is running a turn.
    pub running: bool,
    /// Whether the session has no messages yet.
    pub blank: bool,
    /// Persistence format as the browser list reads it.
    ///
    /// This build writes the current session format, so a listed row is `current`.
    #[serde(rename = "formatStatus")]
    pub format_status: String,

    /// Working directory, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Fork parent, when this session was created from another.
    #[serde(
        rename = "parentSessionId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_session_id: Option<String>,
    /// Creation origin, when the session was not opened directly by a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Durable creation time, when the catalog stores a session header.
    #[serde(rename = "createdAt", default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    /// Preset selected when the session was created.
    #[serde(
        rename = "agentPreset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_preset: Option<String>,
    /// Whether the session was seeded from an existing transcript.
    #[serde(rename = "isSeeded", default, skip_serializing_if = "Option::is_none")]
    pub is_seeded: Option<bool>,
    /// Subagent nesting depth recorded in the session header.
    #[serde(
        rename = "delegationDepth",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub delegation_depth: Option<u64>,
    /// Summary projections the list can render before the session is opened.
    ///
    /// Upstream's `SessionProjectionHints`. A cold listing is `cached`: its watermark belongs to
    /// the stored log and must not compete with a live control baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projections: Option<SessionProjectionHints>,
}

/// Summary projection block carried by one `session.list` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionProjectionHints {
    /// `cached` for a log folded at list time. `sequenced` is reserved for a live registry.
    pub kind: String,
    /// Sequence of the last folded event. `0` when the log is empty.
    #[serde(rename = "asOfSeq")]
    pub as_of_seq: u64,
    /// Summary-key values. Units that opt out of summaries are absent.
    pub values: std::collections::BTreeMap<String, serde_json::Value>,
}

impl SessionSummary {
    /// Builds a summary from a session's event log.
    ///
    /// `updated_at` comes from the caller rather than the log: the log records ordering, not wall
    /// time, and inventing a timestamp here would make two hosts disagree about the same session.
    #[must_use]
    pub fn from_events(
        session_id: impl Into<String>,
        events: &[SessionEvent],
        updated_at: u64,
    ) -> Self {
        let has_messages = events
            .iter()
            .any(|event| matches!(event, SessionEvent::UserMessage { .. }));
        Self {
            session_id: session_id.into(),
            updated_at,
            // A summary built from a log has no live agent. `session.list` overlays the runtime.
            agent_available: false,
            running: false,
            blank: !has_messages,
            format_status: "current".to_owned(),
            cwd: None,
            parent_session_id: None,
            origin: None,
            created_at: None,
            agent_preset: None,
            is_seeded: None,
            delegation_depth: None,
            projections: None,
        }
    }

    /// Builds a summary from a catalog row.
    ///
    /// Uses the row's `blank` flag rather than its `events`, which `list` leaves empty.
    #[must_use]
    pub fn from_record(record: &SessionRecord) -> Self {
        Self {
            session_id: record.id.clone(),
            updated_at: record.updated_at,
            agent_available: false,
            running: false,
            blank: record.blank,
            format_status: "current".to_owned(),
            cwd: None,
            parent_session_id: None,
            origin: None,
            created_at: None,
            agent_preset: None,
            is_seeded: None,
            delegation_depth: None,
            projections: None,
        }
    }
}

/// The response to `session.list`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionListValue {
    /// Rows, ordered by `updated_at` descending.
    pub items: Vec<SessionSummary>,
}

/// The request to `session.prompt`.
///
/// The browser sends `requestId`, `mode`, and `content` parts. This struct is the text the runtime
/// actually runs after those parts are read. `text` remains for callers that still send the local
/// one-string form.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionPromptRequest {
    /// Session to prompt.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// The user's text.
    #[serde(default)]
    pub text: String,
}

/// What `session.prompt` returns.
///
/// The turn runs asynchronously and its output reaches the client through the event stream — that is
/// what `session/event` is for upstream. Returning the accepted prompt here mirrors the API: the
/// call's job is to enqueue, not to wait for the model.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionPromptValue {
    /// Whether the prompt was accepted.
    pub accepted: bool,
    /// Turn number it will run as.
    pub turn: u64,
}

/// Everything a Remote method receives.
pub struct RemoteCall {
    /// Named arguments as sent by the client.
    pub args: Value,
    /// The peer name as the caller sent it. This field is not checked against a credential.
    pub peer: String,
}

tokio::task_local! {
    static CALL_CANCEL: CancellationToken;
}

/// Cancellation for the Remote call currently being dispatched.
///
/// The transport scopes this around [`RemoteRegistry::dispatch_rpc`]. A handler that is not inside
/// that scope gets a token that is never cancelled.
#[must_use]
pub fn call_cancel() -> CancellationToken {
    CALL_CANCEL
        .try_with(Clone::clone)
        .unwrap_or_else(|_| CancellationToken::new())
}

/// Runs `work` with `cancel` as the current Remote call's cancellation token.
pub async fn with_call_cancel<T>(
    cancel: CancellationToken,
    work: impl std::future::Future<Output = T>,
) -> T {
    CALL_CANCEL.scope(cancel, work).await
}

async fn ensure_call_cancel<T>(work: impl std::future::Future<Output = T>) -> T {
    if CALL_CANCEL.try_with(|_| ()).is_ok() {
        work.await
    } else {
        CALL_CANCEL.scope(CancellationToken::new(), work).await
    }
}

/// A method implementation.
///
/// `Arc<dyn Fn>` rather than an `async fn` in a trait: methods are stored by name in a map, so the
/// callable must be object-safe. That is migration-plan §1.3 constraint one again.
pub type RemoteMethod = Arc<dyn Fn(RemoteCall) -> BoxFut<Result<Value, RemoteError>> + Send + Sync>;

/// One JSON path occupied by a byte attachment in a Connection RPC result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAttachmentSegment {
    /// An object property.
    Key(String),
    /// An array index.
    Index(usize),
}

/// Bytes projected out of a Remote result before JSON transport framing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAttachment {
    /// The result-relative path whose JSON value is replaced by `null`.
    pub path: Vec<RemoteAttachmentSegment>,
    /// The exact bytes carried in the multipart part.
    pub bytes: Vec<u8>,
}

/// A Remote result with optional out-of-band byte fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryRemoteResult {
    /// JSON-safe result metadata.
    pub value: Value,
    /// Native byte fields that must not be JSON-decoded.
    pub attachments: Vec<RemoteAttachment>,
}

/// A Remote method that owns one or more out-of-band byte fields.
pub type BinaryRemoteMethod =
    Arc<dyn Fn(RemoteCall) -> BoxFut<Result<BinaryRemoteResult, RemoteError>> + Send + Sync>;

/// A Remote method whose return value may be TypeScript `undefined` (omitted from wire JSON).
pub type OptionalRemoteMethod =
    Arc<dyn Fn(RemoteCall) -> BoxFut<Result<Option<Value>, RemoteError>> + Send + Sync>;

/// How many downlink items a host method may queue before awaiting the mux drain.
///
/// Upstream's stream server pulls from an `AsyncIterable` source; a bounded channel is the Rust
/// equivalent — the producer awaits when the mux has not yet drained, instead of growing forever.
const STREAM_YIELD_CAPACITY: usize = 32;

/// The sink a streaming Remote method pushes values through.
///
/// Dropping it ends the stream. A push that returns `false` means the mux stopped reading, which
/// is the host method's signal to return. A full buffer awaits until the mux drains (pull-source
/// backpressure), matching upstream rather than an unbounded push queue.
pub struct StreamYield {
    tx: tokio::sync::mpsc::Sender<Result<Value, RemoteError>>,
}

impl StreamYield {
    /// Pushes one value, waiting when the mux has not drained yet. `false` means the reader is gone.
    pub async fn push(&self, value: Value) -> bool {
        self.tx.send(Ok(value)).await.is_ok()
    }

    /// Ends the stream with a Remote error instead of a normal end.
    pub async fn fail(&self, error: RemoteError) -> bool {
        self.tx.send(Err(error)).await.is_ok()
    }
}

/// What a streaming Remote method receives when the mux opens it.
pub struct StreamOpen {
    /// The client's open payload and peer name.
    pub call: RemoteCall,
    /// Items the client sends after `open`, until it sends `end`.
    pub uplink: Arc<crate::api::extra::UplinkInbox>,
    /// Set when the client sends `cancel` or the socket closes.
    pub cancel: tokio_util::sync::CancellationToken,
    /// The uplink frame budget this stream was opened with.
    ///
    /// Upstream hands the same pair to the method as `invocation.uplinkWindow`. The mux measures
    /// it from the stream id; [`StreamOpen::pair`] measures it from the inbox endpoint when a
    /// caller has no stream id.
    pub window: crate::api::extra::UplinkWindow,
    yield_to: StreamYield,
}

impl StreamOpen {
    /// Pairs the host method with the receiver the mux drains onto the socket.
    #[must_use]
    pub fn pair(
        call: RemoteCall,
        uplink: Arc<crate::api::extra::UplinkInbox>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> (
        Self,
        tokio::sync::mpsc::Receiver<Result<Value, RemoteError>>,
    ) {
        let window =
            crate::api::extra::UplinkWindow::for_stream(uplink.endpoint(), uplink.max_bytes());
        Self::with_window(call, uplink, cancel, window)
    }

    /// [`StreamOpen::pair`] with the window the mux measured for this stream id.
    #[must_use]
    pub fn with_window(
        call: RemoteCall,
        uplink: Arc<crate::api::extra::UplinkInbox>,
        cancel: tokio_util::sync::CancellationToken,
        window: crate::api::extra::UplinkWindow,
    ) -> (
        Self,
        tokio::sync::mpsc::Receiver<Result<Value, RemoteError>>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(STREAM_YIELD_CAPACITY);
        (
            Self {
                call,
                uplink,
                cancel,
                window,
                yield_to: StreamYield { tx },
            },
            rx,
        )
    }

    /// Pushes one item toward the client, awaiting mux drain when the yield buffer is full.
    pub async fn push(&self, value: Value) -> bool {
        self.yield_to.push(value).await
    }

    /// Ends the stream with a Remote error.
    pub async fn fail(&self, error: RemoteError) -> bool {
        self.yield_to.fail(error).await
    }
}

/// A method that yields a series of values rather than one.
pub type RemoteStreamMethod = Arc<dyn Fn(StreamOpen) -> BoxFut<()> + Send + Sync>;

/// The method registry.
pub struct RemoteRegistry {
    methods: BTreeMap<(String, String), RemoteMethod>,
    binary_methods: BTreeMap<(String, String), BinaryRemoteMethod>,
    optional_methods: BTreeMap<(String, String), OptionalRemoteMethod>,
    streams: BTreeMap<(String, String), RemoteStreamMethod>,
    /// Methods the upstream API defines that this build does not implement.
    ///
    /// Recorded explicitly so dispatch can distinguish "not implemented" from "typo". A hardcoded
    /// list is the honest option: guessing from a missing entry cannot tell the two apart.
    known_unimplemented: Vec<(String, String)>,
    /// What each method declares about itself, for the policy to consult.
    ///
    /// Registered beside the handler so a declaration cannot drift from the method it describes: a separate table would
    /// eventually describe a method that had changed, and the policy would be judging the old one.
    declarations: BTreeMap<(String, String), crate::guard::access::Declaration>,
    /// Who may call what, when a deployment mounted a policy.
    ///
    /// `None` means none was configured, which is different from a policy that allows: the latter would hide the fact
    /// that nothing was set up.
    policy: Option<std::sync::Arc<dyn crate::guard::access::Policy>>,
    /// Declarations [`MethodAccessResolver`] reads while a call is admitted.
    ///
    /// Seeded with `session` and `workspace` so a call that names `sessionId` or `workspaceId`
    /// resolves to that identity. An empty registry would answer `global` for every call.
    typert: crate::typert::registry::TypertRegistry,
    /// Whether a failed resolution refuses the call.
    ///
    /// Off by default. The resolver still runs, so the admission path owns it, but its answer does
    /// not replace the resources the mounted policy already sees. A deployment turns this on when
    /// it wants `resource-invalid` to refuse a call that cannot name its resources.
    enforce_resolved_resources: bool,
    /// Optional capability graph consulted before a mounted policy.
    ///
    /// `None` skips the check (additive wiring). When set, a method that `require`s capabilities
    /// is refused unless the peer's held set covers them — fail-closed rather than silent allow.
    capability_graph: Option<crate::api::access_follow::CapabilityGraph>,
    /// Capabilities each peer holds, keyed by [`RemoteCall::peer`].
    peer_capabilities: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<crate::api::access_follow::Capability>,
    >,
    /// The policy list and search handlers re-read per row.
    ///
    /// `set_policy` runs after methods are registered, so a closure that captured `self.policy` at
    /// register time would keep `None`. The slot is the same `Arc` for the life of the registry.
    policy_slot:
        std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<dyn crate::guard::access::Policy>>>>,
    /// Host-observable `prepareInvocation` checks, mounted per method.
    ///
    /// Absent means the handler accepts its own arguments. A mounted contract is what admitted
    /// calls fail with: binding, exact fields, context, and lookup.
    invocations: BTreeMap<(String, String), crate::api::gateway::InvocationContract>,
}

impl Default for RemoteRegistry {
    fn default() -> Self {
        let mut typert = crate::typert::registry::TypertRegistry::new();
        let _ = typert.register_resource(
            "session",
            crate::typert::registry::ResourceDeclaration::field("sessionId"),
        );
        let _ = typert.register_resource(
            "workspace",
            crate::typert::registry::ResourceDeclaration::field("workspaceId"),
        );
        Self {
            methods: BTreeMap::new(),
            binary_methods: BTreeMap::new(),
            optional_methods: BTreeMap::new(),
            streams: BTreeMap::new(),
            known_unimplemented: Vec::new(),
            declarations: BTreeMap::new(),
            policy: None,
            typert,
            enforce_resolved_resources: false,
            capability_graph: None,
            peer_capabilities: BTreeMap::new(),
            policy_slot: std::sync::Arc::new(std::sync::RwLock::new(None)),
            invocations: BTreeMap::new(),
        }
    }
}

impl RemoteRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mounts an access policy.
    ///
    /// Takes the registry by value for the builder shape the constructors use: a policy mounted on a clone would apply
    /// to that clone, and the server would keep dispatching through the original.
    #[must_use]
    pub fn with_policy(mut self, policy: std::sync::Arc<dyn crate::guard::access::Policy>) -> Self {
        self.set_policy(policy);
        self
    }

    /// Replaces the mounted access policy.
    pub fn set_policy(&mut self, policy: std::sync::Arc<dyn crate::guard::access::Policy>) {
        *self
            .policy_slot
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(std::sync::Arc::clone(&policy));
        self.policy = Some(policy);
    }

    /// The policy list and search re-read for each row.
    #[must_use]
    pub(crate) fn access_policy_slot(
        &self,
    ) -> std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<dyn crate::guard::access::Policy>>>>
    {
        std::sync::Arc::clone(&self.policy_slot)
    }

    /// Mounts the Host validation a WebUI peer observes for one admitted method.
    ///
    /// Methods without a contract keep their handler's own argument checks. A global exact-args
    /// pass would refuse clients that send extra fields the handler accepts.
    pub fn mount_invocation(
        &mut self,
        namespace: &str,
        method: &str,
        contract: crate::api::gateway::InvocationContract,
    ) {
        self.invocations
            .insert((namespace.to_owned(), method.to_owned()), contract);
    }

    fn install_webui_contract(&mut self, namespace: &str, method: &str) {
        let Some(contract) = crate::api::gateway::webui_contract(namespace, method) else {
            return;
        };
        self.invocations
            .entry((namespace.to_owned(), method.to_owned()))
            .or_insert(contract);
    }

    fn prepare_admitted(
        &self,
        namespace: &str,
        method: &str,
        args: &Value,
    ) -> Result<(), RemoteError> {
        let Some(contract) = self
            .invocations
            .get(&(namespace.to_owned(), method.to_owned()))
        else {
            return Ok(());
        };
        crate::api::gateway::prepare_invocation(&format!("{namespace}/{method}"), contract, args)
    }

    /// Mounts a capability graph consulted by [`Self::authorise`].
    pub fn set_capability_graph(&mut self, graph: crate::api::access_follow::CapabilityGraph) {
        self.capability_graph = Some(graph);
    }

    /// [`Self::set_capability_graph`] in the builder shape.
    #[must_use]
    pub fn with_capability_graph(
        mut self,
        graph: crate::api::access_follow::CapabilityGraph,
    ) -> Self {
        self.set_capability_graph(graph);
        self
    }

    /// Records the capabilities one peer holds for graph checks.
    pub fn set_peer_capabilities(
        &mut self,
        peer: impl Into<String>,
        capabilities: impl IntoIterator<Item = crate::api::access_follow::Capability>,
    ) {
        self.peer_capabilities
            .insert(peer.into(), capabilities.into_iter().collect());
    }

    /// Turns resource-resolution refusals on or off.
    ///
    /// The resolver runs either way. Only `true` makes an unresolvable call fail before the
    /// handler, and makes a mounted policy see the resolved identities instead of the declaration's
    /// wildcard.
    pub fn set_enforce_resolved_resources(&mut self, enabled: bool) {
        self.enforce_resolved_resources = enabled;
    }

    /// [`RemoteRegistry::set_enforce_resolved_resources`] in the builder shape.
    #[must_use]
    pub fn with_enforced_resources(mut self) -> Self {
        self.set_enforce_resolved_resources(true);
        self
    }

    /// Declares what one method does, for the policy.
    pub fn declare(
        &mut self,
        namespace: &str,
        method: &str,
        declaration: crate::guard::access::Declaration,
    ) {
        self.declarations
            .insert((namespace.to_owned(), method.to_owned()), declaration);
    }

    /// Asks the policy whether this call may proceed.
    ///
    /// A method with no declaration is treated as a read of its own namespace: that is the least privilege a method can
    /// plausibly need, and a deployment that wants a stricter answer declares one. Treating it as a write instead would
    /// refuse every listing the moment a read-only policy was mounted, which is the opposite of what such a policy is
    /// for.
    fn authorise(
        &self,
        namespace: &str,
        method: &str,
        call: &RemoteCall,
    ) -> Result<(), RemoteError> {
        let resolved = self.resolved_call_resources(namespace, method, call);
        if self.enforce_resolved_resources && !resolved.is_resolved() {
            return Err(RemoteError::Refused {
                namespace: namespace.to_owned(),
                method: method.to_owned(),
                reason: crate::api::remote_access::RESOURCE_INVALID.to_owned(),
            });
        }
        if let Some(graph) = &self.capability_graph {
            let held = self
                .peer_capabilities
                .get(&call.peer)
                .cloned()
                .unwrap_or_default();
            if !graph.allows(namespace, method, &held) {
                return Err(RemoteError::Refused {
                    namespace: namespace.to_owned(),
                    method: method.to_owned(),
                    reason: format!(
                        "capability required for `{namespace}/{method}` is not held by peer `{}`",
                        call.peer
                    ),
                });
            }
        }
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        let key = (namespace.to_owned(), method.to_owned());
        let declaration = self
            .declarations
            .get(&key)
            .cloned()
            .unwrap_or_else(|| crate::guard::access::Declaration::read(namespace.to_owned()));
        let resources = if self.enforce_resolved_resources {
            resolved
                .resources()
                .map(|resources| {
                    resources
                        .iter()
                        .map(crate::api::remote_access::ResolvedResource::to_access_resource)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            concrete_resources(declaration.resources, &call.args)
        };
        let request = crate::guard::access::Request {
            peer: call.peer.clone(),
            method: format!("{namespace}.{method}"),
            access: declaration.access,
            resources,
        };
        match policy.decide(&request) {
            crate::guard::access::Decision::Allow => Ok(()),
            crate::guard::access::Decision::Refuse { reason } => Err(RemoteError::Refused {
                namespace: namespace.to_owned(),
                method: method.to_owned(),
                reason,
            }),
        }
    }

    /// Resolves the call through [`MethodAccessResolver`].
    ///
    /// Always called from [`Self::authorise`]. The result changes the decision only when
    /// [`Self::set_enforce_resolved_resources`] is on.
    fn resolved_call_resources(
        &self,
        namespace: &str,
        method: &str,
        call: &RemoteCall,
    ) -> crate::api::remote_access::Resolved {
        let args = access_args(&call.args);
        let descriptor = crate::typert::registry::InvocationDescriptor::new(
            format!("{namespace}/{method}"),
            namespace,
            namespace,
            method,
        )
        .with_parameter(crate::typert::registry::InvocationParameter::json(
            "sessionId",
        ))
        .with_parameter(crate::typert::registry::InvocationParameter::json(
            "workspaceId",
        ));
        crate::api::remote_access::MethodAccessResolver::new(&self.typert).resolve_call(
            &descriptor,
            &std::collections::BTreeMap::new(),
            &args,
            None,
        )
    }

    /// Registers a method.
    pub fn register<F>(&mut self, namespace: &str, method: &str, handler: F)
    where
        F: Fn(RemoteCall) -> BoxFut<Result<Value, RemoteError>> + Send + Sync + 'static,
    {
        self.methods
            .insert((namespace.to_owned(), method.to_owned()), Arc::new(handler));
        self.install_webui_contract(namespace, method);
    }

    /// Registers a unary method whose result may contain raw byte attachments.
    pub fn register_binary<F>(&mut self, namespace: &str, method: &str, handler: F)
    where
        F: Fn(RemoteCall) -> BoxFut<Result<BinaryRemoteResult, RemoteError>>
            + Send
            + Sync
            + 'static,
    {
        self.binary_methods
            .insert((namespace.to_owned(), method.to_owned()), Arc::new(handler));
        self.install_webui_contract(namespace, method);
    }

    /// Registers a unary method whose `None` result means TypeScript `undefined` on the wire.
    pub fn register_optional<F>(&mut self, namespace: &str, method: &str, handler: F)
    where
        F: Fn(RemoteCall) -> BoxFut<Result<Option<Value>, RemoteError>> + Send + Sync + 'static,
    {
        self.optional_methods
            .insert((namespace.to_owned(), method.to_owned()), Arc::new(handler));
        self.install_webui_contract(namespace, method);
    }

    /// Registers a method whose result is a series of items on the stream mux.
    pub fn register_stream<F>(&mut self, namespace: &str, method: &str, handler: F)
    where
        F: Fn(StreamOpen) -> BoxFut<()> + Send + Sync + 'static,
    {
        self.streams
            .insert((namespace.to_owned(), method.to_owned()), Arc::new(handler));
        self.install_webui_contract(namespace, method);
    }

    /// Whether `namespace.method` was registered with [`Self::register_stream`].
    #[must_use]
    pub fn is_streaming(&self, namespace: &str, method: &str) -> bool {
        self.streams
            .contains_key(&(namespace.to_owned(), method.to_owned()))
    }

    /// Returns the streaming handler after the same access check unary dispatch uses.
    ///
    /// # Errors
    ///
    /// [`RemoteError::UnknownMethod`] when the name is not a stream, and [`RemoteError::Refused`]
    /// when the mounted policy refuses the caller.
    pub fn stream_method(
        &self,
        namespace: &str,
        method: &str,
        call: &RemoteCall,
    ) -> Result<RemoteStreamMethod, RemoteError> {
        self.authorise(namespace, method, call)?;
        self.prepare_admitted(namespace, method, &call.args)?;
        let key = (namespace.to_owned(), method.to_owned());
        self.streams
            .get(&key)
            .cloned()
            .ok_or(RemoteError::UnknownMethod {
                namespace: namespace.to_owned(),
                method: method.to_owned(),
            })
    }

    /// Declares a method the upstream API has but this build does not implement.
    pub fn declare_unimplemented(&mut self, namespace: &str, methods: &[&str]) {
        for method in methods {
            self.known_unimplemented
                .push((namespace.to_owned(), (*method).to_owned()));
        }
    }

    /// The declared gaps: methods a client will get `NOT_IMPLEMENTED` for.
    ///
    /// Exposed so a list builder can report them alongside the implemented ones; a caller that had to
    /// duplicate this list would drift from the registry the moment a method was added.
    #[must_use]
    pub fn unimplemented(&self) -> Vec<(String, String)> {
        self.known_unimplemented.clone()
    }

    /// Registered method names, for diagnosis and schema listing.
    #[must_use]
    /// Looks up one method's callable.
    ///
    /// Exposed so a test can drive a method through the same `RemoteCall` a socket produces, rather
    /// than reimplementing the argument shape and drifting from it.
    pub fn get(&self, namespace: &str, method: &str) -> Option<RemoteMethod> {
        self.methods
            .get(&(namespace.to_owned(), method.to_owned()))
            .cloned()
    }

    /// Whether a binary unary method is registered.
    #[must_use]
    pub fn is_binary(&self, namespace: &str, method: &str) -> bool {
        self.binary_methods
            .contains_key(&(namespace.to_owned(), method.to_owned()))
    }

    /// Whether an optional (`Promise<T | undefined>`) unary method is registered.
    #[must_use]
    pub fn is_optional(&self, namespace: &str, method: &str) -> bool {
        self.optional_methods
            .contains_key(&(namespace.to_owned(), method.to_owned()))
    }

    /// Dispatches a unary call and preserves both `undefined` and binary attachments.
    ///
    /// Returns `Ok(None)` when an optional method resolves to TypeScript `undefined`.
    pub async fn dispatch_rpc(
        &self,
        namespace: &str,
        method: &str,
        call: RemoteCall,
    ) -> Result<Option<BinaryRemoteResult>, RemoteError> {
        ensure_call_cancel(self.dispatch_rpc_inner(namespace, method, call)).await
    }

    async fn dispatch_rpc_inner(
        &self,
        namespace: &str,
        method: &str,
        call: RemoteCall,
    ) -> Result<Option<BinaryRemoteResult>, RemoteError> {
        let key = (namespace.to_owned(), method.to_owned());
        self.authorise(namespace, method, &call)?;
        self.prepare_admitted(namespace, method, &call.args)?;
        if self.streams.contains_key(&key) {
            return Err(RemoteError::Failed(format!(
                "gateway/signature-invalid: {namespace}/{method} is a stream and must be opened on the mux"
            )));
        }
        if let Some(handler) = self.binary_methods.get(&key) {
            return handler(call).await.map(Some);
        }
        if let Some(handler) = self.optional_methods.get(&key) {
            return Ok(handler(call).await?.map(|value| BinaryRemoteResult {
                value,
                attachments: Vec::new(),
            }));
        }
        if let Some(handler) = self.methods.get(&key) {
            return Ok(Some(BinaryRemoteResult {
                value: handler(call).await?,
                attachments: Vec::new(),
            }));
        }
        if self.known_unimplemented.contains(&key) {
            return Err(RemoteError::NotImplemented {
                namespace: namespace.to_owned(),
                method: method.to_owned(),
            });
        }
        Err(RemoteError::UnknownMethod {
            namespace: namespace.to_owned(),
            method: method.to_owned(),
        })
    }

    /// Dispatches a unary call and preserves any byte attachments.
    pub async fn dispatch_binary(
        &self,
        namespace: &str,
        method: &str,
        call: RemoteCall,
    ) -> Result<BinaryRemoteResult, RemoteError> {
        ensure_call_cancel(self.dispatch_binary_inner(namespace, method, call)).await
    }

    async fn dispatch_binary_inner(
        &self,
        namespace: &str,
        method: &str,
        call: RemoteCall,
    ) -> Result<BinaryRemoteResult, RemoteError> {
        let key = (namespace.to_owned(), method.to_owned());
        self.authorise(namespace, method, &call)?;
        self.prepare_admitted(namespace, method, &call.args)?;
        if self.streams.contains_key(&key) {
            return Err(RemoteError::Failed(format!(
                "gateway/signature-invalid: {namespace}/{method} is a stream and must be opened on the mux"
            )));
        }
        if let Some(handler) = self.binary_methods.get(&key) {
            return handler(call).await;
        }
        if let Some(handler) = self.optional_methods.get(&key) {
            return Ok(BinaryRemoteResult {
                value: handler(call).await?.unwrap_or(Value::Null),
                attachments: Vec::new(),
            });
        }
        if let Some(handler) = self.methods.get(&key) {
            return Ok(BinaryRemoteResult {
                value: handler(call).await?,
                attachments: Vec::new(),
            });
        }
        if self.known_unimplemented.contains(&key) {
            return Err(RemoteError::NotImplemented {
                namespace: namespace.to_owned(),
                method: method.to_owned(),
            });
        }
        Err(RemoteError::UnknownMethod {
            namespace: namespace.to_owned(),
            method: method.to_owned(),
        })
    }

    pub fn names(&self) -> Vec<(String, String)> {
        let mut names: Vec<(String, String)> = self
            .methods
            .keys()
            .cloned()
            .chain(self.binary_methods.keys().cloned())
            .chain(self.optional_methods.keys().cloned())
            .chain(self.streams.keys().cloned())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Number of registered methods, including streams.
    #[must_use]
    pub fn len(&self) -> usize {
        self.names().len()
    }

    /// Whether nothing is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.methods.is_empty()
            && self.binary_methods.is_empty()
            && self.optional_methods.is_empty()
            && self.streams.is_empty()
    }

    /// Dispatches one call.
    ///
    /// # Errors
    ///
    /// Returns [`RemoteError::UnknownMethod`] for a name nobody defined,
    /// [`RemoteError::NotImplemented`] for a defined-but-absent one, and whatever the method reports.
    pub async fn dispatch(
        &self,
        namespace: &str,
        method: &str,
        call: RemoteCall,
    ) -> Result<Value, RemoteError> {
        ensure_call_cancel(self.dispatch_inner(namespace, method, call)).await
    }

    async fn dispatch_inner(
        &self,
        namespace: &str,
        method: &str,
        call: RemoteCall,
    ) -> Result<Value, RemoteError> {
        let key = (namespace.to_owned(), method.to_owned());

        // Checked before the handler runs, so a method that never thought about access still cannot be reached by a
        // peer the policy refuses. A handler-local check would encode the rule once per method and the first one
        // somebody forgot would be the hole.
        self.authorise(namespace, method, &call)?;
        self.prepare_admitted(namespace, method, &call.args)?;

        if self.streams.contains_key(&key) {
            return Err(RemoteError::Failed(format!(
                "{namespace}.{method} is a stream and must be opened on the mux"
            )));
        }
        if self.binary_methods.contains_key(&key) {
            return Err(RemoteError::Failed(format!(
                "{namespace}.{method} returns binary attachments and must use binary dispatch"
            )));
        }
        if let Some(handler) = self.optional_methods.get(&key) {
            return Ok(handler(call).await?.unwrap_or(Value::Null));
        }
        if let Some(handler) = self.methods.get(&key) {
            return handler(call).await;
        }
        if self.known_unimplemented.contains(&key) {
            return Err(RemoteError::NotImplemented {
                namespace: namespace.to_owned(),
                method: method.to_owned(),
            });
        }
        Err(RemoteError::UnknownMethod {
            namespace: namespace.to_owned(),
            method: method.to_owned(),
        })
    }
}

impl std::fmt::Debug for RemoteRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRegistry")
            .field("methods", &self.names())
            .finish_non_exhaustive()
    }
}

/// The argument map the resource resolver reads.
///
/// A nested `address.sessionId` is copied to `sessionId` when the top-level field is absent. The
/// history methods name the session that way, and the resolver only reads a declared parameter.
fn access_args(args: &Value) -> std::collections::BTreeMap<String, Value> {
    let mut map = match args.as_object() {
        Some(object) => object
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<std::collections::BTreeMap<_, _>>(),
        None => std::collections::BTreeMap::new(),
    };
    if !map.contains_key("sessionId")
        && let Some(id) = args
            .get("address")
            .and_then(|address| address.get("sessionId"))
            .filter(|id| id.is_string())
    {
        map.insert("sessionId".to_owned(), id.clone());
    }
    map
}

/// Fills declared resource ids from the call arguments.
///
/// Declarations name a kind. A session or workspace call usually names the identity inside `args`,
/// and a policy that only sees the empty id cannot tell one session from another.
fn concrete_resources(
    resources: Vec<crate::guard::access::Resource>,
    args: &Value,
) -> Vec<crate::guard::access::Resource> {
    let session_id = args
        .get("sessionId")
        .and_then(Value::as_str)
        .or_else(|| {
            args.get("address")
                .and_then(|address| address.get("sessionId"))
                .and_then(Value::as_str)
        })
        .filter(|id| !id.is_empty());
    let workspace_id = args
        .get("workspaceId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    resources
        .into_iter()
        .map(|mut resource| {
            if resource.id.is_empty() {
                if resource.kind == "session" {
                    if let Some(id) = session_id {
                        resource.id = id.to_owned();
                    }
                } else if resource.kind == "workspace" {
                    if let Some(id) = workspace_id {
                        resource.id = id.to_owned();
                    }
                }
            }
            resource
        })
        .collect()
}

/// Parses a method's arguments, naming the method when it fails.
fn parse_args<T: for<'de> Deserialize<'de>>(
    namespace: &str,
    method: &str,
    args: Value,
) -> Result<T, RemoteError> {
    serde_json::from_value(call_fields(&args).clone()).map_err(|error| {
        RemoteError::InvalidArguments {
            namespace: namespace.to_owned(),
            method: method.to_owned(),
            message: error.to_string(),
        }
    })
}

/// The business object a generated client sent.
///
/// Typert names a JSON parameter `request` and nests its fields there. Callers and tests that
/// already put those fields at the top level stay unchanged.
pub fn call_fields(args: &Value) -> &Value {
    args.get("request")
        .filter(|value| value.is_object())
        .unwrap_or(args)
}

/// The string a session-list row can show.
///
/// A folded title projection is `{title, source}`. The browser only renders a string.
fn title_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .or_else(|| value.get("title").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Durable fields a session list and follow snapshot share.
///
/// Stored beside the log rather than inside it: the event log is the conversation, and these
/// fields describe the file. Optional values stay absent on the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHeaderMeta {
    /// Creation time in milliseconds since the epoch.
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    /// Working directory, when the session was placed in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Session this one was forked from.
    #[serde(
        rename = "parentSession",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_session: Option<String>,
    /// Who created the session, when it was not a direct client session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Preset recorded for the session.
    #[serde(
        rename = "agentPreset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_preset: Option<String>,
    /// Whether the log starts with events inherited from a parent.
    #[serde(rename = "isSeeded", default)]
    pub is_seeded: bool,
    /// Distance from the root session.
    #[serde(rename = "delegationDepth", default)]
    pub delegation_depth: u64,
}

/// A session the `session.*` methods operate on.
#[derive(Clone, Debug)]
pub struct SessionRecord {
    /// Identity.
    pub id: String,
    /// When it last advanced, milliseconds since the epoch.
    pub updated_at: u64,
    /// Whether the conversation has started.
    ///
    /// Carried rather than derived from `events` because [`SessionCatalog::list`] deliberately leaves
    /// `events` empty: decoding every event of every session to compute this one bit is
    /// O(sessions x events) of work for a list view.
    pub blank: bool,
    /// Its durable events. Empty for a row returned by `list`.
    pub events: Vec<SessionEvent>,
}

/// One full-text hit from [`SessionCatalog::search_text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSearchHit {
    /// Session that matched.
    pub session_id: String,
    /// Event sequence within that session.
    pub seq: u64,
    /// Highlighted snippet from the index (may be empty).
    pub snippet: String,
}

/// What the session methods need from the host.
pub trait SessionCatalog: Send + Sync {
    /// Every visible session.
    fn list(&self) -> BoxFut<Vec<SessionRecord>>;

    /// Reads one session's events, or `None` when no session has that id.
    ///
    /// Separate from [`SessionCatalog::list`] because a history read must not scan every log: a
    /// client opens one session at a time, and a directory of thousands makes the difference
    /// between one file and all of them.
    fn read(&self, id: &str) -> BoxFut<Option<SessionRecord>>;

    /// Creates a session, returning its id.
    ///
    /// Idempotent per id: creating one that exists reuses it rather than failing, which is what
    /// upstream's `create` does for a blank session.
    fn create(&self, id: &str) -> BoxFut<Result<SessionRecord, RemoteError>>;

    /// Creates a session with immutable metadata in the log header.
    ///
    /// Lightweight catalogs keep the default; persistent catalogs override it so metadata and
    /// events use one durable format.
    fn create_with_header(
        &self,
        id: &str,
        _header: SessionHeaderMeta,
    ) -> BoxFut<Result<SessionRecord, RemoteError>> {
        self.create(id)
    }

    /// Returns the persisted session header, when the catalog stores one.
    ///
    /// The default keeps lightweight in-memory catalogs source-compatible. The directory-backed
    /// catalog reads the header from the log, so a restart restores the fields a list and a
    /// follow snapshot render.
    fn session_header(&self, _id: &str) -> Option<SessionHeaderMeta> {
        None
    }

    /// Persists the session header selected when a session is created or forked.
    fn store_session_header(
        &self,
        _id: &str,
        _header: &SessionHeaderMeta,
    ) -> Result<(), RemoteError> {
        Ok(())
    }

    /// Returns the persisted working directory for a session, when the catalog stores one.
    ///
    /// The default keeps lightweight in-memory catalogs source-compatible; the directory-backed
    /// implementation overrides it so a restart does not lose the workspace shown by the client.
    fn working_directory(&self, id: &str) -> Option<String> {
        self.session_header(id).and_then(|header| header.cwd)
    }

    /// Returns the creation preset recorded in the session header.
    fn agent_preset(&self, id: &str) -> Option<String> {
        self.session_header(id)
            .and_then(|header| header.agent_preset)
            .filter(|preset| !preset.is_empty())
    }

    /// Returns the durable creation time for a session, when the catalog records one.
    fn created_at(&self, id: &str) -> Option<u64> {
        self.session_header(id).map(|header| header.created_at)
    }

    /// Reads the durable millisecond timestamps recorded per event, when available.
    fn read_times(&self, _id: &str) -> BoxFut<Vec<Option<u64>>> {
        Box::pin(async { Vec::new() })
    }

    /// Optional full-text search over indexed events.
    ///
    /// `Ok(None)` means this catalog has no FTS backend — callers must fall back to scanning.
    /// `Ok(Some(hits))` is the authoritative hit list (possibly empty). Failures refuse rather than
    /// silently degrading to a full scan that could disagree with the index.
    fn search_text(
        &self,
        _text: &str,
        _session: Option<&str>,
        _limit: usize,
    ) -> BoxFut<Result<Option<Vec<TextSearchHit>>, RemoteError>> {
        Box::pin(async { Ok(None) })
    }

    /// Wakes a session stream after the catalog may have changed.
    ///
    /// Directory catalogs watch the log directory. A catalog without a native watcher returns
    /// `None`, and the stream keeps its bounded poll.
    fn changes(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        None
    }

    /// Persists the working directory selected when a session is created.
    ///
    /// Catalogs that do not persist placement may keep the default no-op because the caller still
    /// maintains its live placement index for the lifetime of the process.
    fn set_working_directory(&self, _id: &str, _cwd: &str) -> Result<(), RemoteError> {
        Ok(())
    }

    /// Opens the writable log for `id`, or `None` when no session has that id.
    ///
    /// The read methods return a *snapshot*; a prompt has to append to the live log, so it needs the
    /// handle rather than a copy of the events. Returning `None` rather than creating on demand is
    /// deliberate: prompting a session that does not exist should fail, not silently mint one.
    fn open(&self, _id: &str) -> Option<Arc<dyn crate::session::Session>> {
        None
    }

    /// Renames a session.
    ///
    /// A default that reports the gap rather than a compile error: a catalog backed by something other
    /// than a directory may not support titles, and forcing every implementation to stub it would make
    /// adding a catalog harder than adding a method.
    fn rename(&self, _id: &str, _title: &str) -> BoxFut<Result<String, RemoteError>> {
        Box::pin(async {
            Err(RemoteError::NotImplemented {
                namespace: "session".to_owned(),
                method: "rename".to_owned(),
            })
        })
    }

    /// The title a session was given, when it has one.
    ///
    /// `rename` writes a title and nothing could read it back, so a caller that wanted the existing label had to either
    /// guess from the log or reach into the directory layout. Guessing produced a copy titled with its first message
    /// when the session had been renamed, which is accurate about the conversation and wrong about the label.
    ///
    /// A default returning `None` rather than an error: a catalog with no titles has no title, and that is an answer.
    fn title(&self, _id: &str) -> BoxFut<Option<String>> {
        Box::pin(async { None })
    }

    /// Forks a session at an exact event sequence.
    ///
    /// A default that reports the gap rather than a compile error, for the same reason `rename` has
    /// one: a catalog backed by something other than a directory may not be able to copy a log.
    fn fork(&self, _id: &str, _at_seq: Option<u64>) -> BoxFut<Result<String, RemoteError>> {
        Box::pin(async {
            Err(RemoteError::NotImplemented {
                namespace: "session".to_owned(),
                method: "fork".to_owned(),
            })
        })
    }

    /// Deletes a session.
    fn delete(&self, _id: &str) -> BoxFut<Result<bool, RemoteError>> {
        Box::pin(async {
            Err(RemoteError::NotImplemented {
                namespace: "session".to_owned(),
                method: "delete".to_owned(),
            })
        })
    }
}

/// One durable history record, in the shape a client's page reader expects.
///
/// Upstream wraps each event in `{ type: 'event', event }` so a page can later carry non-event
/// records without a breaking change to the array's element type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionHistoryRecord {
    /// Always `event` today.
    #[serde(rename = "type")]
    pub kind: String,
    /// The durable event.
    pub event: SessionEvent,
}

impl SessionHistoryRecord {
    /// Wraps one event.
    #[must_use]
    pub fn event(event: SessionEvent) -> Self {
        Self {
            kind: "event".to_owned(),
            event,
        }
    }
}

/// One page of session history.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionEventsPage {
    /// Records in chronological order.
    pub records: Vec<SessionHistoryRecord>,
    /// Whether older records remain before this page.
    #[serde(rename = "hasMore")]
    pub has_more: bool,
    /// Inclusive sequence number of the last record, or 0 for an empty page.
    ///
    /// A client pins this to read a fixed cut later; without it a follow read would drift as new
    /// events arrive.
    pub cursor: u64,
}

/// The request to `session.page` and `session.events`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionPageRequest {
    /// Which session to read. Omitted on `session.follow` calls that pass `sessionId` directly.
    #[serde(default)]
    pub address: SessionAddress,
    /// Stop at this sequence, inclusive. Omitted means the current end.
    #[serde(
        rename = "throughSeq",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub through_seq: Option<u64>,
    /// Read records strictly before this sequence.
    #[serde(rename = "beforeSeq", default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<u64>,
    /// Maximum append-origin user and assistant messages to return.
    #[serde(
        rename = "maxMessages",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub max_messages: Option<usize>,
    /// Stop at a `turn/start` once both minima are met.
    #[serde(
        rename = "turnWindow",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub turn_window: Option<SessionTurnWindow>,
}

/// The turn-boundary stop rule the browser sends with a history page.
///
/// Upstream `SessionPageRequest['turnWindow']`. The page keeps walking until it has covered
/// `min_messages` messages and `min_turns` turns, then cuts on the `turn/start` that completed
/// the second minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurnWindow {
    /// Minimum append-origin user and assistant messages.
    #[serde(rename = "minMessages")]
    pub min_messages: usize,
    /// Minimum `turn/start` events the walk must cross.
    #[serde(rename = "minTurns")]
    pub min_turns: usize,
}

/// A durable session address.
///
/// Only the ordinary case is modelled. Upstream also addresses a subagent child by parent and child
/// id; this build has no such registry, so the variant is rejected as invalid arguments rather than
/// silently reading the wrong log.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionAddress {
    /// `session` for an ordinary session.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// The session id.
    #[serde(rename = "sessionId", default)]
    pub session_id: String,
}

fn default_kind() -> String {
    "session".to_owned()
}

/// The request to `session.create`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionCreateRequest {
    /// Working directory the session owns, when the client names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Identity to create, or a blank session to reuse.
    #[serde(rename = "sessionId", default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Preset the session runs.
    #[serde(
        rename = "agentPreset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_preset: Option<String>,
    /// Workspace the session joins. Exclusive with `cwd`.
    #[serde(
        rename = "workspaceId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
}

/// The request to `session.cancel`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionCancelRequest {
    /// Session whose running turn is cancelled.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Whether queued input survives. Upstream default is keep.
    #[serde(default, rename = "keepInbox", skip_serializing_if = "Option::is_none")]
    pub keep_inbox: Option<bool>,
}

/// What `session.cancel` returns.
///
/// `accepted` acknowledges the request, not its completion: cancellation lands at the next step
/// boundary, so a client that needs to know the turn actually stopped watches for `turn-ended`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionCancelValue {
    /// Always true; a refusal is an error, not a false.
    pub accepted: bool,
}

/// What `session.create` returns.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionCreateValue {
    /// The created or reused session.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Preset it runs, when one was requested.
    #[serde(
        rename = "agentPreset",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_preset: Option<String>,
}

/// A catalog backed by a directory of session logs.
///
/// The file name is the session id, which is what makes listing possible without opening every log
/// until a row is actually needed — the mtime supplies `updated_at` for free.
pub struct DirectoryCatalog {
    /// Directory holding `*.jsonl.zst` files.
    pub root: std::path::PathBuf,
    /// Wakes session streams after a log in `root` changes.
    changes: std::sync::Arc<tokio::sync::Notify>,
    /// The directory watch. Started on the first stream that asks for it.
    watch: std::sync::Mutex<Option<crate::workspace::native_watch::NativeWatcher>>,
}

impl DirectoryCatalog {
    /// Creates a catalog over `root`.
    #[must_use]
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            root: root.into(),
            changes: std::sync::Arc::new(tokio::sync::Notify::new()),
            watch: std::sync::Mutex::new(None),
        }
    }
}

/// The log path for `id`, refusing an id that would address another directory.
///
/// `SessionLayout` has enforced this since it was written and the catalog never used it: every method joined the root
/// directly, so `create("../escaped")` wrote outside the sessions directory and `read("../secret")` read a file that was
/// never a session. The check belongs on the path because that is the only place it cannot be forgotten.
fn log_path(root: &std::path::Path, id: &str) -> Result<std::path::PathBuf, RemoteError> {
    girder_core::session::layout::validate_id(id).map_err(|error| {
        RemoteError::InvalidArguments {
            namespace: "session".to_owned(),
            method: "id".to_owned(),
            message: error.to_string(),
        }
    })?;
    Ok(root.join(format!("{id}.jsonl.zst")))
}

impl SessionCatalog for DirectoryCatalog {
    fn changes(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        let mut slot = self
            .watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = crate::workspace::native_watch::NativeWatcher::watch(
                &self.root.to_string_lossy(),
                true,
                std::sync::Arc::clone(&self.changes),
            );
        }
        slot.is_some().then(|| std::sync::Arc::clone(&self.changes))
    }

    fn list(&self) -> BoxFut<Vec<SessionRecord>> {
        let root = self.root.clone();
        Box::pin(async move {
            let Ok(entries) = std::fs::read_dir(&root) else {
                // A missing directory is an empty catalog, not an error: a fresh install has no
                // sessions and the client should render an empty list.
                return Vec::new();
            };

            let mut records = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("zst") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                // `file_stem` on `a.jsonl.zst` yields `a.jsonl`; strip that too.
                // `strip_suffix`, not `trim_end_matches`: the latter strips repeatedly, so a session created as
                // `notes.jsonl` listed under `notes` and the row the UI rendered could not be opened.
                let id = id.strip_suffix(".jsonl").unwrap_or(id);
                // An archive is named `{id}.archive-{stamp}.jsonl.zst`, which satisfies the extension filter, so a listing
                // returned it as a session -- openable, countable, a phantom. It is discoverable as an archive; it is not
                // a conversation.
                if id.contains(".archive-") {
                    continue;
                }
                let updated_at = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |elapsed| {
                        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                    });

                // One bit per row: decoding every event of every session to decide `blank` is
                // O(sessions x events) of disk and zstd work. The summary only needs the flag.
                let blank = !crate::session::SessionStore::new(&path)
                    .has_user_message()
                    .unwrap_or(true);
                records.push(SessionRecord {
                    id: id.to_owned(),
                    updated_at,
                    blank,
                    events: Vec::new(),
                });
            }
            // Newest first: a list view shows recent activity before old.
            records.sort_by_key(|record| std::cmp::Reverse(record.updated_at));
            records
        })
    }

    fn read(&self, id: &str) -> BoxFut<Option<SessionRecord>> {
        // An unusable id is "no such session" rather than an error: the signature has no way to say why, and a caller
        // asking for `../etc/passwd` should get the same answer as one asking for a session that does not exist.
        let Ok(path) = log_path(&self.root, id) else {
            return Box::pin(async { None });
        };
        let id = id.to_owned();
        Box::pin(async move { read_record(&path, id) })
    }

    fn read_times(&self, id: &str) -> BoxFut<Vec<Option<u64>>> {
        let Ok(path) = log_path(&self.root, id) else {
            return Box::pin(async { Vec::new() });
        };
        Box::pin(async move {
            crate::session::SessionStore::new(path)
                .read_timed()
                .unwrap_or_default()
                .into_iter()
                .map(|(_, time)| time)
                .collect()
        })
    }

    fn session_header(&self, id: &str) -> Option<SessionHeaderMeta> {
        let log = log_path(&self.root, id).ok()?;
        if log.is_file()
            && std::fs::metadata(&log).is_ok_and(|metadata| metadata.len() > 0)
            && let Ok(restored) = crate::session::migration_chain::read_session_artifact(&log)
        {
            return Some(restored.header);
        }
        if let Ok(Some(value)) = crate::session::read_session_header(&log) {
            if let Ok(header) = serde_json::from_value(value) {
                return Some(header);
            }
        }
        let raw = std::fs::read_to_string(self.root.join(format!("{id}.header"))).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn store_session_header(
        &self,
        id: &str,
        header: &SessionHeaderMeta,
    ) -> Result<(), RemoteError> {
        let path = log_path(&self.root, id)?;
        if path.is_file() {
            let existing = crate::session::read_session_header(&path).ok().flatten();
            let document = durable_header(existing.as_ref(), header)?;
            crate::session::SessionStore::new(&path)
                .rewrite_header(&document)
                .map_err(|error| {
                    RemoteError::Failed(format!("cannot update session header: {error}"))
                })?;
        }
        let raw = serde_json::to_string(header).map_err(|error| {
            RemoteError::Failed(format!("cannot encode session header: {error}"))
        })?;
        std::fs::write(self.root.join(format!("{id}.header")), raw)
            .map_err(|error| RemoteError::Failed(format!("cannot persist session header: {error}")))
    }

    fn working_directory(&self, id: &str) -> Option<String> {
        let header = self.session_header(id).and_then(|header| header.cwd);
        let moved = log_path(&self.root, id).ok().and_then(|path| {
            crate::session::SessionStore::new(path)
                .read_all()
                .ok()
                .and_then(|events| {
                    events.into_iter().rev().find_map(|event| match event {
                        crate::session::SessionEvent::WorkspaceRootChange { cwd }
                            if crate::shell::working_dir::is_absolute(&cwd) =>
                        {
                            Some(cwd)
                        }
                        _ => None,
                    })
                })
        });
        moved.or(header).filter(|cwd| !cwd.is_empty())
    }

    fn set_working_directory(&self, id: &str, cwd: &str) -> Result<(), RemoteError> {
        let mut header = self.session_header(id).unwrap_or_default();
        header.cwd = Some(cwd.to_owned());
        self.store_session_header(id, &header)
    }

    /// Renames a session by writing a companion file beside its log.
    ///
    /// A companion rather than an event: a rename is not part of the conversation, and appending one to
    /// the log would make every history read carry a record the model never saw. The file is small
    /// enough that reading it per row costs nothing next to decoding a log.
    fn title(&self, id: &str) -> BoxFut<Option<String>> {
        let path = self.root.join(format!("{id}.title"));
        let log = log_path(&self.root, id).ok();
        let id = id.to_owned();
        Box::pin(async move {
            // A sidecar is a name a person stored. It wins over the fallback written into the log,
            // so a rename is what the list shows after it happens.
            if let Ok(raw) = tokio::fs::read_to_string(&path).await {
                let title = raw.trim().to_owned();
                if !title.is_empty() {
                    return Some(title);
                }
            }
            let Some(log) = log else {
                let _ = id;
                return None;
            };
            let Ok(events) = crate::session::SessionStore::new(log).read_all() else {
                return None;
            };
            events.into_iter().rev().find_map(|event| match event {
                crate::session::SessionEvent::SessionTitle { title, .. }
                    if !title.trim().is_empty() =>
                {
                    Some(title)
                }
                _ => None,
            })
        })
    }

    fn rename(&self, id: &str, title: &str) -> BoxFut<Result<String, RemoteError>> {
        let id = id.to_owned();
        let title = title.trim().to_owned();
        let log = match log_path(&self.root, &id) {
            Ok(path) => path,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let path = self.root.join(format!("{id}.title"));
        Box::pin(async move {
            if title.is_empty() {
                return Err(RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "rename".to_owned(),
                    message: "a title cannot be blank".to_owned(),
                });
            }
            if !log.is_file() {
                return Err(RemoteError::Failed(format!(
                    "session/not-found: session \"{id}\" not found"
                )));
            }
            std::fs::write(&path, title.as_bytes())
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            Ok(title)
        })
    }

    /// Forks a session at `at_seq`, or at the latest completed turn.
    ///
    /// The fork copies events up to and including the cut, so the new session replays exactly what the
    /// source had at that point. A cut inside a tool pair would produce a log whose `tool_use` has no
    /// answer, so the cut moves backwards to the nearest `turn/end` at or before the requested
    /// sequence.
    fn fork(&self, id: &str, at_seq: Option<u64>) -> BoxFut<Result<String, RemoteError>> {
        let source = match log_path(&self.root, id) {
            Ok(path) => path,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let id = id.to_owned();
        let root = self.root.clone();
        let source_header = self.session_header(&id);
        let source_cwd = self.working_directory(&id);
        Box::pin(async move {
            let Ok(events) = crate::session::read_session_file(&source) else {
                return Err(RemoteError::Failed(format!(
                    "session/not-found: session \"{id}\" not found"
                )));
            };

            let cut = if events.is_empty() {
                0
            } else {
                // `at_seq` uses either upstream's inclusive 0-based SessionSeq (`turn/end` index)
                // or a 1-based prefix count: scanning down from `min(seq, events.len() - 1)` keeps
                // both aligned on the exact turn boundary.
                let end_inclusive = match at_seq {
                    Some(seq) => usize::try_from(seq)
                        .unwrap_or(usize::MAX)
                        .min(events.len() - 1),
                    None => events.len() - 1,
                };
                (0..=end_inclusive)
                    .rev()
                    .find(|index| matches!(events.get(*index), Some(SessionEvent::TurnEnd { .. })))
                    .map_or(0, |index| index + 1)
            };

            let forked_id = format!("{id}-fork-{}", crate::schedule::now_millis());
            let target = root.join(format!("{forked_id}.jsonl.zst"));
            let mut header = source_header.unwrap_or_default();
            header.created_at = crate::now_millis();
            header.cwd = header.cwd.or(source_cwd);
            header.is_seeded = true;
            header.parent_session = None;
            header.origin = None;
            let mut header_value = serde_json::to_value(&header)
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            if let Some(object) = header_value.as_object_mut() {
                object.insert(
                    "type".to_owned(),
                    serde_json::Value::String("session".to_owned()),
                );
                object.insert("version".to_owned(), serde_json::Value::from(4_u64));
            }
            let store = crate::session::SessionStore::new(&target);
            store
                .touch_with_header(&header_value)
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            for event in events.into_iter().take(cut) {
                store
                    .append(&event)
                    .map_err(|error| RemoteError::Failed(error.to_string()))?;
            }
            Ok(forked_id)
        })
    }

    /// Deletes a session's log and its title.
    ///
    /// Returns whether anything was removed, so a client distinguishes a deletion from a no-op without
    /// an error. A missing title file is not a failure: most sessions never had one.
    fn delete(&self, id: &str) -> BoxFut<Result<bool, RemoteError>> {
        let log = match log_path(&self.root, id) {
            Ok(path) => path,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let title = self.root.join(format!("{id}.title"));
        let header = self.root.join(format!("{id}.header"));
        let cwd = self.root.join(format!("{id}.cwd"));
        let created = self.root.join(format!("{id}.created"));
        let id = id.to_owned();
        Box::pin(async move {
            let removed = match std::fs::remove_file(&log) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(RemoteError::Failed(error.to_string())),
            };
            // A title with no log is stale, so it goes either way.
            let _ = std::fs::remove_file(&title);
            let _ = std::fs::remove_file(&header);
            let _ = std::fs::remove_file(&cwd);
            let _ = std::fs::remove_file(&created);
            if removed {
                crate::session::notify_session_disposed(&id);
            }
            Ok(removed)
        })
    }

    fn open(&self, id: &str) -> Option<Arc<dyn crate::session::Session>> {
        // An id that names something outside the directory opens nothing, for the same reason `read` answers `None`.
        let path = log_path(&self.root, id).ok()?;
        // Only an existing session opens: a prompt to an unknown id must fail, not mint a log.
        path.is_file().then(|| {
            Arc::new(crate::session::SessionStore::new(path)) as Arc<dyn crate::session::Session>
        })
    }

    fn create(&self, id: &str) -> BoxFut<Result<SessionRecord, RemoteError>> {
        self.create_with_header(
            id,
            SessionHeaderMeta {
                created_at: crate::now_millis(),
                ..SessionHeaderMeta::default()
            },
        )
    }

    fn create_with_header(
        &self,
        id: &str,
        header: SessionHeaderMeta,
    ) -> BoxFut<Result<SessionRecord, RemoteError>> {
        let path = match log_path(&self.root, id) {
            Ok(path) => path,
            Err(error) => return Box::pin(async move { Err(error) }),
        };
        let id = id.to_owned();
        Box::pin(async move {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    RemoteError::Failed(format!("cannot create session dir: {error}"))
                })?;
            }

            // Existence check and creation must not race: two creates of the same id would both see
            // "absent", both append a `TurnStart`, and leave a fresh session holding two turns.
            // Measured before this guard: 8 concurrent creates left 8 events instead of 1.
            //
            // `create_new` makes the check atomic at the filesystem: exactly one writer wins, and
            // the losers fall through to reading what the winner wrote.
            let mut header = serde_json::to_value(&header).map_err(|error| {
                RemoteError::Failed(format!("cannot encode session header: {error}"))
            })?;
            if let Some(object) = header.as_object_mut() {
                object.insert(
                    "type".to_owned(),
                    serde_json::Value::String("session".to_owned()),
                );
                object.insert("version".to_owned(), serde_json::Value::from(4_u64));
            }
            crate::session::SessionStore::new(&path)
                .touch_with_header(&header)
                .map_err(|error| RemoteError::Failed(format!("cannot create session: {error}")))?;

            read_record(&path, id).ok_or_else(|| {
                RemoteError::Failed("the session disappeared while being created".to_owned())
            })
        })
    }
}

/// The log header a reader will see after a metadata update.
///
/// Fields already stored in the log stay unless this update names them. `type` and `version` are
/// put back even when the sidecar shape omitted them, because that is what makes the first line a
/// header rather than an event.
fn durable_header(
    existing: Option<&serde_json::Value>,
    header: &SessionHeaderMeta,
) -> Result<serde_json::Value, RemoteError> {
    let mut object = existing
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    let patch = serde_json::to_value(header)
        .map_err(|error| RemoteError::Failed(format!("cannot encode session header: {error}")))?;
    if let Some(patch) = patch.as_object() {
        for (key, value) in patch {
            object.insert(key.clone(), value.clone());
        }
    }
    object.insert(
        "type".to_owned(),
        serde_json::Value::String("session".to_owned()),
    );
    object.insert("version".to_owned(), serde_json::Value::from(4_u64));
    Ok(serde_json::Value::Object(object))
}

/// Reads one session log from disk, or `None` when the file is absent.
///
/// A free function rather than a method so the returned future owns everything it touches: a method
/// taking `&self` would tie the future to the borrow, and the trait's `BoxFut` is `'static`.
fn read_record(path: &std::path::Path, id: String) -> Option<SessionRecord> {
    if !path.is_file() {
        return None;
    }
    let events = crate::session::read_session_file(path).unwrap_or_default();
    let updated_at = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let blank = !events
        .iter()
        .any(|event| matches!(event, SessionEvent::UserMessage { .. }));
    Some(SessionRecord {
        id,
        updated_at,
        blank,
        events,
    })
}

/// Methods the upstream `session` namespace defines that this build does not implement.
///
/// One list, referenced by every registry constructor. Two copies drifted the moment a method was
/// added — the entry stayed in one list while disappearing from the other, and the only symptom was
/// a `NOT_IMPLEMENTED` answer for a method that existed.
/// Session methods this build declares but does not implement.
///
/// Every name here must be genuinely absent: an implemented method listed as a gap makes a client show
/// "not implemented" for something that works. Three names were removed from this list the moment they
/// were implemented (`projections`, `rename`, `delete`) and two more (`selectModel`, `modelCatalog`)
/// when the route table gave them something to answer with.
/// Session methods this build declares but does not implement.
///
/// Every name here must be genuinely absent. `fork` was on this list for several rounds after it was implemented, and
/// nothing noticed because `dispatch` prefers a handler: a client reading the declaration would have shown "not
/// implemented" for a method that works. The list is a promise about what is missing, so a name that works is a lie
/// even when the behaviour is right.
/// Session methods this build declares but does not implement.
///
/// `search` was here while `session_query_rpc` implemented it: the module registered the method somewhere else entirely
/// and this list was never told, so a client reading the declaration would have shown "not implemented" for a method the
/// server never exposed either. Both halves were wrong, and neither test could see it because the drift test only
/// checked the methods the session core registers.
/// Methods this build declares but does not implement.
///
/// Empty: `stream` was the last one and it now answers with frames. The constant stays because the declaration machinery
/// is what turns a missing method into a named `NOT_IMPLEMENTED` rather than an `UNKNOWN_METHOD` that reads as a client
/// bug, and the next gap will want it.
const UNIMPLEMENTED_SESSION_METHODS: &[&str] = &[];

/// Registers the `session.*` methods this build implements.
///
/// The unimplemented ones are declared so a client gets `NOT_IMPLEMENTED` with a name rather than
/// `UNKNOWN_METHOD`, which would read as a client bug.
#[allow(
    clippy::needless_pass_by_value,
    reason = "the Arc is cloned into a method closure, so ownership is the point"
)]
pub fn register_session_methods(registry: &mut RemoteRegistry, catalog: &Arc<dyn SessionCatalog>) {
    register_session_core(registry, catalog, None, None);
    // No runtime, so a prompt cannot actually run a turn: the handler acknowledges and does nothing.
    register_prompt(registry);
}

/// Registers every `session.*` method, given whatever the caller can supply.
///
/// One function rather than a list repeated in each constructor. Seven times a method was added to one
/// path and forgotten in another -- `rename`, `delete`, `fork`, both model methods, `attachment` -- and
/// a test caught it each time. The test was doing work the structure should have done, and this is that
/// structure.
fn register_session_core(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
) {
    let places = Arc::new(std::sync::Mutex::new(
        crate::session::workspace::Index::new(),
    ));
    let attachments = runtime.and_then(|r| r.attachments().cloned());
    let staged = runtime.and_then(|r| r.staged_uploads().cloned());
    register_list(registry, catalog, runtime, &places);
    register_create(registry, catalog, &places, None, bus, None);
    register_history_with_attachments(registry, catalog, attachments.as_ref());
    register_follow_with_attachments(
        registry,
        catalog,
        &places,
        runtime.map(|runtime| runtime.assistant()),
        attachments.as_ref(),
    );
    register_rename(registry, catalog);
    register_fork(registry, catalog, bus);
    if let Some(store) = &attachments {
        register_attachment_method(registry, store);
    } else {
        register_attachment_method(registry, &Arc::new(crate::attachment::MemoryStore::new()));
    }
    if let (Some(store), Some(staged)) = (&attachments, &staged) {
        crate::attachment::rpc::register_file_uploads_method(registry, catalog, store, staged);
    }

    match runtime {
        Some(runtime) => {
            register_prompt_with_runtime(registry, catalog, runtime);
            register_cancel(registry, runtime);
        }
        None => {
            // Declared rather than omitted: a client distinguishes "this build cannot" from "no such
            // method", and the two call for different handling.
            registry.declare_unimplemented("session", &["cancel"]);
        }
    }

    registry.declare_unimplemented("session", UNIMPLEMENTED_SESSION_METHODS);

    // Every constructor gets the command surface: a slash command is available wherever a session is, and a
    // deployment that could list sessions but not run a command would be a strange half.
    //
    // The registry is populated before it is registered. An empty registry behind a working `command.list` is a surface
    // that answers "no commands" to every client, which is indistinguishable from a broken one.
    let commands = Arc::new(crate::interaction::commands::Registry::new());
    register_command_methods(registry, &commands);
}

/// Whether one list or search row may be returned to `peer`.
///
/// No mounted policy means every row is visible: upstream `allows` is true when the call has no
/// invocation. A mounted policy is asked for this session id alone. Kind-wide grants still cover a
/// concrete id; a grant for one id does not cover another. Per-binding `condition` scripts are not
/// modeled — [`crate::api::remote_follow::DirectoryPolicy`] grant match is the equivalent.
pub(crate) fn session_row_visible(
    slot: &std::sync::RwLock<Option<std::sync::Arc<dyn crate::guard::access::Policy>>>,
    peer: &str,
    action: &str,
    session_id: &str,
) -> bool {
    let guard = slot.read().unwrap_or_else(|error| error.into_inner());
    let Some(policy) = guard.as_ref() else {
        return true;
    };
    let request = crate::guard::access::Request {
        peer: peer.to_owned(),
        method: action.replace('/', "."),
        access: crate::guard::access::Access::Read,
        resources: vec![crate::guard::access::Resource::new("session", session_id)],
    };
    policy.decide(&request).is_allowed()
}

/// Registers `session.list`.
fn register_list(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
) {
    register_list_with_archive(registry, catalog, runtime, places, None);
}

fn register_list_with_archive(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    archive: Option<&Arc<dyn crate::session::lifecycle_rpc::ArchiveStore>>,
) {
    let shared: Arc<dyn SessionCatalog> = Arc::clone(catalog);
    let runtime = runtime.cloned();
    let places = Arc::clone(places);
    let archive = archive.cloned();
    let projections = crate::session::projection_setup::assemble().ok();
    let policy = registry.access_policy_slot();
    registry.register("session", "list", move |call| {
        let catalog: Arc<dyn SessionCatalog> = Arc::clone(&shared);
        let runtime = runtime.clone();
        let places = Arc::clone(&places);
        let projections = projections.clone();
        let archive = archive.clone();
        let policy = std::sync::Arc::clone(&policy);
        Box::pin(async move {
            // `session.list` takes an empty request upstream; a null or missing body is the common
            // case, so it is accepted rather than rejected as invalid arguments.
            let _: Option<Value> = if call.args.is_null() {
                None
            } else {
                Some(call.args)
            };

            let mut records = catalog.list().await;
            if let Some(archive) = &archive {
                crate::session::lifecycle_rpc::retain_visible(&mut records, archive.as_ref());
            }
            let mut items = Vec::with_capacity(records.len());
            for record in records {
                if !session_row_visible(&policy, &call.peer, "session/list", &record.id) {
                    continue;
                }
                // `from_record`, not `from_events`: `list` deliberately leaves `events` empty, so reading them here
                // reported every session as blank -- a conversation with seven messages listed as unused. The
                // constructor written for this case existed and had no caller.
                let mut summary = SessionSummary::from_record(&record);
                // Upstream: `agentAvailable` is a live agent on this session; `running` is that
                // agent's status. An attached agent can be idle or in maintenance without a turn.
                if let Some(agent) = runtime
                    .as_ref()
                    .and_then(|runtime| runtime.live_agent(&record.id))
                {
                    summary.agent_available = true;
                    summary.running = agent.phase() == crate::AgentPhase::Running;
                }
                if let Some(header) = catalog.session_header(&record.id) {
                    summary.cwd = header.cwd.clone();
                    summary.parent_session_id = header.parent_session.clone();
                    summary.origin = header.origin.clone();
                    summary.created_at = Some(header.created_at);
                    summary.agent_preset = header.agent_preset.clone();
                    summary.is_seeded = Some(header.is_seeded);
                    summary.delegation_depth = Some(header.delegation_depth);
                }
                summary.cwd = summary.cwd.or_else(|| recorded_cwd(&places, &record.id));
                if let Some(registry) = &projections {
                    if let Some(full) = catalog.read(&record.id).await {
                        let times = catalog.read_times(&record.id).await;
                        let directory = catalog.working_directory(&record.id);
                        let mut projected =
                            crate::session::projection_setup::project_summary_with_times(
                                registry,
                                &full.events,
                                &times,
                            )
                            .with_header_directory(directory.as_deref())
                            .with_header_preset(catalog.agent_preset(&record.id).as_deref())
                            .with_selected_preset(&record.id)
                            .with_live_goal(&record.id);
                        if let Some(ending) =
                            crate::session::top::continuable_failure_seq(&full.events)
                        {
                            projected.values.insert(
                                "conversationContinuation".to_owned(),
                                serde_json::json!(ending),
                            );
                        }
                        if !projected.values.is_empty() {
                            summary.projections = Some(SessionProjectionHints {
                                kind: "cached".to_owned(),
                                as_of_seq: projected.as_of,
                                values: projected.values,
                            });
                        }
                    }
                }
                // The list row reads `projections.values.title` as a string. The folded title unit
                // keeps `{title, source}` for the next event, which the browser ignores.
                if let Some(hints) = summary.projections.as_mut() {
                    if let Some(text) = hints.values.get("title").and_then(title_text) {
                        hints
                            .values
                            .insert("title".to_owned(), serde_json::Value::String(text));
                    }
                }
                if let Some(title) = catalog
                    .title(&record.id)
                    .await
                    .filter(|title| !title.is_empty())
                {
                    let hints = summary
                        .projections
                        .get_or_insert_with(|| SessionProjectionHints {
                            kind: "cached".to_owned(),
                            as_of_seq: 0,
                            values: std::collections::BTreeMap::new(),
                        });
                    hints
                        .values
                        .insert("title".to_owned(), serde_json::Value::String(title));
                }
                items.push(summary);
            }
            serde_json::to_value(SessionListValue { items })
                .map_err(|error| RemoteError::Failed(error.to_string()))
        })
    });
}

/// Registers `session.create`.
fn register_create(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
    archive: Option<&Arc<dyn crate::session::lifecycle_rpc::ArchiveStore>>,
) {
    let shared: Arc<dyn SessionCatalog> = Arc::clone(catalog);
    let places = Arc::clone(places);
    let workspaces = workspaces.cloned();
    let bus = bus.cloned();
    let archive = archive.cloned();
    registry.register("session", "create", move |call| {
        let catalog: Arc<dyn SessionCatalog> = Arc::clone(&shared);
        let places = Arc::clone(&places);
        let workspaces = workspaces.clone();
        let bus = bus.clone();
        let archive = archive.clone();
        Box::pin(async move {
            let request: SessionCreateRequest = parse_args("session", "create", call.args)?;
            let place = create_place(&request, workspaces.as_ref())?;
            let id = match request.session_id.filter(|id| !id.trim().is_empty()) {
                Some(requested) => {
                    if let Some(existing) = catalog.read(&requested).await {
                        let header = catalog.session_header(&existing.id);
                        if header.as_ref().and_then(|h| h.origin.as_deref()) == Some("subagent") {
                            return Err(RemoteError::Failed(format!(
                                "session/agent-busy: session `{}` is a subagent session; use subagent delivery",
                                existing.id
                            )));
                        }
                        if let Some(req_cwd) = place.as_deref() {
                            if let Some(existing_cwd) =
                                header.as_ref().and_then(|h| h.cwd.as_deref())
                            {
                                let req_canon = crate::e2b::tool_io::session_cwd_spelling(
                                    std::path::Path::new(req_cwd),
                                );
                                let ex_canon = crate::e2b::tool_io::session_cwd_spelling(
                                    std::path::Path::new(existing_cwd),
                                );
                                if req_canon != ex_canon {
                                    return Err(create_invalid(format!(
                                        "session `{}` belongs to `{existing_cwd}`, not `{req_cwd}`",
                                        existing.id
                                    )));
                                }
                            }
                        }
                        let is_blank = !existing.events.iter().any(|event| {
                            matches!(
                                event,
                                SessionEvent::TurnStart { .. } | SessionEvent::UserMessage { .. }
                            )
                        });
                        let not_archived = archive
                            .as_ref()
                            .is_none_or(|store| !store.is_archived(&existing.id));
                        let in_workspace = match (
                            request
                                .workspace_id
                                .as_deref()
                                .filter(|id| !id.trim().is_empty()),
                            workspaces.as_ref(),
                        ) {
                            (Some(ws_id), Some(wss)) => wss.get(ws_id).is_some_and(|w| {
                                w.session_ids.iter().any(|sid| sid == &existing.id)
                            }),
                            _ => true,
                        };
                        if is_blank && not_archived && in_workspace {
                            existing.id
                        } else {
                            mint_session_id()
                        }
                    } else {
                        requested
                    }
                }
                None => mint_session_id(),
            };

            let header = SessionHeaderMeta {
                created_at: crate::now_millis(),
                cwd: place.clone(),
                agent_preset: request.agent_preset.clone(),
                ..SessionHeaderMeta::default()
            };
            let existed = catalog.read(&id).await.is_some();
            let record = catalog.create_with_header(&id, header).await?;
            if !existed {
                if let Some(bus) = bus {
                    let mut summary = SessionSummary::from_record(&record);
                    if let Some(header) = catalog.session_header(&id) {
                        summary.cwd = header.cwd.clone();
                        summary.parent_session_id = header.parent_session.clone();
                        summary.origin = header.origin.clone();
                        summary.created_at = Some(header.created_at);
                        summary.agent_preset = header.agent_preset.clone();
                        summary.is_seeded = Some(header.is_seeded);
                        summary.delegation_depth = Some(header.delegation_depth);
                    }
                    bus.emit::<crate::core::runtime::SessionAdded>((summary,));
                    crate::session::notify_session_created(&bus, &id);
                }
            }
            if let Some(cwd) = place {
                remember_place(&places, &id, &cwd);
                if let Some(workspace_id) =
                    request.workspace_id.as_deref().filter(|id| !id.is_empty())
                {
                    if let Some(workspaces) = &workspaces {
                        let _ = workspaces.attach_session(workspace_id, &id, crate::now_millis());
                    }
                }
            }
            serde_json::to_value(SessionCreateValue {
                session_id: id,
                agent_preset: request.agent_preset,
            })
            .map_err(|error| RemoteError::Failed(error.to_string()))
        })
    });
}

/// Rebinds `session.list`, `session.create`, and `session.follow` to one place index.
///
/// The first registration keeps its own index. A server that also has a workspace registry calls
/// this so a created session, its list row, and its follow header name the same directory.
pub fn bind_session_places(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
) {
    bind_session_places_with_bus(registry, catalog, places, workspaces, runtime, None);
}

/// Rebinds session methods and publishes list lifecycle events on `bus`.
pub fn bind_session_places_with_bus(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
) {
    bind_session_places_with_bus_and_archive(
        registry, catalog, places, workspaces, runtime, bus, None,
    );
}

/// Rebinds session methods, lifecycle events, and archived-row filtering.
pub fn bind_session_places_with_bus_and_archive(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
    archive: Option<&Arc<dyn crate::session::lifecycle_rpc::ArchiveStore>>,
) {
    let attachments = runtime.and_then(|r| r.attachments().cloned());
    register_list_with_archive(registry, catalog, runtime, places, archive);
    register_create(registry, catalog, places, workspaces, bus, archive);
    register_fork_with_workspaces(registry, catalog, places, workspaces, bus);
    register_follow_with_attachments(
        registry,
        catalog,
        places,
        runtime.map(|runtime| runtime.assistant()),
        attachments.as_ref(),
    );
}

fn create_invalid(message: impl Into<String>) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: "session".to_owned(),
        method: "create".to_owned(),
        message: message.into(),
    }
}

fn create_place(
    request: &SessionCreateRequest,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
) -> Result<Option<String>, RemoteError> {
    let workspace_id = request
        .workspace_id
        .as_deref()
        .filter(|id| !id.trim().is_empty());
    let cwd = request.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty());
    if workspace_id.is_some() && cwd.is_some() {
        return Err(create_invalid(
            "session.create accepts workspaceId or cwd, not both",
        ));
    }
    if let Some(id) = workspace_id {
        let Some(workspaces) = workspaces else {
            return Err(RemoteError::Failed(format!(
                "workspace/not-found: Workspace \"{id}\" not found"
            )));
        };
        let Some(workspace) = workspaces.get(id) else {
            return Err(RemoteError::Failed(format!(
                "workspace/not-found: Workspace \"{id}\" not found"
            )));
        };
        let path = workspace.path.to_string_lossy().into_owned();
        crate::session::workspace::WorkspaceId::from_path(&path)
            .map_err(|error| create_invalid(error.to_string()))?;
        return Ok(Some(path));
    }
    if let Some(cwd) = cwd {
        crate::session::workspace::WorkspaceId::from_path(cwd)
            .map_err(|error| create_invalid(error.to_string()))?;
        return Ok(Some(cwd.to_owned()));
    }
    Ok(None)
}

fn remember_place(
    places: &std::sync::Mutex<crate::session::workspace::Index>,
    session_id: &str,
    cwd: &str,
) {
    let Ok(workspace) = crate::session::workspace::WorkspaceId::from_path(cwd) else {
        return;
    };
    places
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .associate(crate::session::workspace::Association {
            session: session_id.to_owned(),
            workspace,
            at_ms: crate::now_millis(),
        });
}

fn recorded_cwd(
    places: &std::sync::Mutex<crate::session::workspace::Index>,
    session_id: &str,
) -> Option<String> {
    places
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .workspace_of(session_id)
        .map(|workspace| workspace.as_str().to_owned())
}

/// Mints a session id from the current time.
fn mint_session_id() -> String {
    // A millisecond is not a unit of uniqueness: two conversations opened in the same one collided, and `create` is
    // deliberately idempotent per id, so the second was silently merged into the first -- two chats in one log, no error
    // anywhere. The counter is what makes two creates in one millisecond two sessions.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // The timestamp first so ids sort by creation time, the counter after so they stay distinct. Zero-padded to a fixed
    // width because a sortable id has to be lexically sortable too.
    format!("session-{now}-{seq:06}")
}

/// Registers `session.page` and `session.events`.
///
/// Two names, one read: upstream keeps both because `page` is deprecated but still called by
/// existing clients, and dropping it would break them for no gain.
fn register_history_with_attachments(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    attachments: Option<&Arc<crate::attachment::FileStore>>,
) {
    for method in ["page", "events"] {
        let shared: Arc<dyn SessionCatalog> = Arc::clone(catalog);
        let attachments = attachments.cloned();
        registry.register("session", method, move |call| {
            let catalog: Arc<dyn SessionCatalog> = Arc::clone(&shared);
            let attachments = attachments.clone();
            Box::pin(async move {
                let request: SessionPageRequest = parse_args("session", method, call.args)?;
                if request.address.kind != "session" {
                    return Err(RemoteError::InvalidArguments {
                        namespace: "session".to_owned(),
                        method: method.to_owned(),
                        message: format!(
                            "address kind `{}` is not supported; only `session` is",
                            request.address.kind
                        ),
                    });
                }
                if request.address.session_id.trim().is_empty() {
                    return Err(RemoteError::InvalidArguments {
                        namespace: "session".to_owned(),
                        method: method.to_owned(),
                        message: "`address.sessionId` is required".to_owned(),
                    });
                }

                let Some(record) = catalog.read(&request.address.session_id).await else {
                    // An unknown session is an empty page, not an error: a client opening a session
                    // another host deleted should render nothing rather than a failure banner.
                    return Ok(empty_history_page());
                };

                let page = history_slice(&record.events, &request).map_err(history_remote_error)?;
                let times = catalog.read_times(&request.address.session_id).await;
                let fallback_time = (record.updated_at > 0).then_some(record.updated_at);
                Ok(history_value_with_attachments(
                    &request.address.session_id,
                    &record.events,
                    &times,
                    fallback_time,
                    &page,
                    attachments.as_deref(),
                ))
            })
        });
    }
}

/// Registers `session.follow` as the live stream the Web client opens.
///
/// The first frame is the opening snapshot. Later frames are durable events that land after that
/// cursor. The stream stays open until the client cancels it.
/// Registers `session.stream`, which answers with frames rather than one value.
///
/// The transport has no stream mode, so this is a bounded batch of frames the client can ask for again from the last seq
/// it saw. That is the honest shape: a method that claimed to push and instead returned one array would be a different
/// wire contract with the same name, which is what this build refused to do while it was unimplemented.
///
fn register_follow_with_attachments(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    assistant: Option<&std::sync::Arc<crate::core::assistant_live::AssistantHub>>,
    attachments: Option<&Arc<crate::attachment::FileStore>>,
) {
    let catalog: Arc<dyn SessionCatalog> = Arc::clone(catalog);
    let places = Arc::clone(places);
    let assistant = assistant.cloned();
    let attachments = attachments.cloned();
    let projections = crate::session::projection_setup::assemble()
        .expect("built-in session projections have unique keys");
    registry.register_stream("session", "follow", move |open| {
        let catalog: Arc<dyn SessionCatalog> = Arc::clone(&catalog);
        let places = Arc::clone(&places);
        let projections = Arc::clone(&projections);
        let assistant = assistant.clone();
        let attachments = attachments.clone();
        Box::pin(async move {
            let args = call_fields(&open.call.args).clone();
            let Some(session_id) = follow_session_id(&args) else {
                let _ = open
                    .fail(RemoteError::InvalidArguments {
                        namespace: "session".to_owned(),
                        method: "follow".to_owned(),
                        message:
                            "`address.sessionId` or subagent `address.childSessionId` is required"
                                .to_owned(),
                    })
                    .await;
                return;
            };
            let history_request: SessionPageRequest = match serde_json::from_value(args.clone()) {
                Ok(request) => request,
                Err(error) => {
                    let _ = open
                        .fail(RemoteError::InvalidArguments {
                            namespace: "session".to_owned(),
                            method: "follow".to_owned(),
                            message: error.to_string(),
                        })
                        .await;
                    return;
                }
            };
            if let Err(error) = validate_history_window(&history_request) {
                let _ = open.fail(history_remote_error(error)).await;
                return;
            }
            let assistant = if args.get("assistantStream") == Some(&Value::Bool(true)) {
                assistant
            } else {
                None
            };
            let mut cursor = 0_u64;
            let mut opened = false;
            let mut sent_revision = 0_u64;
            let mut uplink_open = true;
            let assistant_notify = assistant.as_ref().map(|hub| hub.notifier());
            loop {
                if open.cancel.is_cancelled() {
                    return;
                }
                let assistant_wait = assistant_notify.as_ref().map(|notify| notify.notified());
                tokio::pin!(assistant_wait);
                if let Some(waiting) = assistant_wait.as_mut().as_pin_mut() {
                    waiting.enable();
                }
                let catalog_notify = catalog.changes();
                let catalog_wait = catalog_notify.as_ref().map(|notify| notify.notified());
                tokio::pin!(catalog_wait);
                if let Some(waiting) = catalog_wait.as_mut().as_pin_mut() {
                    waiting.enable();
                }
                if let Some(record) = catalog.read(&session_id).await {
                    let times = catalog.read_times(&session_id).await;
                    if !opened {
                        let page = match history_slice(&record.events, &history_request) {
                            Ok(page) => page,
                            Err(error) => {
                                let _ = open.fail(history_remote_error(error)).await;
                                return;
                            }
                        };
                        // `session.follow` uses the upstream SessionSeq space: the first event
                        // is seq 0 and an empty log is cursor -1.
                        cursor = u64::try_from(record.events.len()).unwrap_or(u64::MAX);
                        let wire_cursor = record
                            .events
                            .len()
                            .checked_sub(1)
                            .and_then(|index| u64::try_from(index).ok())
                            .map_or(-1_i64, |seq| i64::try_from(seq).unwrap_or(i64::MAX));
                        let records = ordered_page_seqs(&session_id, &page)
                            .into_iter()
                            .filter_map(|seq| {
                                let mut wire =
                                    session_wire_record_at_time(&record.events, &times, seq)?;
                                hydrate_wire_record(&mut wire, attachments.as_deref());
                                Some(wire)
                            })
                            .collect::<Vec<_>>();
                        let facts = session_projection_facts(catalog.as_ref(), &session_id);
                        let mut projected =
                            crate::session::projection_setup::project_with_times_cached(
                                &projections,
                                &facts,
                                0,
                                &record.events,
                                &times,
                            )
                            .with_header_directory(
                                catalog.working_directory(&session_id).as_deref(),
                            )
                            .with_header_preset(catalog.agent_preset(&session_id).as_deref())
                            .with_selected_preset(&session_id)
                            .with_live_goal(&session_id);
                        if let Some(ending) =
                            crate::session::top::continuable_failure_seq(&record.events)
                        {
                            projected.values.insert(
                                "conversationContinuation".to_owned(),
                                serde_json::json!(ending),
                            );
                        }
                        if let Some(title) = catalog
                            .title(&session_id)
                            .await
                            .filter(|title| !title.is_empty())
                        {
                            projected
                                .values
                                .insert("title".to_owned(), serde_json::Value::String(title));
                        }
                        let stored = catalog.session_header(&session_id);
                        let mut header = serde_json::json!({
                            "version": 4,
                            "id": session_id,
                            "createdAt": stored
                                .as_ref()
                                .map(|header| header.created_at)
                                .unwrap_or(record.updated_at),
                            "isSeeded": stored.as_ref().is_some_and(|header| header.is_seeded),
                            "delegationDepth": stored
                                .as_ref()
                                .map(|header| header.delegation_depth)
                                .unwrap_or(0),
                        });
                        if let Some(cwd) = stored
                            .as_ref()
                            .and_then(|header| header.cwd.clone())
                            .or_else(|| recorded_cwd(&places, &session_id))
                        {
                            header["cwd"] = serde_json::Value::String(cwd);
                        }
                        if let Some(parent) = stored
                            .as_ref()
                            .and_then(|header| header.parent_session.clone())
                        {
                            header["parentSession"] = serde_json::Value::String(parent);
                        }
                        if let Some(origin) =
                            stored.as_ref().and_then(|header| header.origin.clone())
                        {
                            header["origin"] = serde_json::Value::String(origin);
                        }
                        if let Some(preset) = stored
                            .as_ref()
                            .and_then(|header| header.agent_preset.clone())
                        {
                            header["agentPreset"] = serde_json::Value::String(preset);
                        }
                        let mut snapshot = serde_json::json!({
                            "type": "snapshot",
                            "header": header,
                            "cursor": wire_cursor,
                            "records": records,
                            "hasMore": page.has_more,
                            "projections": {
                                "asOfSeq": projected.as_of,
                                "values": projected.values,
                            },
                        });
                        sent_revision = attach_assistant_baseline(
                            &mut snapshot,
                            &args,
                            assistant.as_ref(),
                            &session_id,
                        );
                        if !open.push(snapshot).await {
                            return;
                        }
                        opened = true;
                    } else {
                        if !forward_follow_progress(
                            &open,
                            assistant.as_ref(),
                            &session_id,
                            &mut sent_revision,
                            &record.events,
                            &times,
                            &mut cursor,
                            attachments.as_deref(),
                        )
                        .await
                        {
                            return;
                        }
                    }
                } else if !opened {
                    // Upstream session.follow fails the stream for a missing session
                    // (`session/not-found`) instead of inventing an empty snapshot that a
                    // stale browser link would render as a brand-new conversation.
                    let _ = open
                        .fail(RemoteError::Failed(format!(
                            "session/not-found: no session named `{session_id}`"
                        )))
                        .await;
                    return;
                } else if !forward_follow_progress(
                    &open,
                    assistant.as_ref(),
                    &session_id,
                    &mut sent_revision,
                    &[],
                    &[],
                    &mut cursor,
                    attachments.as_deref(),
                )
                .await
                {
                    return;
                }
                tokio::select! {
                    () = open.cancel.cancelled() => return,
                    incoming = open.uplink.recv(), if uplink_open => {
                        match incoming {
                            Ok(Some(_)) => {}
                            Ok(None) => uplink_open = false,
                            Err(_) => return,
                        }
                    }
                    () = async {
                        if let Some(wait) = assistant_wait.as_mut().as_pin_mut() {
                            wait.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {}
                    () = async {
                        if let Some(wait) = catalog_wait.as_mut().as_pin_mut() {
                            wait.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {}
                    () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                }
            }
        })
    });
}

/// Adds the assistant baseline when the Web client opted into live output.
///
/// The browser opens every session with `assistantStream: true` and refuses a snapshot that omits
/// the baseline. An idle hub is revision 0 with the attempt field absent. A generation already in
/// progress reports that revision and the chunks the late follower has to fold in itself.
fn attach_assistant_baseline(
    snapshot: &mut Value,
    args: &Value,
    assistant: Option<&std::sync::Arc<crate::core::assistant_live::AssistantHub>>,
    session_id: &str,
) -> u64 {
    if args.get("assistantStream") != Some(&Value::Bool(true)) {
        return 0;
    }
    let baseline = assistant
        .map(|hub| hub.baseline(session_id))
        .unwrap_or_else(|| serde_json::json!({ "revision": 0 }));
    let revision = baseline
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    snapshot["assistantStream"] = baseline;
    revision
}

/// Forwards one follow iteration while preserving assistant attempt boundaries.
///
/// A committed end carries the durable sequence that must be visible before it. Processing one
/// end at a time also keeps an older end ahead of a later attempt's start when a tool turn
/// produces several model attempts before the follower wakes up.
async fn forward_follow_progress(
    open: &StreamOpen,
    assistant: Option<&std::sync::Arc<crate::core::assistant_live::AssistantHub>>,
    session_id: &str,
    sent: &mut u64,
    durable: &[SessionEvent],
    times: &[Option<u64>],
    cursor: &mut u64,
    attachments: Option<&crate::attachment::FileStore>,
) -> bool {
    let Some(hub) = assistant else {
        return push_follow_events(open, durable, times, cursor, None, attachments).await;
    };

    let frames = hub.frames_after(session_id, *sent);
    let mut index = 0;
    loop {
        while index < frames.len() {
            let frame = &frames[index];
            let kind = frame
                .get("frame")
                .and_then(|frame| frame.get("type"))
                .and_then(Value::as_str);
            if kind == Some("end") {
                break;
            }
            if !push_assistant_frame(open, frame, sent).await {
                return false;
            }
            index += 1;
        }
        if index == frames.len() {
            return push_follow_events(open, durable, times, cursor, None, attachments).await;
        }

        let end = &frames[index];
        let ready = assistant_end_is_durable(end, durable);
        let until = end
            .get("frame")
            .and_then(|frame| frame.get("outcome"))
            .filter(|outcome| outcome.get("kind").and_then(Value::as_str) == Some("committed"))
            .and_then(|outcome| outcome.get("seq").and_then(Value::as_u64));
        if !push_follow_events(open, durable, times, cursor, until, attachments).await {
            return false;
        }
        if !ready {
            return true;
        }
        if !push_assistant_frame(open, end, sent).await {
            return false;
        }
        index += 1;
    }
}

async fn push_follow_events(
    open: &StreamOpen,
    events: &[SessionEvent],
    times: &[Option<u64>],
    cursor: &mut u64,
    until: Option<u64>,
    attachments: Option<&crate::attachment::FileStore>,
) -> bool {
    let len = u64::try_from(events.len()).unwrap_or(u64::MAX);
    let requested_end = until.and_then(|seq| seq.checked_add(1)).unwrap_or(len);
    let end = requested_end.min(len);
    let start = usize::try_from((*cursor).min(end)).unwrap_or(usize::MAX);
    let end_index = usize::try_from(end).unwrap_or(events.len());
    for (offset, _event) in events.iter().enumerate().take(end_index).skip(start) {
        let seq = u64::try_from(offset).unwrap_or(u64::MAX);
        let Some(mut frame) = session_wire_record_at_time(events, times, seq) else {
            continue;
        };
        hydrate_wire_record(&mut frame, attachments);
        if !open.push(frame).await {
            return false;
        }
    }
    *cursor = end;
    true
}

async fn push_assistant_frame(open: &StreamOpen, frame: &Value, sent: &mut u64) -> bool {
    if let Some(revision) = frame
        .get("frame")
        .and_then(|frame| frame.get("revision"))
        .and_then(Value::as_u64)
    {
        *sent = (*sent).max(revision);
    }
    open.push(frame.clone()).await
}

fn assistant_end_is_durable(frame: &Value, durable: &[SessionEvent]) -> bool {
    let Some(outcome) = frame.get("frame").and_then(|frame| frame.get("outcome")) else {
        return false;
    };
    if outcome.get("kind").and_then(Value::as_str) != Some("committed") {
        return true;
    }
    let Some(seq) = outcome.get("seq").and_then(Value::as_u64) else {
        return false;
    };
    durable
        .get(usize::try_from(seq).unwrap_or(usize::MAX))
        .is_some_and(|event| matches!(event, SessionEvent::AssistantMessage { .. }))
}

fn follow_session_id(args: &Value) -> Option<String> {
    let address = args.get("address");
    let kind = address
        .and_then(|a| a.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind == "subagent" {
        if let Some(id) = address
            .and_then(|a| a.get("childSessionId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    address
        .and_then(|a| a.get("sessionId"))
        .and_then(Value::as_str)
        .or_else(|| args.get("sessionId").and_then(Value::as_str))
        .or_else(|| {
            address
                .and_then(|a| a.get("childSessionId"))
                .and_then(Value::as_str)
        })
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// One `{ type: "event", event }` record whose event is a `SessionWireEvent`.
///
/// Surface events carry `surfaceOp: "append"`. `user/message` puts the message itself in `data`.
/// `tool/call` publishes `callId`, and `tool/result` publishes `message.source.callId` plus
/// `message.isError`, which is how the chat panel joins a call to its result. Every other type
/// keeps its typed fields in `data`. The sequence is the upstream zero-based `SessionSeq`. The
/// compact event enum does not store a timestamp, so the wire time is the wall clock at
/// serialization: a client that subtracts `time` from now otherwise shows a 1970 start and a
/// multi-century tool timer. Returns `None` when the event cannot be serialized.
/// Fills an image block's attachment object.
///
/// A string id is the old log shape: the sidecar supplies every field. An object already on the
/// log keeps its fields, and the sidecar fills only the ones the log omitted. A missing sidecar
/// leaves a logged object untouched and a bare id as a string.
fn hydrate_image_attachment(
    block: &mut serde_json::Map<String, Value>,
    store: &crate::attachment::FileStore,
) {
    let Some(attachment) = block.get("attachment").cloned() else {
        return;
    };
    let (id, mut logged) = match attachment {
        Value::String(id) => (id, serde_json::Map::new()),
        Value::Object(record) => {
            let id = record
                .get("attachmentId")
                .or_else(|| record.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            (id, record)
        }
        _ => return,
    };
    if id.is_empty() {
        return;
    }
    let Some(meta) = store.image_meta(&id) else {
        if !logged.is_empty() {
            if !logged.contains_key("attachmentId") {
                logged.insert("attachmentId".to_owned(), Value::String(id));
            }
            block.insert("attachment".to_owned(), Value::Object(logged));
        }
        return;
    };
    let fill = |record: &mut serde_json::Map<String, Value>, key: &str, value: Value| {
        let missing = match record.get(key) {
            None | Some(Value::Null) => true,
            _ => false,
        };
        if missing {
            record.insert(key.to_owned(), value);
        }
    };
    fill(&mut logged, "attachmentId", Value::String(meta.id));
    fill(&mut logged, "mediaType", Value::String(meta.media_type));
    fill(&mut logged, "bytes", Value::from(meta.bytes));
    fill(&mut logged, "width", Value::from(meta.width.unwrap_or(1)));
    fill(&mut logged, "height", Value::from(meta.height.unwrap_or(1)));
    if !logged.contains_key("originalDimensions")
        && let (Some(width), Some(height)) = (meta.original_width, meta.original_height)
    {
        logged.insert(
            "originalDimensions".to_owned(),
            serde_json::json!({ "width": width, "height": height }),
        );
    }
    if !logged.contains_key("name")
        && let Some(name) = meta.name
    {
        logged.insert("name".to_owned(), Value::String(name));
    }
    block.insert("attachment".to_owned(), Value::Object(logged));
}

pub fn hydrate_wire_blocks(content: &mut Value, store: &crate::attachment::FileStore) {
    let Some(blocks) = content.as_array_mut() else {
        return;
    };
    for block in blocks {
        let Some(obj) = block.as_object_mut() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "image" {
            hydrate_image_attachment(obj, store);
        } else if kind == "file"
            && let Some(id) = obj
                .get("attachment")
                .and_then(Value::as_str)
                .map(str::to_owned)
            && let Some(file) = store.fetch_file(&id)
        {
            let mut att = serde_json::Map::new();
            att.insert("attachmentId".to_owned(), Value::String(file.id));
            if !file.name.is_empty() {
                att.insert("name".to_owned(), Value::String(file.name));
            }
            att.insert("bytes".to_owned(), Value::from(file.bytes));
            obj.insert("attachment".to_owned(), Value::Object(att));
        }
    }
}

pub fn hydrate_wire_record(record: &mut Value, store: Option<&crate::attachment::FileStore>) {
    let Some(store) = store else {
        return;
    };
    let data = if let Some(ev) = record.get_mut("event") {
        ev.get_mut("data")
    } else {
        record.get_mut("data")
    };
    let Some(data) = data.and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(content) = data.get_mut("content") {
        hydrate_wire_blocks(content, store);
    }
    if let Some(content) = data.get_mut("message").and_then(|m| m.get_mut("content")) {
        hydrate_wire_blocks(content, store);
    }
}

pub fn session_wire_record(event: &SessionEvent, seq: u64) -> Option<Value> {
    session_wire_record_with_location(event, seq, None, None)
}

/// Serializes one event with the turn/step coordinates recovered from its surrounding log.
///
/// The compact durable variants intentionally do not duplicate these coordinates. The browser
/// session protocol does duplicate them on assistant and tool records, so page/follow callers use
/// this helper at the boundary.
pub fn session_wire_record_at(events: &[SessionEvent], seq: u64) -> Option<Value> {
    let index = usize::try_from(seq).ok()?;
    session_wire_record_at_index(events, index, seq)
}

/// Serializes one event using its historical durable millisecond timestamp when available.
pub fn session_wire_record_at_time(
    events: &[SessionEvent],
    times: &[Option<u64>],
    seq: u64,
) -> Option<Value> {
    let index = usize::try_from(seq).ok()?;
    let time_ms = times.get(index).copied().flatten();
    session_wire_record_at_index_time(events, index, seq, time_ms)
}

/// Serializes an event by its log index while allowing the caller to retain another wire sequence
/// space, as `session.observeEvent` does.
pub fn session_wire_record_at_index(
    events: &[SessionEvent],
    index: usize,
    seq: u64,
) -> Option<Value> {
    session_wire_record_at_index_time(events, index, seq, None)
}

/// Serializes an event by log index with an explicit optional durable timestamp.
pub fn session_wire_record_at_index_time(
    events: &[SessionEvent],
    index: usize,
    seq: u64,
    time_ms: Option<u64>,
) -> Option<Value> {
    let event = events.get(index)?;
    session_wire_record_with_location(event, seq, event_location(events, index), time_ms)
}

fn wire_time_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn session_wire_record_with_location(
    event: &SessionEvent,
    seq: u64,
    location: Option<(u64, u64)>,
    time_ms: Option<u64>,
) -> Option<Value> {
    let mut value = serde_json::to_value(event).ok()?;
    let object = value.as_object_mut()?;
    let event_type = object.remove("type")?.as_str()?.to_owned();
    let mut data =
        camelize_known_wire_fields(browser_event_data(&event_type, std::mem::take(object)));
    if let Some((turn, step)) = location {
        if matches!(
            event_type.as_str(),
            "assistant/message" | "tool/call" | "tool/result"
        ) {
            if let Some(data) = data.as_object_mut() {
                data.insert("turn".to_owned(), Value::from(turn));
                data.insert("step".to_owned(), Value::from(step));
            }
        }
    }
    let mut wire = serde_json::Map::new();
    wire.insert("type".to_owned(), Value::String(event_type.clone()));
    wire.insert("seq".to_owned(), Value::from(seq));
    wire.insert(
        "time".to_owned(),
        Value::from(time_ms.unwrap_or_else(wire_time_millis)),
    );
    wire.insert("data".to_owned(), data);
    if matches!(
        event_type.as_str(),
        "system/message"
            | "developer/message"
            | "user/message"
            | "assistant/message"
            | "tool/result"
    ) {
        wire.insert("surfaceOp".to_owned(), Value::String("append".to_owned()));
    }
    Some(serde_json::json!({
        "type": "event",
        "event": Value::Object(wire),
    }))
}

fn event_location(events: &[SessionEvent], target: usize) -> Option<(u64, u64)> {
    let mut turn = None;
    let mut step = None;
    for (index, event) in events.iter().enumerate() {
        match event {
            SessionEvent::TurnStart { turn: next } => {
                turn = Some(*next);
                step = None;
            }
            SessionEvent::StepStart {
                turn: event_turn,
                step: event_step,
            } => {
                turn = Some(*event_turn);
                step = Some(*event_step);
            }
            _ => {}
        }
        if index == target {
            return turn.zip(step);
        }
    }
    None
}

/// The `data` object the browser conversation nodes read.
///
/// The stored event keeps Girder's compact field names. This rewrite is only for the follow and
/// page records: a tool card matches `tool/call.data.callId` to
/// `tool/result.data.message.source.callId`, and a failed result is `message.isError`.
fn browser_event_data(event_type: &str, mut object: serde_json::Map<String, Value>) -> Value {
    if event_type == "user/message" {
        return object
            .remove("message")
            .unwrap_or_else(|| Value::Object(object));
    }
    if event_type == "assistant/message" {
        // The browser settles a step only when the message carries the attempt's stream.
        // This build stores the assembled message, so the stream is the empty record list.
        object
            .entry("stream")
            .or_insert_with(|| Value::Array(Vec::new()));
        return Value::Object(object);
    }
    if event_type == "tool/call" {
        if let Some(id) = object.remove("id") {
            object.insert("callId".to_owned(), id);
        }
        return Value::Object(object);
    }
    if event_type == "tool/result" {
        let id = object.remove("id").unwrap_or(Value::Null);
        let content = object
            .remove("content")
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let is_error = object
            .remove("is_error")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let error = object.remove("error");
        let meta = object.remove("meta");
        let mut data = serde_json::json!({
            "message": {
                "id": id,
                "role": "tool",
                "source": { "kind": "tool", "callId": id },
                "toolCallId": id,
                "isError": is_error,
                "content": content,
            }
        });
        if let Some(error) = error.filter(|value| !value.is_null()) {
            data["error"] = error;
        }
        if let Some(meta) = meta.filter(|value| !value.is_null()) {
            data["meta"] = meta;
        }
        return data;
    }
    Value::Object(object)
}

/// Rename fields whose Rust representation is intentionally snake case but whose session protocol
/// representation is camel case.
///
/// This is deliberately a small allow-list instead of a recursive snake-case converter: arbitrary
/// JSON in message content and request headers belongs to its producer and must not be rewritten
/// merely because it happens to contain an underscore.
fn camelize_known_wire_fields(value: Value) -> Value {
    match value {
        Value::Array(values) => {
            Value::Array(values.into_iter().map(camelize_known_wire_fields).collect())
        }
        Value::Object(mut object) => {
            for (key, child) in &mut object {
                // These values are producer-owned JSON. Their internal keys are not session
                // envelope fields, even when they happen to contain an underscore.
                if matches!(
                    key.as_str(),
                    "content" | "data" | "header" | "task" | "replay_state"
                ) {
                    continue;
                }
                let current = std::mem::take(child);
                *child = camelize_known_wire_fields(current);
            }
            for (from, to) in [
                ("call_id", "callId"),
                ("replay_state", "replayState"),
                ("context_window", "contextWindow"),
                ("message_seqs", "messageSeqs"),
                ("input_tokens", "inputTokens"),
                ("output_tokens", "outputTokens"),
                ("is_error", "isError"),
                ("message_id", "messageId"),
                ("created_at", "createdAt"),
                ("updated_at", "updatedAt"),
            ] {
                if let Some(value) = object.remove(from) {
                    object.insert(to.to_owned(), value);
                }
            }
            Value::Object(object)
        }
        scalar => scalar,
    }
}

/// How many events one `session.follow` poll returns.
///
/// 64: a poll that returned thousands would make one frame enormous and the next poll empty, which reads as a stall.
pub const FOLLOW_LIMIT: usize = 64;

/// Registers `session.prompt`.
fn register_prompt(registry: &mut RemoteRegistry) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        std::sync::Arc<PromptReceipt>,
    >::new()));
    registry.register("session", "prompt", move |call| {
        let seen = std::sync::Arc::clone(&seen);
        Box::pin(async move {
            let request = admit_prompt(call_fields(&call.args))?;
            let Some((key, receipt, owner)) = begin_prompt(&seen, &request) else {
                return prompt_value(1);
            };
            if !owner {
                return prompt_result_value(wait_prompt(receipt).await);
            }
            // This build has no agent registry to attach to, so the prompt is accepted and
            // acknowledged rather than run. Returning an error would be worse: a client would retry
            // a call the harness has genuinely received.
            finish_prompt(&seen, &key, &receipt, Ok(1), true);
            prompt_result_value(Ok(1))
        })
    });
}

/// One prompt after the browser `content` parts, or the local `text` field, have been read.
struct AdmittedPrompt {
    session_id: String,
    #[allow(dead_code)]
    text: String,
    request_id: Option<String>,
    #[allow(dead_code)]
    delivery: PromptDelivery,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptDelivery {
    /// `{ sessionId, text }` with no `mode`. A busy session refuses this.
    Legacy,
    /// Wait for the running turn, then answer.
    Queue,
    /// Join the running turn at the next model step.
    Steer,
}

fn prompt_invalid(message: impl Into<String>) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: "session".to_owned(),
        method: "prompt".to_owned(),
        message: message.into(),
    }
}

fn prompt_value(turn: u64) -> Result<Value, RemoteError> {
    serde_json::to_value(SessionPromptValue {
        accepted: true,
        turn,
    })
    .map_err(|error| RemoteError::Failed(error.to_string()))
}

fn prompt_result_value(result: Result<u64, String>) -> Result<Value, RemoteError> {
    result.map_or_else(|error| Err(RemoteError::Failed(error)), prompt_value)
}

/// Reads a `session.prompt` payload.
///
/// The browser sends `{ requestId, sessionId, mode, content, clientTimeZone }`. `content` is a list
/// of text, image, and file parts. This build runs a single text prompt, so text parts are joined
/// and an image or file is refused instead of being dropped. `mode` is `queue` or `steer`. An idle
/// session starts a turn for either. A busy session queues `queue` for the next turn and inserts
/// `steer` at the next model step. A prompt without `mode` still refuses a busy session.
/// `clientTimeZone` is accepted and not stored: the message source has no time-zone field yet.
/// Callers that still send `{ sessionId, text }` keep working.
fn admit_prompt(args: &Value) -> Result<AdmittedPrompt, RemoteError> {
    let delivery = match args.get("mode") {
        None => PromptDelivery::Legacy,
        Some(Value::String(mode)) if mode == "queue" => PromptDelivery::Queue,
        Some(Value::String(mode)) if mode == "steer" => PromptDelivery::Steer,
        Some(Value::String(mode)) => {
            return Err(prompt_invalid(format!(
                "`mode` must be `queue` or `steer`, got `{mode}`"
            )));
        }
        Some(_) => return Err(prompt_invalid("`mode` must be `queue` or `steer`")),
    };
    let session_id = args
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| prompt_invalid("`sessionId` is required"))?
        .to_owned();
    if let Some(content) = args.get("content") {
        let parts = content
            .as_array()
            .ok_or_else(|| prompt_invalid("`content` must be an array of parts"))?;
        let mut texts = Vec::new();
        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = part
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| prompt_invalid("a text part needs `text`"))?;
                    texts.push(text);
                }
                Some(other) => {
                    return Err(prompt_invalid(format!(
                        "part type `{other}` needs an attachment store this build does not have"
                    )));
                }
                None => return Err(prompt_invalid("a content part needs `type`")),
            }
        }
        let text = texts.join("\n");
        if text.trim().is_empty() {
            return Err(prompt_invalid("`text` must not be empty"));
        }
        let request_id = args
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| prompt_invalid("`requestId` is required"))?;
        return Ok(AdmittedPrompt {
            session_id,
            text,
            request_id: Some(request_id),
            delivery,
        });
    }
    let text = args.get("text").and_then(Value::as_str).unwrap_or("");
    if text.trim().is_empty() {
        return Err(prompt_invalid("`text` must not be empty"));
    }
    let request_id = args
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    Ok(AdmittedPrompt {
        session_id,
        text: text.to_owned(),
        request_id,
        delivery,
    })
}

fn prompt_key(request: &AdmittedPrompt) -> Option<String> {
    request
        .request_id
        .as_ref()
        .map(|id| format!("{}\u{0}{id}", request.session_id))
}

struct PromptReceipt {
    result: std::sync::Mutex<Option<Result<u64, String>>>,
    notify: tokio::sync::Notify,
}

fn begin_prompt(
    seen: &std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<PromptReceipt>>>,
    request: &AdmittedPrompt,
) -> Option<(String, std::sync::Arc<PromptReceipt>, bool)> {
    let key = prompt_key(request)?;
    let mut seen = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(receipt) = seen.get(&key) {
        return Some((key, std::sync::Arc::clone(receipt), false));
    }
    let receipt = new_prompt_receipt();
    seen.insert(key.clone(), std::sync::Arc::clone(&receipt));
    Some((key, receipt, true))
}

fn new_prompt_receipt() -> std::sync::Arc<PromptReceipt> {
    std::sync::Arc::new(PromptReceipt {
        result: std::sync::Mutex::new(None),
        notify: tokio::sync::Notify::new(),
    })
}

async fn wait_prompt(receipt: std::sync::Arc<PromptReceipt>) -> Result<u64, String> {
    loop {
        let notified = receipt.notify.notified();
        if let Some(result) = receipt
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return result;
        }
        notified.await;
    }
}

fn finish_prompt(
    seen: &std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<PromptReceipt>>>,
    key: &str,
    receipt: &std::sync::Arc<PromptReceipt>,
    result: Result<u64, String>,
    retain: bool,
) {
    let is_error = result.is_err();
    *receipt
        .result
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
    receipt.notify.notify_waiters();
    if is_error && !retain {
        let mut entries = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries
            .get(key)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, receipt))
        {
            entries.remove(key);
        }
    }
}

/// Builds a registry with every method this build implements, without a runtime.
///
/// Test-only. A production caller wants [`registry_with_runtime`]: without a runtime,
/// `session.prompt` acknowledges and never runs a turn, which is a lie to a client that then waits
/// for output. Exposing this publicly invited exactly that mistake, so it is not public.
#[must_use]
#[allow(
    clippy::needless_pass_by_value,
    reason = "the Arc is cloned into a method closure, so ownership is the point"
)]
pub fn default_registry(catalog: Arc<dyn SessionCatalog>) -> RemoteRegistry {
    let mut registry = RemoteRegistry::new();
    register_session_methods(&mut registry, &catalog);
    registry
}

/// Builds a registry whose `session.prompt` really runs a turn.
///
/// Without a runtime, prompt acknowledges and does nothing — the honest answer for a build with no
/// agent, but a lie to a client that then waits for output. With one, the prompt starts a loop and
/// its steps arrive on the bus.
#[allow(
    clippy::needless_pass_by_value,
    reason = "both Arcs are cloned into method closures, so ownership is the point"
)]
#[must_use]
pub fn registry_with_runtime(
    catalog: Arc<dyn SessionCatalog>,
    runtime: Arc<crate::core::runtime::AgentRuntime>,
) -> RemoteRegistry {
    // No route table, so this path serves no model methods and declares them gaps: a caller without
    // routes cannot answer a model question, and a picker that listed nothing would be worse than an
    // honest gap. A caller that has routes uses `registry_with_routes`.
    let mut registry = RemoteRegistry::new();
    register_session_core(&mut registry, &catalog, Some(&runtime), None);
    registry.declare_unimplemented("session", &["modelCatalog", "selectModel"]);
    registry
}

/// Builds a registry whose model methods read a route table.
///
/// The catalogue and the selection check both need the routes; a registry built without them would
/// offer a model picker that lists nothing and accepts nothing.
#[must_use]
pub fn registry_with_routes(
    catalog: &Arc<dyn SessionCatalog>,
    runtime: &Arc<crate::core::runtime::AgentRuntime>,
    routes: &Arc<crate::llm::providers::RouteRegistry>,
) -> RemoteRegistry {
    let mut registry = RemoteRegistry::new();
    register_session_core(&mut registry, catalog, Some(runtime), None);
    register_model_catalog(&mut registry, routes);
    register_select_model_with_sessions(&mut registry, routes, Some(catalog), Some(runtime));
    registry
}

/// Registers `session.cancel`.
///
/// Returns `accepted: true` even when no turn was running. Upstream's contract is an acknowledgement,
/// and a client that cancelled a turn which had just finished should not see an error for winning
/// the race.
fn register_cancel(
    registry: &mut RemoteRegistry,
    runtime: &Arc<crate::core::runtime::AgentRuntime>,
) {
    let runtime = Arc::clone(runtime);
    registry.register("session", "cancel", move |call| {
        let runtime = Arc::clone(&runtime);
        Box::pin(async move {
            let request: SessionCancelRequest = parse_args("session", "cancel", call.args)?;
            if request.session_id.trim().is_empty() {
                return Err(RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "cancel".to_owned(),
                    message: "`sessionId` is required".to_owned(),
                });
            }

            // The boolean is intentionally dropped: "nothing was running" is not a failure. The
            // alternative — reporting it — would make a client handle a race it cannot act on.
            let keep_inbox = request.keep_inbox.unwrap_or(true);
            let _cancelled = runtime.cancel_with(&request.session_id, keep_inbox);

            serde_json::to_value(SessionCancelValue { accepted: true })
                .map_err(|error| RemoteError::Failed(error.to_string()))
        })
    });
}

/// Registers `session.prompt` against a live runtime.
fn register_prompt_with_runtime(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    runtime: &Arc<crate::core::runtime::AgentRuntime>,
) {
    let catalog: Arc<dyn SessionCatalog> = Arc::clone(catalog);
    let runtime = Arc::clone(runtime);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        String,
        std::sync::Arc<PromptReceipt>,
    >::new()));
    registry.register("session", "prompt", move |call| {
        let catalog: Arc<dyn SessionCatalog> = Arc::clone(&catalog);
        let runtime = Arc::clone(&runtime);
        let seen = std::sync::Arc::clone(&seen);
        Box::pin(async move {
            let args = call_fields(&call.args);
            let parsed = admit_prompt_request(args, runtime.attachments().is_some())?;
            let (key, receipt, owner) =
                begin_prompt_key(&seen, &parsed.session_id, parsed.request_id.as_deref())
                    .unwrap_or_else(|| (String::new(), new_prompt_receipt(), true));
            if !owner {
                return prompt_result_value(wait_prompt(receipt).await);
            }

            let outcome = dispatch_live_prompt(&catalog, &runtime, parsed).await;
            match outcome {
                Ok(turn) => {
                    finish_prompt(&seen, &key, &receipt, Ok(turn), false);
                    prompt_value(turn)
                }
                Err(error) => {
                    finish_prompt(&seen, &key, &receipt, Err(error.to_string()), false);
                    Err(error)
                }
            }
        })
    });
}

enum PromptPartInput {
    Text(String),
    InlineImage {
        media_type: String,
        data: String,
        name: Option<String>,
    },
    ImageReceipt(String),
    FileReceipt(String),
}

struct ParsedPromptRequest {
    session_id: String,
    request_id: Option<String>,
    delivery: PromptDelivery,
    parts: Option<Vec<PromptPartInput>>,
    legacy_text: Option<String>,
    client_time_zone: Option<String>,
}

pub(crate) fn canonical_client_time_zone(raw: &str) -> Option<String> {
    if raw == "UTC" {
        return Some("UTC".to_owned());
    }
    if raw.is_empty() || raw.trim() != raw || raw == "Etc/Unknown" {
        return None;
    }
    let mut segments = raw.split('/');
    let first = segments.next()?;
    if !first.starts_with(|c: char| c.is_ascii_alphabetic())
        || !first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'.' | b'-'))
    {
        return None;
    }
    let rest: Vec<&str> = segments.collect();
    if rest.is_empty() {
        return None;
    }
    for seg in &rest {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'.' | b'-'))
        {
            return None;
        }
    }
    let zoneinfo = std::path::Path::new("/usr/share/zoneinfo");
    if zoneinfo.is_dir() {
        let candidate = zoneinfo.join(raw);
        let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
            return None;
        };
        if meta.file_type().is_symlink()
            && let Ok(canon) = std::fs::canonicalize(&candidate)
            && let Ok(canon_root) = std::fs::canonicalize(zoneinfo)
            && let Ok(rel) = canon.strip_prefix(&canon_root)
            && let Some(rel_str) = rel.to_str()
            && rel_str != "Etc/Unknown"
            && rel_str.contains('/')
        {
            return Some(rel_str.to_owned());
        }
        if !candidate.exists() {
            return None;
        }
    }
    Some(raw.to_owned())
}

fn admit_prompt_request(
    args: &Value,
    supports_attachments: bool,
) -> Result<ParsedPromptRequest, RemoteError> {
    let delivery = match args.get("mode") {
        None => PromptDelivery::Legacy,
        Some(Value::String(mode)) if mode == "queue" => PromptDelivery::Queue,
        Some(Value::String(mode)) if mode == "steer" => PromptDelivery::Steer,
        Some(Value::String(mode)) => {
            return Err(prompt_invalid(format!(
                "`mode` must be `queue` or `steer`, got `{mode}`"
            )));
        }
        Some(_) => return Err(prompt_invalid("`mode` must be `queue` or `steer`")),
    };
    let session_id = args
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| prompt_invalid("`sessionId` is required"))?
        .to_owned();
    let client_time_zone = match args.get("clientTimeZone") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let Some(canonical) = canonical_client_time_zone(raw) else {
                return Err(RemoteError::Failed(
                    "session/invalid-time-zone: clientTimeZone must be UTC or a valid IANA Area/Location name".to_owned(),
                ));
            };
            Some(canonical)
        }
        Some(_) => {
            return Err(RemoteError::Failed(
                "session/invalid-time-zone: clientTimeZone must be a string".to_owned(),
            ));
        }
    };

    if let Some(content) = args.get("content") {
        let arr = content
            .as_array()
            .ok_or_else(|| prompt_invalid("`content` must be an array of parts"))?;
        let request_id = args
            .get("requestId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| prompt_invalid("`requestId` is required"))?;
        let mut parts = Vec::with_capacity(arr.len());
        let mut has_content = false;
        for part in arr {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = part
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| prompt_invalid("a text part needs `text`"))?;
                    if !text.trim().is_empty() {
                        has_content = true;
                    }
                    parts.push(PromptPartInput::Text(text.to_owned()));
                }
                Some("image") => {
                    if !supports_attachments {
                        return Err(prompt_invalid(
                            "part type `image` needs an attachment store this build does not have",
                        ));
                    }
                    has_content = true;
                    if let Some(receipt_id) = part.get("receiptId").and_then(Value::as_str) {
                        if receipt_id.trim().is_empty() {
                            return Err(prompt_invalid("image `receiptId` must not be empty"));
                        }
                        parts.push(PromptPartInput::ImageReceipt(receipt_id.to_owned()));
                    } else {
                        let media_type =
                            part.get("mediaType")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    prompt_invalid("image part needs `mediaType` or `receiptId`")
                                })?;
                        let data = part
                            .get("data")
                            .and_then(Value::as_str)
                            .ok_or_else(|| prompt_invalid("image part needs `data`"))?;
                        let name = match part.get("name") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(s)) if s.trim().is_empty() => None,
                            Some(Value::String(s)) => Some(s.clone()),
                            Some(_) => return Err(prompt_invalid("image `name` must be a string")),
                        };
                        parts.push(PromptPartInput::InlineImage {
                            media_type: media_type.to_owned(),
                            data: data.to_owned(),
                            name,
                        });
                    }
                }
                Some("file") => {
                    if !supports_attachments {
                        return Err(prompt_invalid(
                            "part type `file` needs an attachment store this build does not have",
                        ));
                    }
                    let receipt_id = part
                        .get("receiptId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .ok_or_else(|| prompt_invalid("file part needs `receiptId`"))?;
                    has_content = true;
                    parts.push(PromptPartInput::FileReceipt(receipt_id.to_owned()));
                }
                Some(other) => {
                    return Err(prompt_invalid(format!("unsupported part type `{other}`")));
                }
                None => return Err(prompt_invalid("a content part needs `type`")),
            }
        }
        if !arr.is_empty() && !has_content {
            return Err(RemoteError::Failed(
                "gateway/bad-request: prompt content must include non-whitespace text or an attachment".to_owned(),
            ));
        }
        return Ok(ParsedPromptRequest {
            session_id,
            request_id: Some(request_id),
            delivery,
            parts: Some(parts),
            legacy_text: None,
            client_time_zone,
        });
    }

    let text = args.get("text").and_then(Value::as_str).unwrap_or("");
    if text.trim().is_empty() {
        return Err(prompt_invalid("`text` must not be empty"));
    }
    let request_id = args
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    Ok(ParsedPromptRequest {
        session_id,
        request_id,
        delivery,
        parts: None,
        legacy_text: Some(text.to_owned()),
        client_time_zone,
    })
}

fn begin_prompt_key(
    seen: &std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<PromptReceipt>>>,
    session_id: &str,
    request_id: Option<&str>,
) -> Option<(String, std::sync::Arc<PromptReceipt>, bool)> {
    let request_id = request_id?;
    let key = format!("{session_id}\u{0}{request_id}");
    let mut seen = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(receipt) = seen.get(&key) {
        return Some((key, std::sync::Arc::clone(receipt), false));
    }
    let receipt = new_prompt_receipt();
    seen.insert(key.clone(), std::sync::Arc::clone(&receipt));
    Some((key, receipt, true))
}

fn find_persisted_prompt_turn(
    events: &[SessionEvent],
    live_agent: Option<&crate::core::agent::Agent>,
    request_id: &str,
) -> Option<u64> {
    // Only person prompts / retries mint turns. Runtime-context snapshots are user-role rows
    // with a different source kind and must not inflate this counter.
    let mut count = 0_u64;
    for event in events {
        if let SessionEvent::UserMessage { message } = event {
            let matched = match &message.source {
                crate::session::message::MessageSource::User {
                    form: None, rpc_id, ..
                }
                | crate::session::message::MessageSource::Retry { rpc_id, .. } => {
                    count = count.saturating_add(1);
                    rpc_id.as_deref() == Some(request_id)
                }
                _ => false,
            };
            if matched {
                return Some(count);
            }
        }
    }
    if let Some(agent) = live_agent {
        let inbox = agent.inbox_state();
        for (offset, msg) in inbox
            .next_turn()
            .iter()
            .chain(inbox.next_step().iter())
            .enumerate()
        {
            let matched = match &msg.source {
                crate::session::message::MessageSource::User {
                    form: None, rpc_id, ..
                }
                | crate::session::message::MessageSource::Retry { rpc_id, .. } => {
                    rpc_id.as_deref() == Some(request_id)
                }
                _ => false,
            };
            if matched {
                return Some(count.saturating_add(u64::try_from(offset + 1).unwrap_or(1)));
            }
        }
    }
    None
}

fn session_accepts_images(
    runtime: &crate::core::runtime::AgentRuntime,
    events: &[SessionEvent],
) -> (bool, Option<String>) {
    let selection = events.iter().rev().find_map(|event| match event {
        SessionEvent::ModelSelection { selection } => Some(selection.clone()),
        _ => None,
    });
    let Some(routes) = runtime.routes() else {
        return (true, selection.map(|s| s.model));
    };
    let (provider, model) = match selection {
        Some(sel) => (sel.provider, Some(sel.model)),
        None => {
            let default_provider = routes
                .names()
                .into_iter()
                .next()
                .unwrap_or_else(|| "deepseek".to_owned());
            (default_provider, None)
        }
    };
    if let Ok((_route, info)) = routes.resolve(&provider, model.as_deref()) {
        let accepts = info
            .input_modalities
            .iter()
            .any(|m| matches!(m, crate::llm::providers::Modality::Image));
        return (accepts, Some(info.id.clone()));
    }
    (true, model)
}

async fn dispatch_live_prompt(
    catalog: &Arc<dyn SessionCatalog>,
    runtime: &Arc<crate::core::runtime::AgentRuntime>,
    parsed: ParsedPromptRequest,
) -> Result<u64, RemoteError> {
    let Some(session) = catalog.open(&parsed.session_id) else {
        return Err(RemoteError::Failed(format!(
            "session/not-found: no session named `{}`",
            parsed.session_id
        )));
    };
    let events = session.replay().await.unwrap_or_default();
    if let Some(req_id) = parsed.request_id.as_deref()
        && let Some(existing) = find_persisted_prompt_turn(
            &events,
            runtime.live_agent(&parsed.session_id).as_deref(),
            req_id,
        )
    {
        return Ok(existing);
    }

    if let Some(parts) = parsed.parts {
        if parts.is_empty() {
            if parsed.delivery != PromptDelivery::Queue {
                return Err(RemoteError::Failed(
                    "session/agent-busy: generation continuation is unavailable (NO_CONTINUABLE_FAILURE_OR_PENDING_INPUT)".to_owned(),
                ));
            }
            if runtime.live_agent(&parsed.session_id).is_some() {
                return Err(RemoteError::Failed(
                    "session/agent-busy: generation continuation is unavailable (NO_CONTINUABLE_FAILURE_OR_PENDING_INPUT)".to_owned(),
                ));
            }
            if crate::session::top::continuable_failure_seq(&events).is_none() {
                return Err(RemoteError::Failed(
                    "session/agent-busy: generation continuation is unavailable (NO_CONTINUABLE_FAILURE_OR_PENDING_INPUT)".to_owned(),
                ));
            }
            return crate::core::runtime::AgentRuntime::prompt_blocks_with_receipt(
                runtime,
                &parsed.session_id,
                Vec::new(),
                session,
                parsed.request_id.as_deref(),
                true,
                parsed.client_time_zone,
            )
            .await
            .map_err(|err| RemoteError::Failed(err.to_string()));
        }

        let has_attachment = parts.iter().any(|p| !matches!(p, PromptPartInput::Text(_)));
        let has_image = parts.iter().any(|p| {
            matches!(
                p,
                PromptPartInput::InlineImage { .. } | PromptPartInput::ImageReceipt(_)
            )
        });
        if has_attachment
            && catalog
                .session_header(&parsed.session_id)
                .and_then(|h| h.origin)
                .as_deref()
                == Some("subagent")
        {
            return Err(RemoteError::Failed(
                "subagent/attachment-invalid: subagent conversations do not accept file uploads"
                    .to_owned(),
            ));
        }

        let mut blocks = Vec::with_capacity(parts.len());
        let mut receipt_ids: Vec<String> = Vec::new();
        let mut image_count = 0_usize;
        let mut total_image_bytes = 0_u64;
        let limits = crate::AttachmentLimits::default();

        if has_attachment {
            let store = runtime.attachments().ok_or_else(|| {
                RemoteError::Failed("gateway/internal: attachment store is unavailable".to_owned())
            })?;
            let staged = runtime.staged_uploads();

            if has_image {
                let (accepts_images, model_name) = session_accepts_images(runtime, &events);
                if !accepts_images {
                    let label = model_name.unwrap_or_else(|| "selected".to_owned());
                    return Err(RemoteError::Failed(format!(
                        "session/attachment-invalid: Model \"{label}\" does not support image input."
                    )));
                }
            }

            // Inline images are normalized together and published only after every member is
            // valid, so a later refusal does not leave a partial prompt.
            enum PlannedPart {
                Text(String),
                File(String),
                StoredImage(crate::ImageContentRef),
                Inline,
            }
            let mut planned = Vec::with_capacity(parts.len());
            let mut inline_images = Vec::new();
            for part in parts {
                match part {
                    PromptPartInput::Text(text) => planned.push(PlannedPart::Text(text)),
                    PromptPartInput::FileReceipt(receipt_id) => {
                        let staged = staged.ok_or_else(|| {
                            RemoteError::Failed(
                                "session/attachment-invalid: File was not uploaded for this session.".to_owned(),
                            )
                        })?;
                        let Some(crate::StagedAttachment::File(file)) =
                            staged.resolve(&parsed.session_id, &receipt_id)
                        else {
                            return Err(RemoteError::Failed(
                                "session/attachment-invalid: File was not uploaded for this session.".to_owned(),
                            ));
                        };
                        if !receipt_ids.contains(&receipt_id) {
                            receipt_ids.push(receipt_id);
                        }
                        planned.push(PlannedPart::File(file.id));
                    }
                    PromptPartInput::ImageReceipt(receipt_id) => {
                        let staged = staged.ok_or_else(|| {
                            RemoteError::Failed(
                                "session/attachment-invalid: File was not uploaded for this session.".to_owned(),
                            )
                        })?;
                        let Some(crate::StagedAttachment::Image {
                            attachment,
                            encoded_bytes,
                        }) = staged.resolve(&parsed.session_id, &receipt_id)
                        else {
                            return Err(RemoteError::Failed(
                                "session/attachment-invalid: File was not uploaded for this session.".to_owned(),
                            ));
                        };
                        image_count += 1;
                        total_image_bytes = total_image_bytes.saturating_add(encoded_bytes);
                        if !receipt_ids.contains(&receipt_id) {
                            receipt_ids.push(receipt_id.clone());
                        }
                        planned.push(PlannedPart::StoredImage(
                            crate::ImageContentRef::from_stored_meta(&attachment),
                        ));
                    }
                    PromptPartInput::InlineImage {
                        media_type,
                        data,
                        name,
                    } => {
                        inline_images.push(crate::EncodedImage {
                            data,
                            media_type,
                            name,
                        });
                        planned.push(PlannedPart::Inline);
                    }
                }
            }
            let prepared = crate::attachment::prepare_prompt_images(
                &inline_images,
                image_count,
                total_image_bytes,
                &limits,
                &crate::NormalizationPolicy::default(),
            )
            .map_err(|error| {
                RemoteError::Failed(format!(
                    "session/attachment-invalid: {}: {error}",
                    error.code()
                ))
            })?;
            let published = if prepared.is_empty() {
                Vec::new()
            } else {
                store.save_prepared_images(&prepared).map_err(|error| {
                    RemoteError::Failed(format!(
                        "session/attachment-invalid: {}: {error}",
                        error.code()
                    ))
                })?
            };
            let mut published = published.into_iter();
            for part in planned {
                match part {
                    PlannedPart::Text(text) => blocks.push(crate::ContentBlock::Text { text }),
                    PlannedPart::File(attachment) => {
                        blocks.push(crate::ContentBlock::File { attachment });
                    }
                    PlannedPart::StoredImage(attachment) => {
                        blocks.push(crate::ContentBlock::Image { attachment });
                    }
                    PlannedPart::Inline => {
                        let reference = published.next().ok_or_else(|| {
                            RemoteError::Failed(
                                "gateway/internal: prepared image batch was short".to_owned(),
                            )
                        })?;
                        blocks.push(crate::ContentBlock::Image {
                            attachment: crate::ImageContentRef::from_image_ref(&reference),
                        });
                    }
                }
            }

            let guard = if !receipt_ids.is_empty() {
                let staged = staged.ok_or_else(|| {
                    RemoteError::Failed(
                        "session/attachment-invalid: File was not uploaded for this session."
                            .to_owned(),
                    )
                })?;
                let req_id = parsed.request_id.as_deref().unwrap_or("");
                let guard = staged
                    .bind_prompt(&parsed.session_id, &receipt_ids, req_id)
                    .map_err(|()| {
                        RemoteError::Failed(
                            "session/attachment-invalid: File was not uploaded for this session."
                                .to_owned(),
                        )
                    })?;
                Some((staged, guard))
            } else {
                None
            };

            let req_id = parsed.request_id.as_deref();
            let result = match crate::core::runtime::AgentRuntime::prompt_blocks_with_receipt(
                runtime,
                &parsed.session_id,
                blocks.clone(),
                session,
                req_id,
                false,
                parsed.client_time_zone.clone(),
            )
            .await
            {
                Ok(turn) => {
                    if let Some((staged, guard)) = guard {
                        guard.commit();
                        staged.retire_prompt(&parsed.session_id, req_id.unwrap_or(""));
                    }
                    Ok(turn)
                }
                Err(crate::core::runtime::RuntimeError::Busy { .. })
                    if parsed.delivery != PromptDelivery::Legacy =>
                {
                    let turn = runtime
                        .enqueue_blocks_with_receipt(
                            &parsed.session_id,
                            blocks,
                            parsed.delivery == PromptDelivery::Steer,
                            req_id,
                            false,
                            parsed.client_time_zone,
                        )
                        .ok_or_else(|| {
                            RemoteError::Failed(format!(
                                "session `{}` is already running a turn",
                                parsed.session_id
                            ))
                        })?;
                    if let Some((_, guard)) = guard {
                        guard.commit();
                    }
                    Ok(turn)
                }
                Err(error) => Err(RemoteError::Failed(error.to_string())),
            };
            return result;
        }

        for part in parts {
            if let PromptPartInput::Text(text) = part {
                blocks.push(crate::ContentBlock::Text { text });
            }
        }
        return match crate::core::runtime::AgentRuntime::prompt_blocks_with_receipt(
            runtime,
            &parsed.session_id,
            blocks.clone(),
            session,
            parsed.request_id.as_deref(),
            false,
            parsed.client_time_zone.clone(),
        )
        .await
        {
            Ok(turn) => Ok(turn),
            Err(crate::core::runtime::RuntimeError::Busy { .. })
                if parsed.delivery != PromptDelivery::Legacy =>
            {
                runtime
                    .enqueue_blocks_with_receipt(
                        &parsed.session_id,
                        blocks,
                        parsed.delivery == PromptDelivery::Steer,
                        parsed.request_id.as_deref(),
                        false,
                        parsed.client_time_zone,
                    )
                    .ok_or_else(|| {
                        RemoteError::Failed(format!(
                            "session `{}` is already running a turn",
                            parsed.session_id
                        ))
                    })
            }
            Err(error) => Err(RemoteError::Failed(error.to_string())),
        };
    }

    let text = parsed.legacy_text.unwrap_or_default();
    let blocks = vec![crate::ContentBlock::Text { text }];
    match crate::core::runtime::AgentRuntime::prompt_blocks_with_receipt(
        runtime,
        &parsed.session_id,
        blocks.clone(),
        session,
        parsed.request_id.as_deref(),
        false,
        parsed.client_time_zone.clone(),
    )
    .await
    {
        Ok(turn) => Ok(turn),
        Err(crate::core::runtime::RuntimeError::Busy { .. })
            if parsed.delivery != PromptDelivery::Legacy =>
        {
            runtime
                .enqueue_blocks_with_receipt(
                    &parsed.session_id,
                    blocks,
                    parsed.delivery == PromptDelivery::Steer,
                    parsed.request_id.as_deref(),
                    false,
                    parsed.client_time_zone,
                )
                .ok_or_else(|| {
                    RemoteError::Failed(format!(
                        "session `{}` is already running a turn",
                        parsed.session_id
                    ))
                })
        }
        Err(error) => Err(RemoteError::Failed(error.to_string())),
    }
}

/// One history page in the same sequence space `session.follow` already uses.
struct HistorySlice {
    /// Zero-based index of `events[0]` in the log.
    start: u64,
    /// The page, oldest first.
    events: Vec<SessionEvent>,
    /// Whether older events remain before `start`.
    has_more: bool,
    /// Inclusive cut the page was read through. An empty log is `-1`.
    cursor: i64,
}

/// Checks the message budget and turn window before a page is cut.
fn validate_history_window(
    request: &SessionPageRequest,
) -> Result<(), crate::session::controller::HistoryError> {
    crate::session::controller::ResolvedHistoryRequest::new(
        crate::session::controller::SessionCursor::LogEnd,
        request.before_seq,
        request.max_messages,
        turn_window_of(request.turn_window),
    )
    .map(|_| ())
}

fn turn_window_of(
    window: Option<SessionTurnWindow>,
) -> Option<crate::session::controller::TurnWindow> {
    window.map(|window| crate::session::controller::TurnWindow {
        min_messages: window.min_messages,
        min_turns: window.min_turns,
    })
}

fn history_remote_error(error: crate::session::controller::HistoryError) -> RemoteError {
    RemoteError::Failed(format!("{}: {}", error.code(), error.detail()))
}

fn empty_history_page() -> Value {
    serde_json::json!({
        "records": [],
        "hasMore": false,
        "cursor": -1,
    })
}

/// Cuts one backwards page the way the browser's history reader does.
///
/// `throughSeq` and `beforeSeq` are zero-based log offsets, the same numbers `session.follow`
/// writes on each record. `maxMessages` counts append-origin user and assistant messages, and a
/// `turnWindow` may stop earlier on a `turn/start`. Events that are not messages stay in the
/// slice; they do not spend the budget.
fn history_slice(
    events: &[SessionEvent],
    request: &SessionPageRequest,
) -> Result<HistorySlice, crate::session::controller::HistoryError> {
    if events.is_empty() {
        return Ok(HistorySlice {
            start: 0,
            events: Vec::new(),
            has_more: false,
            cursor: -1,
        });
    }
    let observed_end = u64::try_from(events.len().saturating_sub(1)).unwrap_or(u64::MAX);
    let through = request
        .through_seq
        .map_or(observed_end, |seq| seq.min(observed_end));
    let envelopes = events
        .iter()
        .enumerate()
        .map(|(index, event)| history_envelope(event, u64::try_from(index).unwrap_or(u64::MAX)))
        .collect::<Vec<_>>();
    let resolved = crate::session::controller::ResolvedHistoryRequest::new(
        crate::session::controller::SessionCursor::At(through),
        request.before_seq,
        request.max_messages,
        turn_window_of(request.turn_window),
    )?;
    let page = crate::session::controller::paginate(events, &envelopes, &resolved, observed_end)?;
    let end = through
        .saturating_add(1)
        .min(request.before_seq.unwrap_or(u64::MAX));
    let len = u64::try_from(page.events.len()).unwrap_or(0);
    Ok(HistorySlice {
        start: end.saturating_sub(len),
        events: page.events,
        has_more: page.has_more,
        cursor: i64::try_from(through).unwrap_or(i64::MAX),
    })
}

/// Header facts the persisted projection cache binds a checkpoint to.
///
/// The catalog does not store an inherited cut. Callers pass `0` for that count; an unseeded
/// session with a non-zero cut is refused by the cache, and the host fold is what gets served.
pub fn session_projection_facts(
    catalog: &dyn SessionCatalog,
    session_id: &str,
) -> crate::session::session_final::HeaderFacts {
    let header = catalog.session_header(session_id);
    let mut facts = crate::session::session_final::HeaderFacts::new(
        crate::FormatVersion::CURRENT.as_number(),
        session_id,
        header.as_ref().map(|header| header.created_at).unwrap_or(0),
    );
    if let Some(header) = header {
        facts.cwd = header.cwd.filter(|cwd| !cwd.is_empty());
        facts.parent_session = header.parent_session;
        facts.is_seeded = header.is_seeded;
        facts.origin = header.origin;
        facts.delegation_depth = header.delegation_depth;
        facts.agent_preset = header.agent_preset.filter(|preset| !preset.is_empty());
    }
    facts
}

/// The page's durable positions, in the order [`crate::session::window::EventWindow`] keeps.
///
/// The window is the source when its seqs and `has_more` match the page. A window that drops or
/// reorders a row is not served: the page's own positions are, so `session.page` keeps the records
/// it already returned.
fn ordered_page_seqs(session_id: &str, page: &HistorySlice) -> Vec<u64> {
    let expected: Vec<u64> = (0..page.events.len())
        .map(|index| {
            page.start
                .saturating_add(u64::try_from(index).unwrap_or(u64::MAX))
        })
        .collect();
    let Ok(session) = crate::SessionId::new(session_id) else {
        return expected;
    };
    let window = crate::session::window::EventWindow::new();
    let entries = page
        .events
        .iter()
        .zip(expected.iter().copied())
        .map(|(event, seq)| {
            crate::session::window::SessionEntry::event(
                session.clone(),
                crate::session::window::DurableEntry::new(seq, event.type_name()),
            )
        })
        .collect();
    window.replace(entries, page.has_more);
    let ordered = window.durable_seqs();
    if ordered == expected && window.has_more() == page.has_more {
        ordered
    } else {
        expected
    }
}

fn history_value_with_attachments(
    session_id: &str,
    all_events: &[SessionEvent],
    times: &[Option<u64>],
    fallback_time: Option<u64>,
    page: &HistorySlice,
    attachments: Option<&crate::attachment::FileStore>,
) -> Value {
    let records = ordered_page_seqs(session_id, page)
        .into_iter()
        .filter_map(|seq| {
            let idx = usize::try_from(seq).ok()?;
            let time_ms = times.get(idx).copied().flatten().or(fallback_time);
            let mut wire = session_wire_record_at_index_time(all_events, idx, seq, time_ms)?;
            hydrate_wire_record(&mut wire, attachments);
            Some(wire)
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "records": records,
        "hasMore": page.has_more,
        "cursor": page.cursor,
    })
}

fn history_envelope(event: &SessionEvent, seq: u64) -> crate::core::surface::SurfaceEnvelope {
    if matches!(event.type_name(), "user/message" | "assistant/message") {
        crate::core::surface::SurfaceEnvelope::appended(event.clone(), seq)
    } else {
        crate::core::surface::SurfaceEnvelope::log_only(event.clone(), seq)
    }
}

// ---- the projection and job Remote methods ----------------------------------------------------

/// Registers the methods a client reads folded session state through.
///
/// The bridge between the log and a UI. Without it a client would have to replay events itself,
/// which means shipping the fold logic to the browser and keeping two implementations in step.
pub fn register_projection_methods(
    registry: &mut RemoteRegistry,
    projections: &std::sync::Arc<crate::session::projection::ProjectionRegistry>,
) {
    let projections = std::sync::Arc::clone(projections);
    registry.register("session", "projections", move |_call: RemoteCall| {
        let projections = std::sync::Arc::clone(&projections);
        Box::pin(async move {
            // Every registered projection, as the summary a UI lists. A full view would carry a
            // transcript; the summary is what a session list needs.
            let value = projections.summary();
            let mut serialized = serde_json::Map::new();
            for (key, state) in value {
                serialized.insert(key, state);
            }
            Ok(serde_json::json!({ "projections": serialized }))
        })
    });
}

/// Registers the methods a client manages background jobs through.
///
/// The projections and the registry are shared rather than copied: a client that killed a job must
/// see its status change without asking again.
pub fn register_job_methods(
    registry: &mut RemoteRegistry,
    jobs: &std::sync::Arc<crate::jobs::JobRegistry>,
) {
    let jobs = std::sync::Arc::clone(jobs);
    registry.register("job", "list", {
        let jobs = std::sync::Arc::clone(&jobs);
        move |call: RemoteCall| {
            let jobs = std::sync::Arc::clone(&jobs);
            Box::pin(async move { Ok(job_list_value(&jobs, session_of(&call.args))) })
        }
    });
    let stream_jobs = std::sync::Arc::clone(&jobs);
    registry.register_stream("job", "list", move |open| {
        let jobs = std::sync::Arc::clone(&stream_jobs);
        let session_id = session_of(&open.call.args).map(str::to_owned);
        Box::pin(async move {
            let mut previous = serde_json::Value::Null;
            let mut uplink_open = true;
            loop {
                let notified = jobs.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let rows = job_list_value(&jobs, session_id.as_deref());
                if rows != previous {
                    if !open
                        .push(serde_json::json!({
                            "type": "rows",
                            "jobs": rows["jobs"],
                        }))
                        .await
                    {
                        return;
                    }
                    previous = rows;
                }
                tokio::select! {
                    () = open.cancel.cancelled() => return,
                    incoming = open.uplink.recv(), if uplink_open => {
                        match incoming {
                            Ok(Some(_)) => {}
                            Ok(None) => uplink_open = false,
                            Err(_) => return,
                        }
                    }
                    () = notified => {}
                }
            }
        })
    });

    registry.register("job", "kill", {
        let jobs = std::sync::Arc::clone(&jobs);
        move |call: RemoteCall| {
            let jobs = std::sync::Arc::clone(&jobs);
            Box::pin(async move {
                let job_id = call
                    .args
                    .get("jobId")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| RemoteError::InvalidArguments {
                        namespace: "job".to_owned(),
                        method: "kill".to_owned(),
                        message: "`jobId` is required".to_owned(),
                    })?
                    .to_owned();

                let caller_session = session_of(&call.args);
                let job = jobs
                    .get(&job_id)
                    .map_err(|_| RemoteError::InvalidArguments {
                        namespace: "job".to_owned(),
                        method: "kill".to_owned(),
                        message: format!("no job `{job_id}`"),
                    })?;
                if !job.visible_to(caller_session) {
                    return Err(RemoteError::InvalidArguments {
                        namespace: "job".to_owned(),
                        method: "kill".to_owned(),
                        message: format!("no job `{job_id}`"),
                    });
                }
                let outcome = crate::api::job::kill_outcome(job.status);
                if job.status.is_live() {
                    let _ = jobs.request_stop(&job_id);
                }
                Ok(serde_json::json!({ "outcome": outcome }))
            })
        }
    });
}

fn session_of(args: &serde_json::Value) -> Option<&str> {
    args.get("sessionId")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
}

fn job_list_value(
    jobs: &std::sync::Arc<crate::jobs::JobRegistry>,
    session_id: Option<&str>,
) -> serde_json::Value {
    // The whole visible set, not a delta: a reconnecting client's first frame is already correct.
    // Unowned jobs are visible to every session. An owned job is visible only to its owner.
    let mut views = Vec::new();
    for id in jobs.ids() {
        if let Ok(job) = jobs.get(&id) {
            if !job.visible_to(session_id) {
                continue;
            }
            let view = crate::api::job::project(&job);
            views.push(serde_json::json!({
                "id": view.id,
                "kind": view.kind,
                "label": view.label,
                "status": view.status,
                "code": view.code,
            }));
        }
    }
    serde_json::json!({ "jobs": views })
}

/// Every method name this build can register, as `namespace.method`.
///
/// The session methods this build declares but does not implement.
///
/// Exported so a test can check every name rather than a hand-picked handful: the probe list used to be written by
/// hand, which is why `fork` stayed declared as missing for several rounds after it worked.
#[must_use]
pub fn declared_gaps() -> &'static [&'static str] {
    UNIMPLEMENTED_SESSION_METHODS
}

/// A single list so a page or a test can check what it offers against what exists. It is built from
/// the same registration functions the server uses, so the two cannot drift.
#[must_use]
pub fn registered_method_names() -> Vec<String> {
    // Built from the same registration functions the server uses, so the list cannot drift from what
    // a server actually serves. An earlier version hand-copied the session names here and went stale
    // the moment `delete` was added -- a page offered a method the list denied existed.
    let mut registry = RemoteRegistry::new();
    let catalog: Arc<dyn SessionCatalog> = Arc::new(DirectoryCatalog::new(std::env::temp_dir()));
    register_session_methods(&mut registry, &catalog);
    register_job_methods(
        &mut registry,
        &Arc::new(crate::jobs::JobRegistry::new(4096)),
    );
    register_projection_methods(
        &mut registry,
        &Arc::new(crate::session::projection::ProjectionRegistry::new()),
    );

    let mut names: Vec<String> = registry
        .names()
        .into_iter()
        .map(|(namespace, method)| format!("{namespace}.{method}"))
        .chain(
            registry
                .unimplemented()
                .into_iter()
                .map(|(namespace, method)| format!("{namespace}.{method}")),
        )
        .collect();
    for method in crate::api::job::job_methods() {
        names.push(method.qualified());
    }
    for method in crate::api::session::session_methods() {
        names.push(method.qualified());
    }
    for method in crate::api::config::workspace_methods() {
        names.push(method.qualified());
    }
    names.sort();
    names.dedup();
    names
}

/// Registers the workspace Remote methods.
///
/// The registry is shared: a client that renamed a workspace must see the new title on the next list
/// without asking again for permission to.
pub fn register_workspace_methods(
    registry: &mut RemoteRegistry,
    workspaces: &std::sync::Arc<crate::api::config::WorkspaceRegistry>,
) {
    let workspaces = std::sync::Arc::clone(workspaces);

    registry.register("workspace", "create", {
        let workspaces = std::sync::Arc::clone(&workspaces);
        move |call: RemoteCall| {
            let workspaces = std::sync::Arc::clone(&workspaces);
            Box::pin(async move {
                let args = call_fields(&call.args);
                let path = args
                    .get("path")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| RemoteError::InvalidArguments {
                        namespace: "workspace".to_owned(),
                        method: "create".to_owned(),
                        message: "`path` is required".to_owned(),
                    })?;
                let title = args
                    .get("title")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                let canonical = std::fs::canonicalize(path).map_err(|_| {
                    RemoteError::Failed(format!(
                        "workspace/invalid-path: cannot create a Workspace at \"{path}\""
                    ))
                })?;
                if !canonical.is_dir() {
                    return Err(RemoteError::Failed(format!(
                        "workspace/invalid-path: cannot create a Workspace at \"{path}\""
                    )));
                }
                let path_text = canonical.display().to_string();
                // The id is derived from the path so a re-registration of the same directory
                // resolves to the existing row instead of producing a second entry.
                let id = format!("ws-{}", simple_hash(&path_text));
                let now = crate::schedule::now_millis();
                let (workspace, created) = match workspaces.register(&id, &canonical, title, now) {
                    Ok(workspace) => (workspace, true),
                    Err(existing) => {
                        let Some(workspace) = workspaces.get(&existing) else {
                            return Err(RemoteError::Failed(format!(
                                "`{path_text}` is already registered as `{existing}`"
                            )));
                        };
                        (workspace, false)
                    }
                };
                let view = workspace.view(now);
                Ok(serde_json::json!({
                    "workspace": {
                        "workspaceId": view.workspace_id,
                        "path": view.path,
                        "title": view.title,
                        "sessionIds": view.session_ids,
                        "createdAt": crate::workspace::controller::iso_millis(view.created_at),
                        "updatedAt": crate::workspace::controller::iso_millis(view.updated_at),
                    },
                    "created": created,
                }))
            })
        }
    });

    registry.register("workspace", "delete", {
        let workspaces = std::sync::Arc::clone(&workspaces);
        move |call: RemoteCall| {
            let workspaces = std::sync::Arc::clone(&workspaces);
            Box::pin(async move {
                let args = call_fields(&call.args);
                let id = args
                    .get("workspaceId")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| RemoteError::InvalidArguments {
                        namespace: "workspace".to_owned(),
                        method: "delete".to_owned(),
                        message: "`workspaceId` is required".to_owned(),
                    })?;
                if !workspaces.delete(id) {
                    return Err(RemoteError::Failed(format!(
                        "workspace/not-found: Workspace \"{id}\" not found"
                    )));
                }
                Ok(serde_json::json!({ "deleted": true }))
            })
        }
    });
}

/// A stable 32-bit hash of a path, for deriving a workspace id.
///
/// FNV-1a rather than a random id: the same directory must produce the same id, which is what makes a
/// re-registration a refusal instead of a duplicate entry.
fn simple_hash(text: &str) -> String {
    let mut hash: u32 = 2_166_136_261;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    format!("{hash:08x}")
}

/// Registers `session.rename`.
fn register_rename(registry: &mut RemoteRegistry, catalog: &Arc<dyn SessionCatalog>) {
    let catalog: Arc<dyn SessionCatalog> = Arc::clone(catalog);
    registry.register("session", "rename", move |call| {
        let catalog: Arc<dyn SessionCatalog> = Arc::clone(&catalog);
        Box::pin(async move {
            let args = call_fields(&call.args);
            let session_id = args
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "rename".to_owned(),
                    message: "`sessionId` is required".to_owned(),
                })?
                .to_owned();
            // An omitted title means "name it after what it says", which is what a client showing a list of untitled
            // sessions wants and what a person would do by hand. An explicit title always wins: the derived one is a
            // convenience, not an opinion about what the conversation is about.
            let title = if let Some(title) = args.get("title").and_then(Value::as_str) {
                title.to_owned()
            } else {
                {
                    let Some(record) = catalog.read(&session_id).await else {
                        return Err(RemoteError::Failed(format!(
                            "session/not-found: session \"{session_id}\" not found"
                        )));
                    };
                    // Whether a model title is even appropriate is decided before deriving one.
                    // `schedule` is upstream's rule: a seeded session (one that started from an
                    // existing transcript) is never auto-titled, a subagent's session is not either,
                    // and a title the user set is never overwritten. Deriving a lexical title in those
                    // cases would put a machine's leading-words guess where a person's label belongs.
                    let count = record
                        .events
                        .iter()
                        .filter(|event| {
                            matches!(event, girder_core::SessionEvent::UserMessage { .. })
                        })
                        .count();
                    let verdict = girder_core::session::title_llm::schedule(
                        girder_core::session::title_llm::Automatic::FirstPrompt,
                        girder_core::session::title_llm::Envelope {
                            is_seeded: false,
                            is_subagent: false,
                        },
                        girder_core::session::title_llm::TitleState { count, owner: None },
                        // No provider is wired to title generation yet, so the answer is `false` and
                        // `schedule` falls through to `FallbackOnly` -- the lexical title this call
                        // produces. The decision is still asked rather than assumed: when a provider
                        // exists, this is the one place that changes.
                        false,
                    );
                    let Some(derived) = (verdict
                        != girder_core::session::title_llm::Schedule::Ignore)
                        .then(|| {
                            girder_core::derive_title(
                                &record.events,
                                girder_core::TitleSource::FirstPrompt,
                                // A list row shows a few dozen characters; a longer title would be cut by whatever renders it,
                                // and cutting here means the cut is the same everywhere.
                                60,
                            )
                        })
                        .flatten()
                    else {
                        return Err(RemoteError::InvalidArguments {
                            namespace: "session".to_owned(),
                            method: "rename".to_owned(),
                            message:
                                "no title given and the session has no message to name it after"
                                    .to_owned(),
                        });
                    };
                    derived
                }
            };

            // The open session's row is rebuilt from the log. A sidecar alone is what `list`
            // reads, and the follow baseline replaces it with the last `session/title` event.
            if let Some(session) = catalog.open(&session_id) {
                session
                    .append(girder_core::SessionEvent::SessionTitle {
                        title: title.clone(),
                        message_seqs: Vec::new(),
                        source: "user".to_owned(),
                    })
                    .await
                    .map_err(|error| RemoteError::Failed(error.to_string()))?;
            }
            let stored = catalog.rename(&session_id, &title).await?;
            // The new event's position. The client keeps the higher seq, so this beats the
            // baseline it already folded from the previous log.
            let seq = catalog
                .read(&session_id)
                .await
                .map(|record| {
                    u64::try_from(record.events.len())
                        .unwrap_or(u64::MAX)
                        .saturating_add(1)
                })
                .unwrap_or(1);
            Ok(serde_json::json!({ "title": stored, "seq": seq }))
        })
    });
}

/// Registers `session.modelCatalog`.
///
/// The models a client may choose from, read from the route registry rather than hard-coded: a
/// deployment that adds a provider must not need a code change for its UI to offer it.
pub fn register_model_catalog(
    registry: &mut RemoteRegistry,
    routes: &Arc<crate::llm::providers::RouteRegistry>,
) {
    let routes = Arc::clone(routes);
    registry.register("session", "modelCatalog", move |_call: RemoteCall| {
        let routes = Arc::clone(&routes);
        Box::pin(async move {
            let mut groups: Vec<serde_json::Value> = Vec::new();
            for name in routes.names() {
                let Ok(route) = routes.get(&name) else {
                    continue;
                };
                let models: Vec<serde_json::Value> = route
                    .models
                    .iter()
                    .map(|model| {
                        let mut entry = serde_json::json!({
                            "id": model.id,
                            "name": model.display_name,
                            "provider": route.name,
                            "model": model.id,
                            "displayName": model.display_name,
                            "contextWindow": model.context_window,
                            "maxOutput": model.max_tokens,
                            "capabilities": {
                                "tools": model.supports_tools,
                                "vision": model.input_modalities.iter().any(|modality| {
                                    matches!(modality, crate::llm::providers::Modality::Image)
                                }),
                                "reasoning": model.supports_reasoning,
                            },
                        });
                        if model.supports_reasoning
                            && let Some(efforts) = &model.reasoning_efforts
                        {
                            let mapped: Vec<serde_json::Value> = efforts
                                .iter()
                                .map(|(id, name)| serde_json::json!({ "id": id, "name": name }))
                                .collect();
                            let mut reasoning = serde_json::json!({ "efforts": mapped });
                            if let Some(default_effort) = &model.default_reasoning_effort {
                                reasoning["defaultEffort"] = serde_json::json!(default_effort);
                            }
                            entry["reasoning"] = reasoning;
                        }
                        entry
                    })
                    .collect();
                groups.push(serde_json::json!({
                    "id": route.name,
                    "name": route.display_name,
                    "provider": route.name,
                    "displayName": route.display_name,
                    "models": models,
                }));
            }

            // The default is the first route's default model, which is what a session with no recorded
            // selection would use. Absent when nothing is registered, rather than an invented pair.
            let default = routes
                .names()
                .first()
                .and_then(|name| routes.resolve(name, None).ok())
                .map(|(route, model)| {
                    serde_json::json!({ "provider": route.name, "model": model.id })
                });

            let providers: Vec<String> = routes
                .names()
                .into_iter()
                .filter(|name| routes.get(name).is_ok_and(|route| !route.models.is_empty()))
                .collect();

            Ok(serde_json::json!({
                "default": default,
                "routableProviders": providers,
                "groups": groups,
                // Empty: this build reads its catalogue from the routing table, which cannot fail.
                // The field exists because a client renders a warning list, and an absent field would
                // be a different sort of absence from an empty one.
                "failures": Vec::<serde_json::Value>::new(),
            }))
        })
    });
}

/// Registers `session.selectModel`.
///
/// Records a selection for a session's next step. The request carries the full selection because a
/// partial one cannot be routed: a provider without a model has nothing to call.
pub fn register_select_model(
    registry: &mut RemoteRegistry,
    routes: &Arc<crate::llm::providers::RouteRegistry>,
) {
    register_select_model_with_sessions(registry, routes, None, None);
}

/// Registers `session.selectModel` backed by `catalog` and `runtime` so selections persist to the session log and update live agents.
pub fn register_select_model_with_sessions(
    registry: &mut RemoteRegistry,
    routes: &Arc<crate::llm::providers::RouteRegistry>,
    catalog: Option<&Arc<dyn SessionCatalog>>,
    runtime: Option<&Arc<crate::core::runtime::AgentRuntime>>,
) {
    let routes = Arc::clone(routes);
    // `session.initializeDefaultModel`: choose a default when the deployment has none. Idempotent
    // against a configured deployment, and an error rather than a no-op when nothing can serve a
    // model -- both of which are upstream's behaviour and both of which a client depends on.
    let init_routes = Arc::clone(&routes);
    registry.register(
        "session",
        "initializeDefaultModel",
        move |_call: RemoteCall| {
            let routes = Arc::clone(&init_routes);
            Box::pin(async move {
                if crate::llm::default_model::is_configured(&routes) {
                    // Already configured: return without touching the operator's choice.
                    return Ok(serde_json::json!({ "initialized": false }));
                }
                let selection = crate::llm::default_model::choose_selection(
                    &routes,
                    crate::llm::default_model::PREFERRED_PROVIDER,
                )
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
                Ok(serde_json::json!({
                    "initialized": true,
                    "selection": selection.to_wire(),
                }))
            })
        },
    );

    let catalog = catalog.cloned();
    let runtime = runtime.cloned();
    registry.register("session", "selectModel", move |call: RemoteCall| {
        let routes = Arc::clone(&routes);
        let catalog = catalog.clone();
        let runtime = runtime.clone();
        Box::pin(async move {
            let fields = call_fields(&call.args);
            let provider = fields
                .get("provider")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "selectModel".to_owned(),
                    message: "`provider` is required".to_owned(),
                })?
                .to_owned();
            let model = fields
                .get("model")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "selectModel".to_owned(),
                    message: "`model` is required".to_owned(),
                })?
                .to_owned();
            let reasoning_effort = fields
                .get("reasoningEffort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            let session_id = fields
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);

            let mut selection = crate::core::agent::ModelSelection::new(provider, model);
            if let Some(effort) = reasoning_effort {
                selection = selection.with_reasoning(effort);
            }
            // Validated before it is recorded: a selection naming a route this deployment does not
            // mount would otherwise be accepted here and fail at the next request, far from the client
            // that sent it.
            crate::core::agent::validate(&selection, &routes).map_err(|error| {
                RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "selectModel".to_owned(),
                    message: error.to_string(),
                }
            })?;

            if let Some(session_id) = session_id {
                if let Some(catalog) = &catalog {
                    let Some(session) = catalog.open(&session_id) else {
                        return Err(RemoteError::Failed(format!(
                            "session/not-found: session \"{session_id}\" not found"
                        )));
                    };
                    // Confirm session exists before appending.
                    if catalog.read(&session_id).await.is_none() {
                        return Err(RemoteError::Failed(format!(
                            "session/not-found: session \"{session_id}\" not found"
                        )));
                    }
                    session
                        .append(SessionEvent::ModelSelection {
                            selection: selection.clone(),
                        })
                        .await
                        .map_err(|error| RemoteError::Failed(error.to_string()))?;
                }
                if let Some(runtime) = &runtime {
                    runtime.select_model(&session_id, selection.clone());
                }
            }

            Ok(serde_json::json!({
                "selected": serde_json::json!(selection),
            }))
        })
    });
}

/// Registers `session.fork`.
fn register_fork(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
) {
    register_fork_with_workspaces_inner(registry, catalog, None, None, bus);
}

fn register_fork_with_workspaces(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: &Arc<std::sync::Mutex<crate::session::workspace::Index>>,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
) {
    register_fork_with_workspaces_inner(registry, catalog, Some(places), workspaces, bus);
}

fn register_fork_with_workspaces_inner(
    registry: &mut RemoteRegistry,
    catalog: &Arc<dyn SessionCatalog>,
    places: Option<&Arc<std::sync::Mutex<crate::session::workspace::Index>>>,
    workspaces: Option<&Arc<crate::api::config::WorkspaceRegistry>>,
    bus: Option<&Arc<crate::core::events::EventBus>>,
) {
    let catalog: Arc<dyn SessionCatalog> = Arc::clone(catalog);
    let places = places.cloned();
    let workspaces = workspaces.cloned();
    let bus = bus.cloned();
    registry.register("session", "fork", move |call| {
        let catalog: Arc<dyn SessionCatalog> = Arc::clone(&catalog);
        let places = places.clone();
        let workspaces = workspaces.clone();
        let bus = bus.clone();
        Box::pin(async move {
            let args = call_fields(&call.args);
            let session_id = args
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "fork".to_owned(),
                    message: "`sessionId` is required".to_owned(),
                })?
                .to_owned();
            // Omitted means "the whole log", which is a different request from "the first event".
            let at_seq = args.get("atSeq").and_then(Value::as_u64);

            let forked = catalog.fork(&session_id, at_seq).await?;
            let mut cwd = catalog
                .working_directory(&forked)
                .or_else(|| catalog.working_directory(&session_id))
                .or_else(|| places.as_deref().and_then(|p| recorded_cwd(p, &session_id)));
            if let Some(workspaces) = &workspaces {
                let target_workspace = workspaces
                    .list()
                    .into_iter()
                    .find(|ws| ws.session_ids.iter().any(|s| s == &session_id))
                    .or_else(|| {
                        cwd.as_deref().and_then(|dir| {
                            workspaces
                                .list()
                                .into_iter()
                                .find(|ws| ws.path.to_string_lossy() == dir)
                        })
                    });
                if let Some(ws) = target_workspace {
                    if cwd.is_none() {
                        cwd = Some(ws.path.to_string_lossy().into_owned());
                    }
                    let _ = workspaces.attach_session(&ws.id, &forked, crate::now_millis());
                }
            }
            if let (Some(places), Some(cwd)) = (&places, cwd.as_deref()) {
                remember_place(places, &forked, cwd);
            }
            if let Some(bus) = bus {
                if let Some(record) = catalog.read(&forked).await {
                    let mut summary = SessionSummary::from_record(&record);
                    if let Some(header) = catalog.session_header(&forked) {
                        summary.cwd = header.cwd.clone().or(cwd);
                        summary.parent_session_id = header.parent_session.clone();
                        summary.origin = header.origin.clone();
                        summary.created_at = Some(header.created_at);
                        summary.agent_preset = header.agent_preset.clone();
                        summary.is_seeded = Some(header.is_seeded);
                        summary.delegation_depth = Some(header.delegation_depth);
                    } else {
                        summary.cwd = cwd;
                        summary.is_seeded = Some(true);
                    }
                    bus.emit::<crate::core::runtime::SessionAdded>((summary,));
                    crate::session::notify_session_created(&bus, &forked);
                }
            }
            Ok(serde_json::json!({ "sessionId": forked }))
        })
    });
}

fn verify_attachment_claim(
    id: &str,
    image: &crate::DecodedImage,
    claim: &Value,
) -> Result<(), crate::AttachmentError> {
    if let Some(media_type) = claim.get("mediaType").and_then(Value::as_str) {
        if media_type != image.media_type {
            return Err(crate::AttachmentError::Corrupt);
        }
    }
    if let Some(bytes) = claim.get("bytes").and_then(Value::as_u64) {
        if bytes != u64::try_from(image.data.len()).unwrap_or(u64::MAX) {
            return Err(crate::AttachmentError::Corrupt);
        }
    }
    if let (Some(width), Some(height)) = (
        claim.get("width").and_then(Value::as_u64),
        claim.get("height").and_then(Value::as_u64),
    ) {
        match crate::attachment::image_dimensions(&image.media_type, &image.data) {
            Some((probed_width, probed_height))
                if probed_width == width && probed_height == height => {}
            Some(_) => return Err(crate::AttachmentError::Corrupt),
            None => return Err(crate::AttachmentError::NotAnImage),
        }
    }
    if let Some(hex) = id.strip_prefix("sha256:") {
        let well_formed = hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
        if !well_formed {
            return Err(crate::AttachmentError::InvalidStorageId { id: id.to_owned() });
        }
        use sha2::Digest;
        let digest = sha2::Sha256::digest(&image.data);
        let mut actual = String::with_capacity(64);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in digest {
            actual.push(HEX[(byte >> 4) as usize] as char);
            actual.push(HEX[(byte & 0x0f) as usize] as char);
        }
        if actual != hex {
            return Err(crate::AttachmentError::Corrupt);
        }
    }
    Ok(())
}

/// Registers `session.attachment`.
///
/// Reads one stored image back by reference. The reference is the client's, so this is a lookup and not
/// a search: a client that lost its id has no way to ask for "the image in this session".
///
/// The data is base64 in the response because JSON has no byte array. The encoding is canonical, so a
/// client comparing two responses for the same image sees identical text.
pub fn register_attachment_method<S: crate::attachment::ImageShelf + 'static>(
    registry: &mut RemoteRegistry,
    store: &Arc<S>,
) {
    let store = Arc::clone(store);
    registry.register("session", "attachment", move |call| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            let attachment =
                call.args
                    .get("attachment")
                    .ok_or_else(|| RemoteError::InvalidArguments {
                        namespace: "session".to_owned(),
                        method: "attachment".to_owned(),
                        message: "`attachment` is required".to_owned(),
                    })?;
            let id = attachment
                .get("attachmentId")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "attachment".to_owned(),
                    message: "`attachment.attachmentId` is required".to_owned(),
                })?;

            let Some(image) = store.fetch(id) else {
                return Err(RemoteError::Failed(format!(
                    "session/attachment-invalid: {}: no attachment `{id}`",
                    crate::AttachmentError::NotFound.code()
                )));
            };
            if let Err(error) = verify_attachment_claim(id, &image, attachment) {
                return Err(RemoteError::Failed(format!(
                    "session/attachment-invalid: {}: {error}",
                    error.code()
                )));
            }

            let probed = crate::attachment::image_dimensions(&image.media_type, &image.data);
            // Logged or request fields win. The sidecar and the byte probe fill anything the log
            // left out. `verify_attachment_claim` already rejected a claim that disagrees with the
            // bytes, so a present field matches the object.
            let media_type = attachment
                .get("mediaType")
                .and_then(Value::as_str)
                .unwrap_or(&image.media_type);
            let bytes = attachment
                .get("bytes")
                .and_then(Value::as_u64)
                .unwrap_or(u64::try_from(image.data.len()).unwrap_or(u64::MAX));
            let width = attachment
                .get("width")
                .and_then(Value::as_u64)
                .or(image.width)
                .or_else(|| probed.map(|(width, _)| width));
            let height = attachment
                .get("height")
                .and_then(Value::as_u64)
                .or(image.height)
                .or_else(|| probed.map(|(_, height)| height));
            let original_width = attachment
                .get("originalDimensions")
                .and_then(|value| value.get("width"))
                .and_then(Value::as_u64)
                .or(image.original_width);
            let original_height = attachment
                .get("originalDimensions")
                .and_then(|value| value.get("height"))
                .and_then(Value::as_u64)
                .or(image.original_height);
            let mut att = serde_json::Map::new();
            att.insert("attachmentId".to_owned(), serde_json::json!(id));
            att.insert("mediaType".to_owned(), serde_json::json!(media_type));
            att.insert("bytes".to_owned(), serde_json::json!(bytes));
            if let Some(width) = width {
                att.insert("width".to_owned(), serde_json::json!(width));
            }
            if let Some(height) = height {
                att.insert("height".to_owned(), serde_json::json!(height));
            }
            if let (Some(width), Some(height)) = (original_width, original_height) {
                att.insert(
                    "originalDimensions".to_owned(),
                    serde_json::json!({ "width": width, "height": height }),
                );
            }
            let name = attachment
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or(image.name);
            if let Some(name) = name {
                att.insert("name".to_owned(), serde_json::json!(name));
            }
            Ok(serde_json::json!({
                "attachment": serde_json::Value::Object(att),
                "data": crate::attachment::encode_base64(&image.data),
            }))
        })
    });
}

/// Registers the `command.*` methods.
///
/// A slash command is typed by a person, not called by a model, so it needs its own namespace: a client that offered
/// commands under `session.*` would have to guess which names were model-facing and which were not.
pub fn register_command_methods(
    registry: &mut RemoteRegistry,
    commands: &Arc<crate::interaction::commands::Registry>,
) {
    let catalog = Arc::clone(commands);
    registry.register("commands", "list", move |_call: RemoteCall| {
        let catalog = Arc::clone(&catalog);
        Box::pin(async move {
            let definitions: Vec<serde_json::Value> = catalog
                .definitions()
                .into_iter()
                .map(|definition| {
                    serde_json::json!({
                        "name": definition.name,
                        "description": definition.description,
                        "input": {
                            "kind": match definition.input {
                                crate::interaction::commands::Input::None => "none",
                                crate::interaction::commands::Input::Text { .. } => "text",
                                crate::interaction::commands::Input::Files { .. } => "files",
                                crate::interaction::commands::Input::Choice { .. } => "choice",
                            },
                            "label": definition.input.label(),
                        },
                    })
                })
                .collect();
            Ok(serde_json::json!({ "commands": definitions }))
        })
    });

    let run = Arc::clone(commands);
    registry.register("commands", "execute", move |call: RemoteCall| {
        let run = Arc::clone(&run);
        Box::pin(async move {
            let name = call
                .args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: "commands".to_owned(),
                    method: "run".to_owned(),
                    message: "`name` is required".to_owned(),
                })?
                .to_owned();

            // The argument kind is derived from what the client sent rather than from the declaration: a client that
            // sent `text` to a command asking for a choice made a mistake the registry will name.
            let arguments = match call.args.get("arguments") {
                None | Some(serde_json::Value::Null) => {
                    crate::interaction::commands::Arguments::None
                }
                Some(serde_json::Value::String(text)) => {
                    crate::interaction::commands::Arguments::Text(text.clone())
                }
                Some(serde_json::Value::Array(values)) => {
                    crate::interaction::commands::Arguments::Files(
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect(),
                    )
                }
                Some(other) => {
                    return Err(RemoteError::InvalidArguments {
                        namespace: "commands".to_owned(),
                        method: "run".to_owned(),
                        message: format!("`arguments` must be a string or an array, got {other}"),
                    });
                }
            };

            match run.execute(&name, arguments).await {
                Ok(message) => Ok(serde_json::json!({ "message": message, "isError": false })),
                Err(error) => Ok(serde_json::json!({
                    // A command failure is a result a client renders, not a transport error: the person typed
                    // something and deserves to see why it did not work.
                    "message": error.to_string(),
                    "isError": true,
                })),
            }
        })
    });
}

#[cfg(test)]
mod resource_admission_tests {
    use std::sync::{Arc, Mutex};

    use super::{RemoteCall, RemoteError, RemoteRegistry, SessionCatalog};
    use crate::guard::access::{Decision, Policy, Request, Resource};

    struct Recording {
        seen: Mutex<Vec<Vec<Resource>>>,
    }

    impl Policy for Recording {
        fn decide(&self, request: &Request) -> Decision {
            self.seen
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(request.resources.clone());
            Decision::Allow
        }
    }

    fn call(session_id: &str) -> RemoteCall {
        RemoteCall {
            args: serde_json::json!({ "sessionId": session_id }),
            peer: "peer-1".to_owned(),
        }
    }

    #[tokio::test]
    async fn the_resolver_does_not_refuse_until_enforcement_is_on() {
        let policy = Arc::new(Recording {
            seen: Mutex::new(Vec::new()),
        });
        let mut registry = RemoteRegistry::new();
        registry.register("session", "delete", |_call| {
            Box::pin(async { Ok(serde_json::json!({ "ok": true })) })
        });
        registry.set_policy(policy.clone());

        registry
            .dispatch("session", "delete", call(""))
            .await
            .expect("an empty id is still admitted while enforcement is off");
        assert_eq!(
            policy.seen.lock().expect("seen").last().map(Vec::as_slice),
            Some([Resource::any_of("session")].as_slice())
        );

        registry.set_enforce_resolved_resources(true);
        let refused = registry
            .dispatch("session", "delete", call(""))
            .await
            .expect_err("an empty id is resource-invalid once enforcement is on");
        assert_eq!(refused.wire_code(), "remote-access/denied");
        assert!(matches!(
            refused,
            RemoteError::Refused { ref reason, .. } if reason == "resource-invalid"
        ));
        assert_eq!(policy.seen.lock().expect("seen").len(), 1);

        registry
            .dispatch("session", "delete", call("session-a"))
            .await
            .expect("a named session is admitted");
        assert_eq!(
            policy.seen.lock().expect("seen").last().map(Vec::as_slice),
            Some([Resource::new("session", "session-a")].as_slice())
        );
    }

    #[tokio::test]
    async fn a_capability_graph_refuses_peers_that_lack_required_caps() {
        let mut graph = crate::api::access_follow::CapabilityGraph::new();
        graph.require(
            "session",
            "delete",
            [crate::api::access_follow::Capability::new("session.write").expect("name")],
        );

        let mut registry = RemoteRegistry::new().with_capability_graph(graph);
        registry.register("session", "delete", |_call| {
            Box::pin(async { Ok(serde_json::json!({ "ok": true })) })
        });
        registry.register("session", "list", |_call| {
            Box::pin(async { Ok(serde_json::json!({ "items": [] })) })
        });

        let refused = registry
            .dispatch("session", "delete", call("session-a"))
            .await
            .expect_err("peer holds no capabilities");
        assert!(
            matches!(refused, RemoteError::Refused { .. }),
            "expected Refused, got {refused:?}"
        );
        assert_eq!(refused.wire_code(), "remote-access/denied");

        registry.set_peer_capabilities(
            "peer-1",
            [crate::api::access_follow::Capability::new("session.write").expect("name")],
        );
        registry
            .dispatch("session", "delete", call("session-a"))
            .await
            .expect("held capability admits the call");

        // Undeclared methods stay open: the graph is additive.
        registry
            .dispatch("session", "list", call("session-a"))
            .await
            .expect("undeclared method is not gated by the graph");
    }

    struct OnlyKeep;

    impl Policy for OnlyKeep {
        fn decide(&self, request: &Request) -> Decision {
            let concrete: Vec<_> = request
                .resources
                .iter()
                .filter(|resource| !resource.id.is_empty())
                .collect();
            if concrete.is_empty()
                || concrete
                    .iter()
                    .all(|resource| resource.kind == "session" && resource.id == "keep")
            {
                return Decision::Allow;
            }
            Decision::Refuse {
                reason: "no-allow".to_owned(),
            }
        }
    }

    #[tokio::test]
    async fn list_and_search_drop_sessions_the_policy_does_not_allow() {
        let dir = std::env::temp_dir().join(format!(
            "girder-list-filter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let catalog = std::sync::Arc::new(super::DirectoryCatalog::new(&dir));
        catalog.create("keep").await.expect("keep");
        catalog.create("hide").await.expect("hide");
        for id in ["keep", "hide"] {
            crate::SessionStore::new(dir.join(format!("{id}.jsonl.zst")))
                .append(&crate::SessionEvent::user_text("m", "hello filter"))
                .expect("appended");
        }

        let mut registry = RemoteRegistry::new();
        let shared: std::sync::Arc<dyn super::SessionCatalog> = catalog.clone();
        super::register_session_methods(&mut registry, &shared);
        crate::register_session_query_catalog(&mut registry, shared);
        registry.set_policy(Arc::new(OnlyKeep));

        let listed = registry
            .dispatch(
                "session",
                "list",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "guest".to_owned(),
                },
            )
            .await
            .expect("list");
        let ids: Vec<_> = listed["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|item| item["sessionId"].as_str())
            .collect();
        assert_eq!(ids, ["keep"]);

        let found = registry
            .dispatch(
                "session",
                "search",
                RemoteCall {
                    args: serde_json::json!({ "text": "hello" }),
                    peer: "guest".to_owned(),
                },
            )
            .await
            .expect("search");
        let sessions: Vec<_> = found["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|hit| hit["sessionId"].as_str())
            .collect();
        assert!(
            sessions.iter().all(|id| *id == "keep"),
            "hidden sessions stay out of search: {sessions:?}"
        );
        assert!(!sessions.is_empty(), "the allowed session is still a hit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_mounted_invocation_reports_binding_lookup_and_argument_codes() {
        use crate::api::gateway::{BindingState, InvocationContract, LookupCheck};

        let mut registry = RemoteRegistry::new();
        registry.register("demo", "bound", |call: RemoteCall| {
            Box::pin(async move { Ok(call.args) })
        });
        registry.register("demo", "args", |call: RemoteCall| {
            Box::pin(async move { Ok(call.args) })
        });
        registry.register("demo", "lookup", |call: RemoteCall| {
            Box::pin(async move { Ok(call.args) })
        });
        registry.mount_invocation(
            "demo",
            "bound",
            InvocationContract {
                required: vec!["id".to_owned()],
                optional: Vec::new(),
                strings: Vec::new(),
                lookups: Vec::new(),
                context: None,
                binding: BindingState::Inconsistent,
                service: "demo".to_owned(),
                reject_extra: true,
                lenient: false,
            },
        );
        registry.mount_invocation(
            "demo",
            "args",
            InvocationContract {
                required: vec!["id".to_owned()],
                optional: Vec::new(),
                strings: Vec::new(),
                lookups: Vec::new(),
                context: None,
                binding: BindingState::Valid,
                service: "demo".to_owned(),
                reject_extra: true,
                lenient: false,
            },
        );
        registry.mount_invocation(
            "demo",
            "lookup",
            InvocationContract {
                required: vec!["id".to_owned()],
                optional: Vec::new(),
                strings: Vec::new(),
                lookups: vec![LookupCheck {
                    key: "session".to_owned(),
                    parameter_wire: "id".to_owned(),
                    provider_wire: "id".to_owned(),
                    resolve: Arc::new(|_| Err("down".to_owned())),
                }],
                context: None,
                binding: BindingState::Valid,
                service: "demo".to_owned(),
                reject_extra: true,
                lenient: false,
            },
        );

        let bound = registry
            .dispatch("demo", "bound", call("x"))
            .await
            .expect_err("binding");
        assert_eq!(bound.wire_code(), "gateway/binding-invalid");
        assert!(
            bound
                .to_string()
                .contains("inconsistent typertRemote binding")
        );

        let args = registry
            .dispatch(
                "demo",
                "args",
                RemoteCall {
                    args: serde_json::json!({ "extra": 1 }),
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect_err("arguments");
        assert_eq!(args.wire_code(), "gateway/arguments-invalid");
        assert!(args.to_string().contains("missing \"id\""));
        assert!(args.to_string().contains("unexpected \"extra\""));

        let lookup = registry
            .dispatch(
                "demo",
                "lookup",
                RemoteCall {
                    args: serde_json::json!({ "id": "x" }),
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect_err("lookup");
        assert_eq!(lookup.wire_code(), "gateway/lookup-failed");
    }

    #[tokio::test]
    async fn a_webui_contract_checks_shape_and_keeps_extra_fields() {
        let mut registry = RemoteRegistry::new();
        registry.register("session", "state", |call: RemoteCall| {
            Box::pin(async move { Ok(call.args) })
        });
        registry.register("session", "list", |call: RemoteCall| {
            Box::pin(async move { Ok(call.args) })
        });

        let kept = registry
            .dispatch(
                "session",
                "state",
                RemoteCall {
                    args: serde_json::json!({ "sessionId": "s", "clientHint": true }),
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect("extra field");
        assert_eq!(kept["clientHint"], true);

        let missing = registry
            .dispatch(
                "session",
                "state",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect_err("missing session");
        assert_eq!(missing.wire_code(), "gateway/arguments-invalid");
        assert_eq!(missing.code(), "INVALID_ARGUMENTS");
        assert!(missing.to_string().contains("sessionId"));

        let typed = registry
            .dispatch(
                "session",
                "state",
                RemoteCall {
                    args: serde_json::json!({ "sessionId": 1 }),
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect_err("session id type");
        assert_eq!(typed.wire_code(), "gateway/arguments-invalid");

        let listed = registry
            .dispatch(
                "session",
                "list",
                RemoteCall {
                    args: serde_json::Value::Null,
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect("null body");
        assert!(listed.is_null());

        let body = registry
            .dispatch(
                "session",
                "list",
                RemoteCall {
                    args: serde_json::json!([1]),
                    peer: "peer-1".to_owned(),
                },
            )
            .await
            .expect_err("array body");
        assert_eq!(body.wire_code(), "gateway/arguments-invalid");
    }
}

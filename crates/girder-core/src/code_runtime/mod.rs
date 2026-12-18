//! Code-execution seam from `DeepSeek` Harness `packages/code-runtime`.
//!
//! Three upstream packages land here, separate from [`crate::ptc`] (the `run_code` tool executor):
//!
//! - `@deepseek-ai/dsh-code-runtime` — service definition: JSON values, binding namespaces, the
//!   reserved-name sets, and [`CodeRuntime`]. Program failures are fields on [`CodeRunResult`];
//!   `run` returns [`Err`](CodeRuntimeError) only when the caller breaks that contract.
//! - `@deepseek-ai/dsh-code-runtime-worker-thread` — [`WorkerThreadCodeRuntime`], the released
//!   TypeScript backend (`language = "typescript"`, `isolation = "worker-thread"`).
//! - `@deepseek-ai/dsh-code-runtime-python` — fd-3 codecs only. The experimental
//!   `PythonCodeRuntime` is not part of the published package and is not implemented here.
//!
//! Binding globals use the language-portable identifier `[A-Za-z_][A-Za-z0-9_]*` and none of
//! [`PORTABLE_RESERVED_WORDS`] or [`RESERVED_BINDING_GLOBALS`], so a namespace list accepted here
//! is accepted by every backend.

mod json;
mod python;
mod wire;
mod worker;

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

pub use json::{
    CodeJsonValue, JsonParseError, encode_json_plain, has_non_lossless_number,
    has_unsafe_integer_token, json_string_bytes_up_to, json_value_bytes_up_to, parse_code_json,
    snapshot_code_json, truncate_json_string_bytes,
};
pub use python::{
    BootMessage, BootNamespace, ChildToHost, DoneError, DoneErrorKind, DoneValueCheck,
    ErrorClassDescriptor, PROTOCOL_FD, ReplyMessage, WIRE_FRAME_FIELDS, WireFrameFields,
    boot_message_json, check_done_value, log_truncation_marker, reply_message_json,
    validate_child_frame,
};
pub use wire::{decode_worker_json, encode_worker_json};
pub use worker::{
    ELU_POLL_INTERVAL_MS, MAX_TIMER_DELAY_MS, MIN_OUTPUT_BYTES, WorkerThreadCodeRuntime,
    WorkerThreadConfig, WorkerToHost, parse_worker_message,
};

/// Globals every backend refuses because some backend owns the slot: `console`, the Python
/// bootstrap names, and `__debug__` (`CPython` compiles a bare reference to `True`).
pub const RESERVED_BINDING_GLOBALS: &[&str] = &[
    "console",
    "__dsh_main__",
    "__builtins__",
    "__name__",
    "__debug__",
];

/// `memberNameProperty` names every backend refuses. Dunder-form names are refused separately by
/// [`DUNDER_MEMBER`].
pub const RESERVED_ERROR_MEMBERS: &[&str] = &[
    "name",
    "message",
    "stack",
    "args",
    "with_traceback",
    "add_note",
];

/// Dunder form (`__x__`, non-empty middle). JavaScript `.` does not cross line terminators.
pub const DUNDER_MEMBER: &str = r"^__.+__$";

/// Reserved words of every portable target (ECMAScript ∪ Python), including `_`.
pub const PORTABLE_RESERVED_WORDS: &[&str] = &[
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "null",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
    "let",
    "static",
    "implements",
    "interface",
    "package",
    "private",
    "protected",
    "public",
    "arguments",
    "eval",
    "False",
    "None",
    "True",
    "and",
    "as",
    "assert",
    "async",
    "def",
    "del",
    "elif",
    "except",
    "from",
    "global",
    "is",
    "lambda",
    "nonlocal",
    "not",
    "or",
    "pass",
    "raise",
    "match",
    "type",
    "_",
];

const IDENTIFIER_MESSAGE: &str = "is not a usable identifier";

/// `true` when `name` matches [`DUNDER_MEMBER`].
pub fn is_dunder_member(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix("__")
        .and_then(|rest| rest.strip_suffix("__"))
    else {
        return false;
    };
    !middle.is_empty()
        && !middle
            .chars()
            .any(|ch| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
}

pub(crate) fn is_portable_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn set_contains(set: &[&str], name: &str) -> bool {
    set.contains(&name)
}

/// Future returned by a [`CodeBindingFunction`].
pub type BindingFuture = Pin<Box<dyn Future<Output = Result<CodeJsonValue, String>> + Send>>;

/// Host function exposed to the program as one async callable.
///
/// `args` and a successful resolution are lossless JSON. A rejection string becomes the program-side
/// failure of that call (wrapped in the namespace error class when one was declared).
pub trait CodeBindingFunction: Send + Sync {
    fn call(&self, args: CodeJsonValue) -> BindingFuture;
}

impl<F, Fut> CodeBindingFunction for F
where
    F: Fn(CodeJsonValue) -> Fut + Send + Sync,
    Fut: Future<Output = Result<CodeJsonValue, String>> + Send + 'static,
{
    fn call(&self, args: CodeJsonValue) -> BindingFuture {
        Box::pin((self)(args))
    }
}

/// Box a host callback as a binding function.
pub fn binding_fn<F, Fut>(function: F) -> Arc<dyn CodeBindingFunction>
where
    F: Fn(CodeJsonValue) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<CodeJsonValue, String>> + Send + 'static,
{
    Arc::new(function)
}

/// Program-visible typed rejection for one binding namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeBindingErrorClass {
    /// Constructor global and `Error.name`. Same portable-identifier rule as a namespace global.
    pub name: String,
    /// Own property that receives the member name. Empty, reserved, and dunder names are refused.
    pub member_name_property: String,
}

/// One global object of host functions. Function names are ordinary own properties (`__proto__`
/// included); they are not validated as identifiers.
#[derive(Clone)]
pub struct CodeBindingNamespace {
    pub global: String,
    pub functions: Vec<(String, Arc<dyn CodeBindingFunction>)>,
    pub error_class: Option<CodeBindingErrorClass>,
}

impl std::fmt::Debug for CodeBindingNamespace {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodeBindingNamespace")
            .field("global", &self.global)
            .field(
                "functions",
                &self
                    .functions
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("error_class", &self.error_class)
            .finish()
    }
}

/// Why a run failed. The kinds are independent: a budget expiry is not an exception, an abort is
/// not a timeout, and a substrate death is neither.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeRunFailureKind {
    Exception,
    Timeout,
    Abort,
    WorkerExit,
    InvalidOutput,
    OutputLimit,
}

impl CodeRunFailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exception => "exception",
            Self::Timeout => "timeout",
            Self::Abort => "abort",
            Self::WorkerExit => "worker-exit",
            Self::InvalidOutput => "invalid-output",
            Self::OutputLimit => "output-limit",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeRunFailure {
    pub kind: CodeRunFailureKind,
    pub message: String,
}

/// One run. Defaults for time and output live on the backend config, not on the request.
#[derive(Clone, Debug)]
pub struct CodeRunRequest {
    pub program: String,
    pub bindings: Vec<CodeBindingNamespace>,
    /// Abort the run. The result kind is `abort` and the message is `String(signal.reason)`.
    pub signal: Option<AbortSignal>,
}

impl CodeRunRequest {
    pub fn new(program: impl Into<String>, bindings: Vec<CodeBindingNamespace>) -> Self {
        Self {
            program: program.into(),
            bindings,
            signal: None,
        }
    }
}

/// Node's default `AbortSignal.reason` string (`String(new DOMException(..., 'AbortError'))`).
pub const DEFAULT_ABORT_REASON: &str = "AbortError: This operation was aborted";

/// Cancellation handle with the same reason string the upstream host reads off `AbortSignal`.
#[derive(Clone, Debug)]
pub struct AbortSignal {
    token: CancellationToken,
    reason: Arc<Mutex<String>>,
}

impl AbortSignal {
    pub fn new() -> Self {
        Self {
            token: CancellationToken::new(),
            reason: Arc::new(Mutex::new(DEFAULT_ABORT_REASON.to_owned())),
        }
    }

    /// Already-aborted signal, for a request that should fail before a worker starts.
    pub fn aborted(reason: impl Into<String>) -> Self {
        let signal = Self::new();
        signal.abort_with(reason);
        signal
    }

    pub fn abort(&self) {
        self.abort_with(DEFAULT_ABORT_REASON);
    }

    /// First abort wins, matching `AbortController.abort` after the signal is already aborted.
    pub fn abort_with(&self, reason: impl Into<String>) {
        let mut slot = lock_reason(&self.reason);
        if self.token.is_cancelled() {
            return;
        }
        *slot = reason.into();
        self.token.cancel();
    }

    pub fn is_aborted(&self) -> bool {
        self.token.is_cancelled()
    }

    pub fn reason(&self) -> String {
        lock_reason(&self.reason).clone()
    }

    pub(crate) fn token(&self) -> &CancellationToken {
        &self.token
    }
}

impl Default for AbortSignal {
    fn default() -> Self {
        Self::new()
    }
}

fn lock_reason(reason: &Mutex<String>) -> std::sync::MutexGuard<'_, String> {
    reason
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Outcome of one run. [`Self::error`] is a field, never a rejection of [`CodeRuntime::run`].
#[derive(Clone, Debug, PartialEq)]
pub struct CodeRunResult {
    pub value: Option<CodeJsonValue>,
    pub logs: Vec<String>,
    pub error: Option<CodeRunFailure>,
}

/// Contract misuse: disposed runtime, or a binding / error-class name the seam refuses.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct CodeRuntimeError {
    pub message: String,
}

impl CodeRuntimeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Service definition. Implementations bridge bindings, isolate runs, and treat the program as a
/// hostile peer. Disposal aborts in-flight runs and waits until their substrates are gone.
pub trait CodeRuntime: Send + Sync {
    fn language(&self) -> &str;
    fn isolation(&self) -> &str;
    fn run(
        &self,
        request: CodeRunRequest,
    ) -> impl Future<Output = Result<CodeRunResult, CodeRuntimeError>> + Send;
}

/// Reject malformed binding globals or typed-error declarations.
///
/// Messages match `WorkerThreadCodeRuntime.validateBindings` in the released backend, including
/// the `dsh-code-runtime-worker-thread:` prefix and `JSON.stringify` of the offending name.
pub fn validate_bindings(bindings: &[CodeBindingNamespace]) -> Result<(), CodeRuntimeError> {
    let mut globals = HashSet::new();
    for namespace in bindings {
        if !is_portable_identifier(&namespace.global)
            || set_contains(PORTABLE_RESERVED_WORDS, &namespace.global)
        {
            return Err(binding_error(&format!(
                "binding global {} {IDENTIFIER_MESSAGE}",
                json::json_string_literal(&namespace.global)
            )));
        }
        if set_contains(RESERVED_BINDING_GLOBALS, &namespace.global) {
            return Err(binding_error(&format!(
                "reserved binding global {}",
                json::json_string_literal(&namespace.global)
            )));
        }
        if !globals.insert(namespace.global.clone()) {
            return Err(binding_error(&format!(
                "duplicate binding global {}",
                json::json_string_literal(&namespace.global)
            )));
        }
    }
    let mut error_names = HashSet::new();
    for namespace in bindings {
        let Some(descriptor) = &namespace.error_class else {
            continue;
        };
        if !is_portable_identifier(&descriptor.name)
            || set_contains(PORTABLE_RESERVED_WORDS, &descriptor.name)
        {
            return Err(binding_error(&format!(
                "binding error class {} {IDENTIFIER_MESSAGE}",
                json::json_string_literal(&descriptor.name)
            )));
        }
        if set_contains(RESERVED_BINDING_GLOBALS, &descriptor.name) {
            return Err(binding_error(&format!(
                "reserved binding global {}",
                json::json_string_literal(&descriptor.name)
            )));
        }
        if globals.contains(&descriptor.name) || !error_names.insert(descriptor.name.clone()) {
            return Err(binding_error(&format!(
                "duplicate injected global {}",
                json::json_string_literal(&descriptor.name)
            )));
        }
        let member = descriptor.member_name_property.as_str();
        if member.is_empty()
            || set_contains(RESERVED_ERROR_MEMBERS, member)
            || is_dunder_member(member)
        {
            return Err(binding_error(&format!(
                "binding error member property {} is not usable",
                json::json_string_literal(&descriptor.member_name_property)
            )));
        }
    }
    Ok(())
}

fn binding_error(message: &str) -> CodeRuntimeError {
    CodeRuntimeError::new(format!("dsh-code-runtime-worker-thread: {message}"))
}

pub(crate) fn function_names(functions: &[(String, Arc<dyn CodeBindingFunction>)]) -> Vec<String> {
    let mut names = Vec::new();
    for (name, _) in functions {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.clone());
        }
    }
    names
}

pub(crate) fn lookup_function<'a>(
    functions: &'a [(String, Arc<dyn CodeBindingFunction>)],
    name: &str,
) -> Option<&'a Arc<dyn CodeBindingFunction>> {
    functions
        .iter()
        .rev()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, function)| function)
}

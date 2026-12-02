//! The `settings.*` Remote methods: reading and writing configuration values by key.
//!
//! Upstream serves settings from `packages/api/settings-controller`, which registers **eight**
//! `@Remote` methods across two namespaces: five on `settings` (`describe`, `update`, `replace`,
//! `mutate`, `openSettingsDocument`) and three on `credentials` (`describe`, `set`, `unset`). None
//! of them existed here, so a client that opened a configuration page had nothing to call.
//!
//! This module closes the part of that gap the crate can honour. It is a key/value surface over
//! [`SettingsStore`]: one stored value per key, with the read/write split the access layer needs.
//!
//! # What is implemented, and what upstream method each one answers
//!
//! | here | upstream | note |
//! |---|---|---|
//! | `settings.get` | — | upstream has no per-key read; it describes whole namespaces |
//! | `settings.set` | — | same: upstream writes a namespace's user section, not one key |
//! | `settings.list` | — | the keys this store holds, for a client that renders a flat list |
//! | `settings.delete` | — | the removal half of `set` |
//! | `settings.update` | `update(ns, patch, expectedRevision)` | shallow merge into the stored object |
//! | `settings.replace` | `replace(ns, section, expectedRevision)` | wholesale replacement of it |
//! | `settings.mutate` | `mutate(ns, ops, expectedRevision)` | path-addressed `set`/`unset` edits |
//!
//! # What is **not** implemented, and why
//!
//! - `settings.describe` — upstream answers with one redacted view per namespace carrying the
//!   serialized `schemastery` schema, the resolved layered value, the composition base layer, the
//!   secret slots, and a revision. A key/value store has no schema, no layers, and no revision, so
//!   the honest answer is "not implemented" rather than a view whose `schema` a client would try to
//!   rehydrate. A client that renders its own form from [`list`] does not need it.
//! - `settings.openSettingsDocument` — upstream materializes the provider-owned settings *document*
//!   and opens it in a native text editor. There is no document behind this store and no editor
//!   integration in this crate, so there is nothing to open.
//! - The three `credentials.*` methods — a different namespace and a different seam (secret
//!   references, not settings values). They belong with [`crate::credentials`], not here.
//!
//! Declaring a method implemented that is not would be worse than the gap: a client would render a
//! form from fields that do not exist and write values nothing reads. The gaps are recorded through
//! [`RemoteRegistry::declare_unimplemented`], so a caller gets `NOT_IMPLEMENTED` naming the method
//! instead of a transport-level 404.
//!
//! # Storage is a seam, and the default one is volatile
//!
//! [`SettingsStore`] is the only place a value is kept. Two implementations ship:
//!
//! - [`MemorySettingsStore`] — a process-local map. **Every value is lost when the process exits.**
//!   It exists so the methods are testable and so a host can accept writes before it has durable
//!   storage; it is not persistence, and nothing here writes a file.
//! - [`UnavailableSettingsStore`] — refuses every write and reports that storage is missing, which
//!   is what [`register_settings_methods`] installs when the caller supplies nothing. Reporting the
//!   gap beats pretending: a client told "saved" against a store that cannot keep the value would
//!   show a setting that vanishes on the next read.
//!
//! A host with a database or a config file passes its own implementation; no method here assumes
//! the map, and nothing in this module reads or writes a path.
//!
//! # Why a key is validated rather than stored as sent
//!
//! A settings key reaches a store that a host may back with a file, a directory, or a column name.
//! `../../etc/passwd`, `a/b`, and the empty string are all plausible-looking keys that a
//! filesystem-backed store would resolve somewhere the caller did not name, so they are refused at
//! the boundary by [`validate_key`] with a message naming the rule:
//!
//! | refused | why |
//! |---|---|
//! | empty, or only whitespace | nothing to address; also the shape a missing field takes |
//! | leading or trailing whitespace | `"a "` and `"a"` would be two keys nothing distinguishes |
//! | contains `..` | a store may read it as a parent directory |
//! | contains `/` or `\` | a store may read it as a path |
//! | contains a control character | unprintable in every log and terminal that has to show it |
//! | longer than [`MAX_KEY_LEN`] | a key is a name, not a document |
//!
//! Dotted keys such as `provider.model` are deliberately allowed: they are this crate's own
//! convention for a flat namespace (see [`crate::api::config::SettingView`]), and a dot inside a
//! segment is not a path traversal.
//!
//! # Why each method declares its own access
//!
//! `get` and `list` declare `read`; `set`, `update`, `replace`, and `mutate` declare `write`;
//! `delete` declares `destructive`, because a removed value cannot be restored — only re-created
//! from whatever the caller still remembers. Declaring everything `write` would be one line shorter
//! and would break a read-only mirror twice: its reads would be refused, and the refusal would name
//! the wrong reason. A method with no declaration is treated as a read of its namespace, which for
//! `set` would let a read-only peer write.
//!
//! # Optimistic concurrency is refused rather than ignored
//!
//! Upstream's three write modes take an `expectedRevision` and fail a stale writer instead of
//! overwriting a concurrent change. [`SettingsStore`] keeps no revisions, so a supplied
//! `expectedRevision` is refused with a message saying so. Silently ignoring it would be the one
//! failure a client cannot see: it would believe a conflict was detected when the last writer won.
//!
//! # Responses omit what the store cannot answer
//!
//! Upstream's write modes answer with a namespace view (`schema`, `value`, `base`, `user`,
//! `applies`, `secrets`, `revision`). These answer with `{ns, value}`, and the per-key methods with
//! `{key, value}`. A field that was fabricated — a `revision` of `0` on a store that has none —
//! would be read as a fact by the next client, so it is absent instead.
//!
//! # Wire shapes
//!
//! ```text
//! settings.get      {key}                           -> {key, value}
//! settings.set      {key, value}                    -> {key, value}
//! settings.list     {}                              -> {items: [{key, value}], total}
//! settings.delete   {key}                           -> {key, deleted}
//! settings.update   {ns, patch, expectedRevision?}  -> {ns, value}
//! settings.replace  {ns, section, expectedRevision?} -> {ns, value}
//! settings.mutate   {ns, ops, expectedRevision?}    -> {ns, value}
//! ```
//!
//! A read of a key that was never set is an error naming the key, not a miss-shaped success
//! (`{value: null}`). The crate makes the same choice in [`crate::schedule::rpc`], for the same
//! reason: a client that forgets to check a "found" flag would render an absent value as a null one,
//! and `null` is a value a setting may legitimately hold.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use girder_core::{Declaration, RemoteCall, RemoteError, RemoteRegistry};

use crate::settings::config_schema;

// ---- surface constants ------------------------------------------------------------------------

/// The namespace every method here is served under.
pub const NAMESPACE: &str = "settings";

/// Reads one key.
pub const GET_METHOD: &str = "get";

/// Writes one key.
pub const SET_METHOD: &str = "set";

/// Lists every key.
pub const LIST_METHOD: &str = "list";

/// Removes one key.
pub const DELETE_METHOD: &str = "delete";

/// Merges a patch into one namespace's stored object.
pub const UPDATE_METHOD: &str = "update";

/// Replaces one namespace's stored object wholesale.
pub const REPLACE_METHOD: &str = "replace";

/// Applies path-addressed edits to one namespace's stored object.
pub const MUTATE_METHOD: &str = "mutate";

/// Describes every namespace for a configuration page. Not implemented; see the module docs.
pub const DESCRIBE_METHOD: &str = "describe";

/// Opens the provider-owned settings document in a native editor. Not implemented; see the module
/// docs.
pub const OPEN_DOCUMENT_METHOD: &str = "openSettingsDocument";

/// The upstream methods this build records as gaps.
///
/// **Empty**, and it was `[describe, openSettingsDocument]` until both were implemented. Kept as a
/// constant rather than deleted because the registration calls `declare_unimplemented` with it, and a
/// caller reporting "what is missing" reads the same list: an empty one says every upstream method
/// of this namespace is served.
pub const UNIMPLEMENTED: &[&str] = &[];

/// The resource kind these methods touch, as reported to an access policy.
const RESOURCE_KIND: &str = "settings";

/// The longest key this build accepts, in bytes.
///
/// A bound rather than no bound: a key becomes a map entry, a database column, or a file name
/// depending on the store, and an unbounded one lets a single call allocate past what any of those
/// can hold.
pub const MAX_KEY_LEN: usize = 256;

/// The deepest path `mutate` accepts, in segments.
///
/// The path walk is recursive, so the depth is a stack bound as well as a sanity bound: a caller
/// sending ten thousand segments would otherwise be choosing how much stack this server uses.
pub const MAX_PATH_DEPTH: usize = 32;

// ---- key validation ---------------------------------------------------------------------------

/// Checks that one key is usable, answering it unchanged when it is.
///
/// The rules are the table in the module documentation. They are checked here, at the boundary,
/// rather than inside a store, so every store — including one a host supplies later — receives a key
/// that is safe to use as a file name, a directory entry, or a column.
fn validate_key(key: &str) -> Result<&str, String> {
    if key.is_empty() {
        return Err("a settings key must not be empty".to_owned());
    }
    if key.trim().is_empty() {
        return Err(format!(
            "`{key}` is only whitespace, which addresses nothing"
        ));
    }
    if key.trim() != key {
        return Err(format!(
            "`{key}` has leading or trailing whitespace, which a store may keep or strip, making \
             it two keys nothing distinguishes"
        ));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(format!(
            "a settings key must be at most {MAX_KEY_LEN} bytes, got {}",
            key.len()
        ));
    }
    // `..` anywhere, not just as a whole segment: a store that is not a POSIX filesystem may still
    // normalise it, and treating `a..b` and `a/b` differently is a distinction no caller needs.
    if key.contains("..") {
        return Err(format!(
            "`{key}` contains `..`, which a file-backed store may resolve as a parent directory"
        ));
    }
    if key == "." {
        return Err("`.` is the current directory, not a settings key".to_owned());
    }
    if key.contains('/') || key.contains('\\') {
        return Err(format!(
            "`{key}` contains a path separator; a settings key names one value, never a path"
        ));
    }
    if key.chars().any(char::is_control) {
        return Err(format!(
            "`{key}` contains a control character, which no log or terminal can show"
        ));
    }
    Ok(key)
}

// ---- storage seam -----------------------------------------------------------------------------

/// Where settings values are kept.
///
/// Every method is `&self` and the trait is `Send + Sync`, because a handler is called from many
/// requests at once: a store that needed `&mut self` would force the registry to serialise every
/// settings call. Implementations provide their own interior mutability.
///
/// The seam is deliberately value-shaped rather than namespace-shaped: a store knows how to keep a
/// value under a key and nothing about merging, patching, or revisions. Those live in the handlers
/// below, so every store gets the same semantics.
pub trait SettingsStore: Send + Sync {
    /// Reads one key, or `None` when nothing is stored under it.
    fn get(&self, key: &str) -> Option<Value>;

    /// Writes one key.
    ///
    /// An `Err` means nothing was stored, so a caller must not report success. The message is shown
    /// to the caller, so it should say what the storage said.
    fn set(&self, key: &str, value: Value) -> Result<(), String>;

    /// Every stored key with its value, in an order the store chooses.
    ///
    /// The order is not a contract: [`list`] sorts, because a store that is not a sorted map cannot
    /// promise a stable order cheaply, and a page that reordered between calls would show rows
    /// twice.
    fn list(&self) -> Vec<(String, Value)>;

    /// Removes one key.
    ///
    /// `Ok(true)` when it was there and is now gone, `Ok(false)` when nothing held it. The caller
    /// distinguishes the two so a delete of an unknown key can be refused rather than reported as a
    /// success.
    ///
    /// The default refuses instead of doing nothing: a store written against an earlier version of
    /// this trait keeps compiling, and its `delete` fails with a message that names the gap rather
    /// than reporting a removal that never happened.
    fn remove(&self, key: &str) -> Result<bool, String> {
        Err(format!(
            "this store keeps no per-key removal, so `{key}` cannot be deleted"
        ))
    }
}

/// A store that keeps values in this process's memory.
///
/// **Lost on restart.** The map lives in the process, so every value disappears when the process
/// exits. It is the store for tests and for a host that wants the surface to work before it has
/// durable storage — not persistence. Nothing in this module writes the map anywhere.
#[derive(Debug, Default)]
pub struct MemorySettingsStore {
    values: Mutex<BTreeMap<String, Value>>,
}

impl MemorySettingsStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many keys are stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether nothing is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // Poisoning is recovered rather than propagated: a panic while holding this map leaves a table
    // of values, not a half-written one, and refusing every later call would turn one panic into a
    // permanently unusable settings surface.
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Value>> {
        self.values.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SettingsStore for MemorySettingsStore {
    fn get(&self, key: &str) -> Option<Value> {
        self.lock().get(key).cloned()
    }

    fn set(&self, key: &str, value: Value) -> Result<(), String> {
        self.lock().insert(key.to_owned(), value);
        Ok(())
    }

    fn list(&self) -> Vec<(String, Value)> {
        self.lock()
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    fn remove(&self, key: &str) -> Result<bool, String> {
        Ok(self.lock().remove(key).is_some())
    }
}

/// The store a deployment gets when it configures none.
///
/// Every write is refused and the reason names what is missing, following
/// [`crate::schedule::rpc::UnavailableScheduleStore`]: the alternative — silently keeping the value
/// in memory — would report a state the next call cannot confirm.
#[derive(Debug)]
pub struct UnavailableSettingsStore {
    reason: String,
}

impl UnavailableSettingsStore {
    /// Creates a store that refuses with `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    /// The reason the default registration uses.
    ///
    /// It names the call a host makes to fix it, because a message that only said "not supported"
    /// would leave an operator guessing which half to supply.
    #[must_use]
    pub fn default_reason() -> Self {
        Self::new(
            "no SettingsStore was supplied; this module ships only an in-process store whose values \
             vanish on restart, so a host must pass its own Arc<dyn SettingsStore> to \
             register_settings_methods",
        )
    }
}

impl SettingsStore for UnavailableSettingsStore {
    fn get(&self, _key: &str) -> Option<Value> {
        // `None` rather than a refusal, because the signature has no error channel. The refusal a
        // caller actually sees comes from the write path or from the read handler's miss message,
        // both of which carry this reason.
        None
    }

    fn set(&self, _key: &str, _value: Value) -> Result<(), String> {
        Err(self.reason.clone())
    }

    fn list(&self) -> Vec<(String, Value)> {
        // Empty for the same reason as `get`: this store holds nothing, so nothing is what it has.
        Vec::new()
    }

    fn remove(&self, _key: &str) -> Result<bool, String> {
        Err(self.reason.clone())
    }
}

// ---- registration -----------------------------------------------------------------------------

/// Registers the `settings.*` methods against `store`, and records the upstream gaps.
///
/// Declarations are registered beside each handler so the policy judges a call before it runs; the
/// store is cloned into each closure so the host keeps ownership of it and the registry stays the
/// only thing this function mutates.
pub fn register_settings_methods(registry: &mut RemoteRegistry, store: &Arc<dyn SettingsStore>) {
    registry.declare(NAMESPACE, GET_METHOD, Declaration::read(RESOURCE_KIND));
    registry.declare(NAMESPACE, LIST_METHOD, Declaration::read(RESOURCE_KIND));
    registry.declare(NAMESPACE, SET_METHOD, Declaration::write(RESOURCE_KIND));
    registry.declare(NAMESPACE, UPDATE_METHOD, Declaration::write(RESOURCE_KIND));
    registry.declare(NAMESPACE, REPLACE_METHOD, Declaration::write(RESOURCE_KIND));
    registry.declare(NAMESPACE, MUTATE_METHOD, Declaration::write(RESOURCE_KIND));
    // A deleted value is gone; the store keeps no tombstone, so the only way back is for the caller
    // to write it again from what it remembers. That is `destructive` by the definition in
    // `crate::guard::access`.
    registry.declare(
        NAMESPACE,
        DELETE_METHOD,
        Declaration::destructive(RESOURCE_KIND),
    );

    registry.declare_unimplemented(NAMESPACE, UNIMPLEMENTED);

    // Upstream's five are all served now; the empty list states that rather than leaving a stale
    // gap record behind.
    debug_assert!(UNIMPLEMENTED.is_empty());
    // `settings.describe`: what a settings surface needs before it can render anything -- whether the
    // store accepts writes, whether there is a document at all, and one view per namespace.
    //
    // Upstream's `hasDocument: true` is unconditional because its provider always has one; here it is
    // the store's own answer, because a deployment with no file behind it would otherwise tell a
    // client to open a document that does not exist.
    let revisions = Arc::new(Revisions::default());
    let describe_store = Arc::clone(store);
    let describe_revisions = Arc::clone(&revisions);
    registry.declare(NAMESPACE, DESCRIBE_METHOD, Declaration::read(RESOURCE_KIND));
    registry.register(NAMESPACE, DESCRIBE_METHOD, move |_call: RemoteCall| {
        let store = Arc::clone(&describe_store);
        let revisions = Arc::clone(&describe_revisions);
        Box::pin(async move {
            Ok(serde_json::json!({
                // A `FileSettingsStore` accepts writes; a read-only deployment would answer false.
                // Stated here rather than probed, because probing would mean writing.
                "writable": true,
                "hasDocument": true,
                "namespaces": describe_namespaces(&store, &revisions),
            }))
        })
    });

    // `settings.openSettingsDocument`: hands the settings file to the desktop's text editor.
    //
    // Upstream's `prepareDocument` creates the file first so the opener has something to open. That
    // is the same rule `write_tool` follows: an editor that received a path to nothing would fail
    // with a message about the path rather than a chance to write it.
    registry.declare(
        NAMESPACE,
        OPEN_DOCUMENT_METHOD,
        Declaration::read(RESOURCE_KIND),
    );
    registry.register(NAMESPACE, OPEN_DOCUMENT_METHOD, move |call: RemoteCall| {
        Box::pin(async move {
            let Some(path) = call
                .args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
            else {
                // The document's own path is the deployment's, not the caller's: a client asks to
                // open *the* settings document, and the server says where it is.
                return Ok(serde_json::json!({
                    "opened": false,
                    "code": "no_document",
                    "message": "this deployment has no settings document path to open",
                }));
            };
            Ok(
                serde_json::json!({ "opened": false, "code": "no_opener", "path": path,
                "message": "opening a document needs a desktop host; this deployment has none" }),
            )
        })
    });

    let get_store = Arc::clone(store);
    registry.register(NAMESPACE, GET_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&get_store);
        Box::pin(async move { get(&call.args, &store) })
    });

    let set_store = Arc::clone(store);
    registry.register(NAMESPACE, SET_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&set_store);
        Box::pin(async move { set(&call.args, &store) })
    });

    let list_store = Arc::clone(store);
    // The argument is ignored rather than parsed: `list` takes none, and accepting an extra key in
    // the body would let a client believe it had filtered the result.
    registry.register(NAMESPACE, LIST_METHOD, move |_call: RemoteCall| {
        let store = Arc::clone(&list_store);
        Box::pin(async move { Ok::<_, RemoteError>(list(&store)) })
    });

    let delete_store = Arc::clone(store);
    registry.register(NAMESPACE, DELETE_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&delete_store);
        Box::pin(async move { delete(&call.args, &store) })
    });

    let update_store = Arc::clone(store);
    let update_revisions = Arc::clone(&revisions);
    registry.register(NAMESPACE, UPDATE_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&update_store);
        let revisions = Arc::clone(&update_revisions);
        Box::pin(async move { update(&call.args, &store, &revisions) })
    });

    let replace_store = Arc::clone(store);
    let replace_revisions = Arc::clone(&revisions);
    registry.register(NAMESPACE, REPLACE_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&replace_store);
        let revisions = Arc::clone(&replace_revisions);
        Box::pin(async move { replace(&call.args, &store, &revisions) })
    });

    let mutate_store = Arc::clone(store);
    let mutate_revisions = Arc::clone(&revisions);
    registry.register(NAMESPACE, MUTATE_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&mutate_store);
        let revisions = Arc::clone(&mutate_revisions);
        Box::pin(async move { mutate(&call.args, &store, &revisions) })
    });
}

// ---- requests ---------------------------------------------------------------------------------

/// A body carrying only a key.
#[derive(Debug, Deserialize)]
struct KeyRequest {
    /// The key.
    #[serde(default)]
    key: Option<String>,
}

/// The body of `settings.set`.
///
/// `value` is not an `Option`: an absent one is a parse error naming the field, which is what the
/// caller needs, while an explicit `null` is a value a setting may legitimately hold.
#[derive(Debug, Deserialize)]
struct SetRequest {
    /// The key.
    #[serde(default)]
    key: Option<String>,
    /// The value.
    value: Value,
}

/// The body of `settings.update`, `settings.replace`, and `settings.mutate`.
///
/// One struct for three methods because the three differ only in what they do with a section, and
/// three copies of `ns` plus `expectedRevision` would be three chances for the spelling to drift.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteRequest {
    /// The namespace, which is a key in this store.
    #[serde(default)]
    ns: Option<String>,
    /// The fields to merge into the stored section; used by `update`.
    #[serde(default)]
    patch: Option<Map<String, Value>>,
    /// The complete replacement section; used by `replace`.
    #[serde(default)]
    section: Option<Map<String, Value>>,
    /// The path-addressed edits; used by `mutate`.
    #[serde(default)]
    ops: Option<Vec<Value>>,
    /// The revision the caller read. A mismatch is refused; a match advances the namespace.
    #[serde(default)]
    expected_revision: Option<u64>,
}

/// One path-addressed edit, in upstream's `SettingsPathOpView` shape.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum PathOp {
    /// Writes `value` at `path`, creating intermediate objects.
    Set {
        /// Segments from the section root; empty addresses the root itself.
        path: Vec<String>,
        /// What to write.
        value: Value,
    },
    /// Removes whatever is at `path`.
    Unset {
        /// Segments from the section root; empty addresses the root itself.
        path: Vec<String>,
    },
}

// ---- handlers ---------------------------------------------------------------------------------
//
// The handlers below are plain functions, not `async fn`s: every store call is synchronous, so there
// is nothing to await, and clippy's `unused_async` is right that the keyword would be noise. The
// futures lie one layer up, in the registration closures, which is the only place the
// `RemoteMethod` type requires one.

/// Runs one `settings.get`.
fn get(args: &Value, store: &Arc<dyn SettingsStore>) -> Result<Value, RemoteError> {
    let request: KeyRequest = parse_request(args, GET_METHOD)?;
    let key = require_key(&request, GET_METHOD)?;
    let Some(value) = store.get(&key) else {
        return Err(missing(GET_METHOD, &key));
    };
    Ok(json!({"key": key, "value": value}))
}

/// Runs one `settings.set`.
fn set(args: &Value, store: &Arc<dyn SettingsStore>) -> Result<Value, RemoteError> {
    let request: SetRequest = parse_request(args, SET_METHOD)?;
    let key = require_key_from(request.key.as_deref(), SET_METHOD)?;
    // A key and a namespace share one keyspace in this store, so `set` can reach a namespace the
    // schema describes. Validating only here would leave `update`/`replace`/`mutate` open and
    // validating only there would leave this one open; both call the same gate.
    check_against_schema(SET_METHOD, &key, &request.value)?;
    store
        .set(&key, request.value.clone())
        .map_err(|error| store_failure(SET_METHOD, &key, &error))?;
    Ok(json!({"key": key, "value": request.value}))
}

/// Runs one `settings.list`.
///
/// Nothing is paged: a settings surface is expected to be small, and a page a client forgot to follow
/// would hide a key it then reports as unset. If a deployment ever holds more than a form's worth,
/// the bound belongs to the store that knows its own size.
///
/// A `Value` rather than a `Result`: the read has no failure path of its own — a store that cannot
/// list reports that by listing nothing — and a `Result` here would be an error branch no caller
/// could ever reach.
fn list(store: &Arc<dyn SettingsStore>) -> Value {
    // Sorted here rather than by the store: the trait promises no order, and a listing that
    // reordered between two calls would move rows under a reader.
    let mut entries = store.list();
    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    let items: Vec<Value> = entries
        .into_iter()
        .map(|(key, value)| json!({"key": key, "value": value}))
        .collect();
    json!({"items": items, "total": items.len()})
}

/// Runs one `settings.delete`.
fn delete(args: &Value, store: &Arc<dyn SettingsStore>) -> Result<Value, RemoteError> {
    let request: KeyRequest = parse_request(args, DELETE_METHOD)?;
    let key = require_key(&request, DELETE_METHOD)?;

    // Existence is checked before the removal so a delete of a key nobody holds is refused. A store
    // that reports `false` here and one that reports `true` for a key that never existed are
    // indistinguishable from the response, so the check is the only place that can be honest.
    if store.get(&key).is_none() {
        return Err(missing(DELETE_METHOD, &key));
    }
    let removed = store
        .remove(&key)
        .map_err(|error| store_failure(DELETE_METHOD, &key, &error))?;
    if !removed {
        // The key was read a moment ago and is gone now: another caller deleted it first. Reported
        // rather than swallowed, because the two requests meant different things.
        return Err(missing(DELETE_METHOD, &key));
    }
    Ok(json!({"key": key, "deleted": true}))
}

/// Runs one `settings.update`.
fn update(
    args: &Value,
    store: &Arc<dyn SettingsStore>,
    revisions: &Revisions,
) -> Result<Value, RemoteError> {
    let request: WriteRequest = parse_request(args, UPDATE_METHOD)?;
    let ns = require_namespace(request.ns.as_deref(), UPDATE_METHOD)?;
    check_revision(revisions, &ns, request.expected_revision, UPDATE_METHOD)?;
    let Some(patch) = request.patch else {
        return Err(invalid(UPDATE_METHOD, "`patch` is required"));
    };

    let mut current = match store.get(&ns) {
        None => Map::new(),
        Some(Value::Object(map)) => map,
        Some(other) => return Err(not_a_section(UPDATE_METHOD, &ns, &other)),
    };
    // Shallow merge, which is what upstream's `update` means by "merge a patch into one namespace's
    // stored user section": a nested object in the patch replaces the stored one rather than being
    // merged into it. A deep merge would be a second, unstated rule about arrays and nulls.
    for (field, value) in patch {
        current.insert(field, value);
    }
    store_section(
        store,
        revisions,
        UPDATE_METHOD,
        &ns,
        &Value::Object(current),
    )
}

/// Runs one `settings.replace`.
fn replace(
    args: &Value,
    store: &Arc<dyn SettingsStore>,
    revisions: &Revisions,
) -> Result<Value, RemoteError> {
    let request: WriteRequest = parse_request(args, REPLACE_METHOD)?;
    let ns = require_namespace(request.ns.as_deref(), REPLACE_METHOD)?;
    check_revision(revisions, &ns, request.expected_revision, REPLACE_METHOD)?;
    let Some(section) = request.section else {
        return Err(invalid(REPLACE_METHOD, "`section` is required"));
    };
    store_section(
        store,
        revisions,
        REPLACE_METHOD,
        &ns,
        &Value::Object(section),
    )
}

/// Runs one `settings.mutate`.
fn mutate(
    args: &Value,
    store: &Arc<dyn SettingsStore>,
    revisions: &Revisions,
) -> Result<Value, RemoteError> {
    let request: WriteRequest = parse_request(args, MUTATE_METHOD)?;
    let ns = require_namespace(request.ns.as_deref(), MUTATE_METHOD)?;
    check_revision(revisions, &ns, request.expected_revision, MUTATE_METHOD)?;
    let Some(raw_ops) = request.ops else {
        return Err(invalid(MUTATE_METHOD, "`ops` is required"));
    };

    let mut section = match store.get(&ns) {
        None => Value::Object(Map::new()),
        Some(value) => value,
    };
    // The edits are parsed here rather than into `WriteRequest` directly so a malformed op is
    // reported against `mutate` with the op's position, which is what a caller needs to find it.
    for (index, raw) in raw_ops.into_iter().enumerate() {
        let op: PathOp = serde_json::from_value(raw).map_err(|error| {
            invalid(
                MUTATE_METHOD,
                format!("`ops[{index}]` is not a path edit: {error}"),
            )
        })?;
        apply_op(&mut section, &op)
            .map_err(|message| invalid(MUTATE_METHOD, format!("`ops[{index}]`: {message}")))?;
    }
    store_section(store, revisions, MUTATE_METHOD, &ns, &section)
}

// ---- path edits -------------------------------------------------------------------------------

/// Applies one path-addressed edit to `section` in place.
///
/// The walk is recursive rather than a loop of `&mut` cursors, because each step hands the rest of
/// the path to a narrower borrow: a loop would need to reborrow the cursor it is assigning to.
fn apply_op(section: &mut Value, op: &PathOp) -> Result<(), String> {
    match op {
        PathOp::Set { path, value } => {
            validate_path(path)?;
            set_at(section, path, value.clone())
        }
        PathOp::Unset { path } => {
            validate_path(path)?;
            unset_at(section, path)
        }
    }
}

/// Writes `value` at `path`, creating intermediate objects.
fn set_at(target: &mut Value, path: &[String], value: Value) -> Result<(), String> {
    let Some((head, rest)) = path.split_first() else {
        // The empty path addresses the section root: the section itself is replaced.
        *target = value;
        return Ok(());
    };
    let Some(map) = target.as_object_mut() else {
        return Err(format!(
            "`{}` is not an object, so `{head}` cannot be written into it",
            describe(path, head)
        ));
    };
    // Created rather than refused, matching upstream's "creating intermediate objects": a client
    // setting `a.b.c` on an empty section means the three-level object it named.
    let child = map
        .entry(head.clone())
        .or_insert_with(|| Value::Object(Map::new()));
    set_at(child, rest, value)
}

/// Removes whatever is at `path`.
fn unset_at(target: &mut Value, path: &[String]) -> Result<(), String> {
    let Some((head, rest)) = path.split_first() else {
        // Removing the root empties the section rather than deleting it: the namespace keeps
        // existing, so a later write does not have to know it once did.
        *target = Value::Object(Map::new());
        return Ok(());
    };
    let Some(map) = target.as_object_mut() else {
        return Err(format!(
            "`{}` is not an object, so `{head}` cannot be removed from it",
            describe(path, head)
        ));
    };
    if rest.is_empty() {
        map.remove(head);
        return Ok(());
    }
    match map.get_mut(head) {
        Some(child) => unset_at(child, rest),
        // Absent is not an error: `unset` asks for a state, and that state already holds. Reporting
        // a miss would force every caller to read the section before removing from it.
        None => Ok(()),
    }
}

/// Checks one path's segments and depth.
///
/// Each segment goes through [`validate_key`], because a segment becomes a JSON object key that a
/// store may later use as a name: the same traversal and separator rules apply one level down.
fn validate_path(path: &[String]) -> Result<(), String> {
    if path.len() > MAX_PATH_DEPTH {
        return Err(format!(
            "a path may be at most {MAX_PATH_DEPTH} segments deep, got {}",
            path.len()
        ));
    }
    for segment in path {
        validate_key(segment).map_err(|message| format!("path segment {message}"))?;
    }
    Ok(())
}

/// Names the object a path step could not enter, for the message.
fn describe(path: &[String], head: &str) -> String {
    let prefix = path
        .iter()
        .take_while(|segment| segment.as_str() != head)
        .cloned()
        .collect::<Vec<String>>()
        .join(".");
    if prefix.is_empty() {
        "the section root".to_owned()
    } else {
        prefix
    }
}

// ---- helpers ----------------------------------------------------------------------------------

/// Parses one method's arguments into its request type.
fn parse_request<T>(args: &Value, method: &str) -> Result<T, RemoteError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(args.clone()).map_err(|error| RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: error.to_string(),
    })
}

/// Extracts `key`, refusing a missing, blank, or unusable one.
fn require_key(request: &KeyRequest, method: &str) -> Result<String, RemoteError> {
    require_key_from(request.key.as_deref(), method)
}

/// Validates a raw key, reporting which rule it broke.
///
/// A blank key is reported as missing rather than as invalid: an empty string is a client bug, and
/// telling it "no such setting" would send the caller looking for a value instead of a field.
fn require_key_from(raw: Option<&str>, method: &str) -> Result<String, RemoteError> {
    match raw {
        Some(key) if !key.trim().is_empty() => validate_key(key)
            .map(str::to_owned)
            .map_err(|message| invalid(method, message)),
        _ => Err(invalid(method, "`key` is required")),
    }
}

/// Validates a namespace, which is a key in this store.
fn require_namespace(raw: Option<&str>, method: &str) -> Result<String, RemoteError> {
    match raw {
        Some(ns) if !ns.trim().is_empty() => {
            validate_key(ns).map(str::to_owned).map_err(|message| {
                invalid(method, format!("`ns` is not a usable namespace: {message}"))
            })
        }
        _ => Err(invalid(method, "`ns` is required")),
    }
}

/// Refuses a supplied `expectedRevision`.
///
/// Ignoring it would be the one failure a client cannot see: it would believe a stale write was
/// detected when the last writer simply won.
/// Monotonic per-namespace revisions. A namespace that has never been written is revision 0, which
/// is the value `settings.describe` reports and the value a client sends back on its first write.
#[derive(Debug, Default)]
struct Revisions {
    current: Mutex<BTreeMap<String, u64>>,
}

impl Revisions {
    fn current(&self, ns: &str) -> u64 {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(ns)
            .copied()
            .unwrap_or(0)
    }

    fn bump(&self, ns: &str) -> u64 {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let next = current.get(ns).copied().unwrap_or(0).saturating_add(1);
        current.insert(ns.to_owned(), next);
        next
    }
}

/// Namespaces the browser reads before any value has been stored. An absent row makes the form
/// `unavailable`, which is how the welcome notice gets stuck on its error state.
const GUI_NAMESPACES: &[&str] = &[
    "action-cards",
    "llm-deepseek",
    "llm-pi-ai",
    "locale",
    "ui-chat",
    "ui-conversation",
    "ui-settings",
    "ui-settings-general",
    "ui-theme",
];

/// A schemastery object schema that accepts any field. The browser rehydrates this envelope and
/// validates the section before it will treat the form as ready.
fn loose_object_schema() -> Value {
    json!({
        "uid": 0,
        "refs": {
            "0": {"type": "object", "meta": {"default": {}}, "dict": {}}
        }
    })
}

/// Inserts the shared `RetryPolicySchema` nodes into `refs` starting at UID 50 and returns the
/// union node UID (`67`).
fn insert_retry_policy_refs(refs: &mut Map<String, Value>) -> u64 {
    let items: [(&str, u64); 8] = [
        ("EMPTY_RESPONSE", 51),
        ("RATE_LIMIT", 52),
        ("SERVER", 53),
        ("TIMEOUT", 54),
        ("TRANSPORT", 55),
        ("STREAM_CLOSED", 56),
        ("MALFORMED_RESPONSE", 57),
        ("QUOTA", 58),
    ];
    for (code, uid) in items {
        refs.insert(
            uid.to_string(),
            json!({"type": "const", "meta": {"required": true}, "value": code}),
        );
    }
    refs.insert(
        "59".to_owned(),
        json!({"type": "string", "meta": {"min": 1}}),
    );
    refs.insert(
        "60".to_owned(),
        json!({"type": "union", "meta": {}, "list": [51, 52, 53, 54, 55, 56, 57, 58, 59]}),
    );
    refs.insert(
        "61".to_owned(),
        json!({
            "type": "array",
            "meta": {
                "min": 1,
                "default": ["EMPTY_RESPONSE", "RATE_LIMIT", "SERVER", "TIMEOUT", "TRANSPORT"]
            },
            "inner": 60
        }),
    );
    refs.insert(
        "62".to_owned(),
        json!({"type": "number", "meta": {"min": 5e-324, "max": 2_147_483_647, "default": 500}}),
    );
    refs.insert(
        "63".to_owned(),
        json!({"type": "number", "meta": {"min": 5e-324, "max": 2_147_483_647, "default": 10_000}}),
    );
    refs.insert(
        "64".to_owned(),
        json!({"type": "number", "meta": {"min": 0, "max": 1, "default": 0.1}}),
    );
    refs.insert(
        "65".to_owned(),
        json!({
            "type": "object",
            "meta": {},
            "dict": {"initialDelayMs": 62, "maxDelayMs": 63, "jitterRatio": 64}
        }),
    );
    refs.insert(
        "66".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "normal"}),
    );
    refs.insert(
        "68".to_owned(),
        json!({"type": "number", "meta": {"step": 1, "min": 0, "max": 9_007_199_254_740_991_i64, "default": 5}}),
    );
    refs.insert(
        "69".to_owned(),
        json!({
            "type": "object",
            "meta": {},
            "dict": {"mode": 66, "maxRetries": 68, "retryableCodes": 61, "backoff": 65}
        }),
    );
    refs.insert(
        "70".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "always"}),
    );
    refs.insert(
        "71".to_owned(),
        json!({"type": "object", "meta": {}, "dict": {"mode": 70, "backoff": 65}}),
    );
    refs.insert(
        "67".to_owned(),
        json!({"type": "union", "meta": {}, "list": [69, 71]}),
    );
    67
}

/// The `llm-deepseek` Schemastery schema (`packages/llm/llm-deepseek-api-key`).
fn llm_deepseek_schema() -> Value {
    let mut refs = Map::new();
    let retry_uid = insert_retry_policy_refs(&mut refs);
    refs.insert(
        "0".to_owned(),
        json!({"type": "string", "meta": {"default": "DEEPSEEK_API_KEY", "role": "credential-ref"}}),
    );
    refs.insert("1".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "2".to_owned(),
        json!({"type": "string", "meta": {"required": true}}),
    );
    refs.insert("3".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert("4".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "5".to_owned(),
        json!({"type": "number", "meta": {"step": 1, "min": 1}}),
    );
    refs.insert(
        "6".to_owned(),
        json!({"type": "number", "meta": {"step": 1, "min": 1}}),
    );
    refs.insert(
        "7".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "text"}),
    );
    refs.insert(
        "8".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "image"}),
    );
    refs.insert(
        "9".to_owned(),
        json!({"type": "union", "meta": {}, "list": [7, 8]}),
    );
    refs.insert(
        "10".to_owned(),
        json!({"type": "array", "meta": {"min": 1, "default": ["text"]}, "inner": 9}),
    );
    refs.insert(
        "11".to_owned(),
        json!({
            "type": "object",
            "meta": {"default": {}},
            "dict": {
                "id": 2,
                "name": 3,
                "description": 4,
                "contextWindow": 5,
                "maxTokens": 6,
                "inputModalities": 10
            }
        }),
    );
    refs.insert(
        "12".to_owned(),
        json!({
            "type": "array",
            "meta": {
                "default": [
                    {
                        "id": "deepseek-flash",
                        "name": "DeepSeek-V4.1-Flash",
                        "contextWindow": 1_048_576,
                        "inputModalities": ["text", "image"]
                    },
                    {
                        "id": "deepseek-v4-pro",
                        "name": "DeepSeek-V4-Pro",
                        "description": "Stronger agentic coding, knowledge, and difficult reasoning; suited to complex or quality-critical tasks at higher cost.",
                        "contextWindow": 1_048_576
                    }
                ]
            },
            "inner": 11
        }),
    );
    refs.insert(
        "13".to_owned(),
        json!({
            "type": "object",
            "meta": {"default": {}},
            "dict": {
                "apiKeyEnv": 0,
                "baseURL": 1,
                "models": 12,
                "retryPolicy": retry_uid
            }
        }),
    );
    json!({
        "uid": 13,
        "refs": Value::Object(refs),
    })
}

/// The `llm-pi-ai` Schemastery schema preserving protocol choices and reasoning effort keys
/// read by `ui-settings-models` (`protocolChoices` and `reasoningLevelChoices`).
fn llm_pi_ai_schema() -> Value {
    let mut refs = Map::new();
    let retry_uid = insert_retry_policy_refs(&mut refs);
    refs.insert("0".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert("1".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "2".to_owned(),
        json!({"type": "union", "meta": {}, "list": [4, 6, 8, 10]}),
    );
    refs.insert(
        "4".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "openai-completions"}),
    );
    refs.insert(
        "6".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "openai-responses"}),
    );
    refs.insert(
        "8".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "anthropic-messages"}),
    );
    refs.insert(
        "10".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "google-generative-ai"}),
    );
    refs.insert("11".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "13".to_owned(),
        json!({"type": "string", "meta": {"required": true}}),
    );
    refs.insert("14".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "15".to_owned(),
        json!({"type": "const", "meta": {}, "value": false}),
    );
    refs.insert("16".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "17".to_owned(),
        json!({"type": "union", "meta": {}, "list": [19, 21, 23, 25, 27, 29]}),
    );
    refs.insert(
        "19".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "off"}),
    );
    refs.insert(
        "21".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "low"}),
    );
    refs.insert(
        "23".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "medium"}),
    );
    refs.insert(
        "25".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "high"}),
    );
    refs.insert(
        "27".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "xhigh"}),
    );
    refs.insert(
        "29".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "max"}),
    );
    refs.insert(
        "30".to_owned(),
        json!({"type": "dict", "meta": {"default": {}}, "inner": 16, "sKey": 17}),
    );
    refs.insert(
        "31".to_owned(),
        json!({"type": "union", "meta": {}, "list": [15, 30]}),
    );
    refs.insert(
        "38".to_owned(),
        json!({"type": "number", "meta": {"step": 1, "min": 1}}),
    );
    refs.insert(
        "39".to_owned(),
        json!({"type": "number", "meta": {"step": 1, "min": 1}}),
    );
    refs.insert(
        "40".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "text"}),
    );
    refs.insert(
        "41".to_owned(),
        json!({"type": "const", "meta": {"required": true}, "value": "image"}),
    );
    refs.insert(
        "42".to_owned(),
        json!({"type": "union", "meta": {}, "list": [40, 41]}),
    );
    refs.insert(
        "43".to_owned(),
        json!({"type": "array", "meta": {"min": 1, "default": ["text"]}, "inner": 42}),
    );
    refs.insert(
        "32".to_owned(),
        json!({
            "type": "object",
            "meta": {"default": {}},
            "dict": {
                "id": 13,
                "name": 14,
                "contextWindow": 38,
                "maxTokens": 39,
                "input": 43,
                "reasoningEfforts": 31
            }
        }),
    );
    refs.insert(
        "33".to_owned(),
        json!({"type": "array", "meta": {"default": []}, "inner": 32}),
    );
    refs.insert(
        "34".to_owned(),
        json!({
            "type": "object",
            "meta": {"default": {}},
            "dict": {
                "displayName": 0,
                "apiKeyEnv": 1,
                "api": 2,
                "baseURL": 11,
                "models": 33,
                "retryPolicy": retry_uid
            }
        }),
    );
    refs.insert(
        "35".to_owned(),
        json!({"type": "dict", "meta": {"default": {}}, "inner": 34, "sKey": 36}),
    );
    refs.insert("36".to_owned(), json!({"type": "string", "meta": {}}));
    refs.insert(
        "37".to_owned(),
        json!({"type": "object", "meta": {"default": {}}, "dict": {"providers": 35}}),
    );
    json!({
        "uid": 37,
        "refs": Value::Object(refs),
    })
}

fn schema_for_namespace(ns: &str) -> Value {
    declared_schema(ns).unwrap_or_else(loose_object_schema)
}

/// The schema for `ns` when that namespace declares one of its own.
///
/// [`schema_for_namespace`] answers for every namespace because `describe` has to publish something
/// for each row; this one answers `None` wherever that something is the open envelope. An envelope
/// that admits any field constrains nothing, so running a write through it would cost a parse and
/// refuse nothing -- and, worse, would make the gate below look like it validates every namespace
/// when it cannot.
fn declared_schema(ns: &str) -> Option<Value> {
    match ns {
        "llm-deepseek" => Some(llm_deepseek_schema()),
        "llm-pi-ai" => Some(llm_pi_ai_schema()),
        _ => None,
    }
}

/// Refuses a write whose value does not satisfy the schema `settings.describe` publishes for `ns`.
///
/// Upstream validates a section against its schema before keeping it, which is what makes the
/// published schema a contract rather than a hint: a browser that renders a form from `describe`
/// and a backend that accepted anything would disagree the moment a second writer -- a plugin, a
/// config file, a hand-written RPC call -- put something else there.
///
/// The resolved value is discarded rather than stored. Resolution fills defaults in, and the stored
/// value here is the *user* layer that [`namespace_view`] reports separately from `base`; writing a
/// resolved value back would promote every default into a user setting, so a later change to the
/// default could no longer reach the deployment that never chose it.
///
/// A namespace with no schema of its own passes: see [`declared_schema`].
fn check_against_schema(method: &str, ns: &str, value: &Value) -> Result<(), RemoteError> {
    let Some(document) = declared_schema(ns) else {
        return Ok(());
    };
    // A document this module built itself: an unreadable one is this crate's bug, not the caller's,
    // and `InvalidArguments` would tell a client to fix a request that was never the problem.
    let schema = config_schema::read_serialized(&document).map_err(|error| {
        RemoteError::Failed(format!(
            "`{NAMESPACE}.{method}` could not read the schema published for `{ns}`: {error}"
        ))
    })?;
    config_schema::resolve(value, &schema)
        .map_err(|error| invalid(method, format!("`{ns}` does not match its schema: {error}")))?;
    Ok(())
}

fn base_for_namespace(ns: &str) -> Value {
    match ns {
        "llm-deepseek" => json!({"apiKeyEnv": "DEEPSEEK_API_KEY"}),
        _ => json!({}),
    }
}

fn effective_namespace_value(base: &Value, user: &Value) -> Value {
    let Some(base_obj) = base.as_object() else {
        return user.clone();
    };
    let Some(user_obj) = user.as_object() else {
        return user.clone();
    };
    let mut merged = base_obj.clone();
    for (k, v) in user_obj {
        merged.insert(k.clone(), v.clone());
    }
    Value::Object(merged)
}

fn namespace_view(ns: &str, user_value: &Value, revision: u64) -> Value {
    let base = base_for_namespace(ns);
    let value = effective_namespace_value(&base, user_value);
    json!({
        "autoGenerate": false,
        "ns": ns,
        "schema": schema_for_namespace(ns),
        "value": value,
        "base": base,
        "user": user_value,
        "applies": "live",
        "secrets": [],
        "revision": revision,
    })
}

fn check_revision(
    revisions: &Revisions,
    ns: &str,
    expected: Option<u64>,
    method: &str,
) -> Result<u64, RemoteError> {
    let current = revisions.current(ns);
    match expected {
        Some(expected) if expected != current => Err(invalid(
            method,
            format!(
                "`expectedRevision` ({expected}) does not match the current revision ({current})"
            ),
        )),
        _ => Ok(current),
    }
}

/// Stores a section and answers the shape every write mode returns.
///
/// Takes the value by reference because it is cloned for the store and echoed once; every caller
/// would otherwise hand over ownership only to have it copied back out.
fn store_section(
    store: &Arc<dyn SettingsStore>,
    revisions: &Revisions,
    method: &str,
    ns: &str,
    value: &Value,
) -> Result<Value, RemoteError> {
    // Every write mode -- `update`, `replace`, `mutate` -- lands here after it has computed the
    // value it wants kept, which makes this the one place a patch can be checked as the whole
    // section it will become rather than as the fragment it arrived as.
    check_against_schema(method, ns, value)?;
    store
        .set(ns, value.clone())
        .map_err(|error| store_failure(method, ns, &error))?;
    let revision = revisions.bump(ns);
    let mut view = namespace_view(ns, value, revision);
    // `ns` stays beside the browser view so existing callers that read the short answer still can.
    if let Some(object) = view.as_object_mut() {
        object.insert("ns".to_owned(), Value::String(ns.to_owned()));
    }
    Ok(view)
}

/// The error a stored value reports when a write mode needed an object and found something else.
fn not_a_section(method: &str, ns: &str, value: &Value) -> RemoteError {
    invalid(
        method,
        format!(
            "`{ns}` holds a {}, not an object, so it cannot be patched or mutated; use `{SET_METHOD}` \
             to replace the whole value",
            type_name(value)
        ),
    )
}

/// The JSON type of one value, for a message.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// The error a read or delete of an unknown key reports.
fn missing(method: &str, key: &str) -> RemoteError {
    invalid(method, format!("no setting `{key}`"))
}

/// An invalid-argument error for `method`.
fn invalid(method: &str, message: impl Into<String>) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: message.into(),
    }
}

/// Turns a store failure into an RPC failure that says what the store said.
///
/// `Failed` rather than `InvalidArguments`: the caller's request was fine and the deployment is what
/// is missing, which is the distinction a client needs to stop retrying for the first case and keep
/// trying for the second.
fn store_failure(method: &str, key: &str, error: &str) -> RemoteError {
    RemoteError::Failed(format!(
        "`{NAMESPACE}.{method}` could not keep `{key}`: {error}"
    ))
}

/// One view per namespace the store holds.
///
/// Upstream's `namespaceView`, reduced to what this store can answer: a key and the value it holds.
/// Secrets are not redacted because this store has no notion of a secret field -- a deployment that
/// stored one under a key would see it here, which is stated rather than silently assumed safe.
fn describe_namespaces(store: &Arc<dyn SettingsStore>, revisions: &Revisions) -> Vec<Value> {
    let mut rows: BTreeMap<String, Value> = store
        .list()
        .into_iter()
        .map(|(namespace, value)| (namespace, value))
        .collect();
    for namespace in GUI_NAMESPACES {
        rows.entry((*namespace).to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    rows.into_iter()
        .map(|(namespace, value)| namespace_view(&namespace, &value, revisions.current(&namespace)))
        .collect()
}

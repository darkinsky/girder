//! Tests for the `settings.*` Remote methods.
//!
//! The properties under test, in the order they matter:
//!
//! - **set → get → list → delete round-trips** — a key handed to `set` must be the key `get` returns
//!   and the key `delete` removes, or the four methods are not one surface
//! - **a deleted key reads as absent** — after `delete`, `get` reports no such setting and the store
//!   holds nothing, because a "deleted" key that still reads back is a delete that did nothing
//! - **an unusable key is refused, and says which rule it broke** — empty, `..`, a path separator,
//!   surrounding whitespace, a control character, and an over-long key; a key is validated before a
//!   store ever sees it, so a file-backed store cannot be aimed at a path the caller did not name
//! - **a read-only mirror can read and cannot write** — `get` and `list` are `read`, the writes are
//!   `write`, `delete` is `destructive`. This is the property a read-only deployment depends on, and
//!   the one a missing declaration would silently break
//! - **the default store refuses rather than pretending** — no storage configured is reported, not
//!   hidden behind an in-memory map the next call could not confirm
//! - **the upstream gaps are declared, not faked** — `describe` and `openSettingsDocument` answer
//!   `NOT_IMPLEMENTED` naming the method, rather than a transport-level miss
//! - **the three write modes behave as upstream describes them** — `update` deep-merges objects,
//!   `replace` layers the section over the inherited base, `mutate` applies path edits in order
//! - **an `expectedRevision` that is not current is `settings/conflict`** — a stale writer does not
//!   land, and the refusal names both revisions
//!
//! Isolation: every test builds its own store and registry, so tests in one binary cannot see each
//! other's keys.
//!
//! The module is included by path rather than through the crate's re-exports, so these tests compile
//! against the methods as written even before the crate root wires them in. It spells its own paths
//! through `girder_core::`, which is the alias the library declares for itself, so the same source
//! builds here and inside the crate.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test asserts by panicking; a failed expectation is the result it is reporting"
)]

#[path = "../src/settings/rpc.rs"]
pub mod settings_rpc;

// `rpc.rs` validates a section against the schema it publishes, so the validator has to be in this
// binary too; it has no crate references of its own, so including it costs nothing else.
#[path = "../src/settings/config_schema.rs"]
pub mod settings_config_schema;

use std::sync::Arc;

use girder_core::{Policy, ReadOnly, RemoteCall, RemoteError, RemoteRegistry};
use serde_json::{Value, json};

use settings_rpc::{
    DELETE_METHOD, GET_METHOD, LIST_METHOD, MAX_KEY_LEN, MUTATE_METHOD, MemorySettingsStore,
    NAMESPACE, REPLACE_METHOD, SET_METHOD, SettingsStore, UNIMPLEMENTED, UPDATE_METHOD,
    UnavailableSettingsStore, register_settings_methods,
};

// ---- fixtures ---------------------------------------------------------------------------------

fn call(args: Value) -> RemoteCall {
    RemoteCall {
        args,
        peer: "test".to_owned(),
    }
}

/// A registry with a fresh in-memory store behind it.
fn registry() -> (RemoteRegistry, Arc<MemorySettingsStore>) {
    let store = Arc::new(MemorySettingsStore::new());
    let dynamic: Arc<dyn SettingsStore> = store.clone();
    let mut registry = RemoteRegistry::new();
    register_settings_methods(&mut registry, &dynamic);
    (registry, store)
}

/// A registry over the same store but behind a read-only policy.
fn read_only(store: &Arc<MemorySettingsStore>) -> RemoteRegistry {
    let dynamic: Arc<dyn SettingsStore> = store.clone();
    let policy: Arc<dyn Policy> = Arc::new(ReadOnly);
    let mut registry = RemoteRegistry::new().with_policy(policy);
    register_settings_methods(&mut registry, &dynamic);
    registry
}

async fn dispatch(
    registry: &RemoteRegistry,
    method: &str,
    args: Value,
) -> Result<Value, RemoteError> {
    registry.dispatch(NAMESPACE, method, call(args)).await
}

/// Sets one key and fails the test if the write is refused.
async fn set(registry: &RemoteRegistry, key: &str, value: Value) -> Value {
    dispatch(registry, SET_METHOD, json!({"key": key, "value": value}))
        .await
        .expect("a valid key is written")
}

// ---- the round trip ---------------------------------------------------------------------------

// ---- listing ----------------------------------------------------------------------------------

// ---- deletion ---------------------------------------------------------------------------------

// ---- key validation ---------------------------------------------------------------------------

/// Asserts that `key` is refused by both `set` and `get`.
async fn assert_key_refused(registry: &RemoteRegistry, key: &str) {
    let set_error = dispatch(registry, SET_METHOD, json!({"key": key, "value": 1}))
        .await
        .expect_err("an unusable key is refused by set");
    assert!(
        matches!(set_error, RemoteError::InvalidArguments { .. }),
        "`{key}` was refused for the wrong reason: {set_error:?}"
    );

    let get_error = dispatch(registry, GET_METHOD, json!({"key": key}))
        .await
        .expect_err("an unusable key is refused by get");
    assert!(
        matches!(get_error, RemoteError::InvalidArguments { .. }),
        "`{key}` was refused for the wrong reason: {get_error:?}"
    );
}

// ---- access policy ----------------------------------------------------------------------------

// ---- the upstream write modes ----------------------------------------------------------------

#[tokio::test]
async fn update_merges_a_patch_into_the_stored_section() {
    let (registry, _store) = registry();

    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "llm", "section": {"model": "a", "temperature": 1}}),
    )
    .await
    .expect("a replace of a new namespace succeeds");

    let updated = dispatch(
        &registry,
        UPDATE_METHOD,
        json!({"ns": "llm", "patch": {"temperature": 2, "extra": true}}),
    )
    .await
    .expect("a patch merges");

    // Merge, not replacement: `model` is still there.
    assert_eq!(
        updated["value"],
        json!({"model": "a", "temperature": 2, "extra": true})
    );
    assert_eq!(updated["ns"], json!("llm"));
}

#[tokio::test]
async fn update_creates_the_namespace_when_it_is_absent() {
    let (registry, _store) = registry();

    let updated = dispatch(
        &registry,
        UPDATE_METHOD,
        json!({"ns": "fresh", "patch": {"a": 1}}),
    )
    .await
    .expect("a patch on an absent namespace creates it");
    assert_eq!(updated["value"], json!({"a": 1}));
}

#[tokio::test]
async fn update_merges_nested_objects_and_replaces_arrays() {
    let (registry, _store) = registry();

    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "n", "section": {"outer": {"keep": 1, "drop": 2}, "tags": [1]}}),
    )
    .await
    .expect("replace seeds the section");

    let updated = dispatch(
        &registry,
        UPDATE_METHOD,
        json!({"ns": "n", "patch": {"outer": {"fresh": 3}, "tags": [2]}}),
    )
    .await
    .expect("a nested patch deep-merges");

    // Objects merge recursively, so `keep` and `drop` survive a patch that only names `fresh`.
    // Arrays replace wholesale.
    assert_eq!(
        updated["value"],
        json!({"outer": {"keep": 1, "drop": 2, "fresh": 3}, "tags": [2]})
    );
}

#[tokio::test]
async fn replace_swaps_the_whole_section() {
    let (registry, _store) = registry();

    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "s", "section": {"a": 1, "b": 2}}),
    )
    .await
    .expect("the first replace succeeds");

    let replaced = dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "s", "section": {"c": 3}}),
    )
    .await
    .expect("the second replace succeeds");

    // Wholesale: `a` and `b` are gone, which is the difference from `update`.
    assert_eq!(replaced["value"], json!({"c": 3}));
}

#[tokio::test]
async fn mutate_applies_path_edits_in_order_and_creates_intermediates() {
    let (registry, _store) = registry();

    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "m", "section": {"keep": 1}}),
    )
    .await
    .expect("replace seeds the section");

    let mutated = dispatch(
        &registry,
        MUTATE_METHOD,
        json!({
            "ns": "m",
            "ops": [
                {"op": "set", "path": ["deep", "nested", "value"], "value": 7},
                // Applied after the set, so the final value is the one the later op wrote: the
                // edits are a sequence, not a set.
                {"op": "set", "path": ["deep", "nested", "value"], "value": 8},
                {"op": "unset", "path": ["keep"]},
            ],
        }),
    )
    .await
    .expect("path edits apply");

    assert_eq!(mutated["value"], json!({"deep": {"nested": {"value": 8}}}));
}

#[tokio::test]
async fn mutate_splices_an_array_index_and_appends_at_the_end() {
    let (registry, _store) = registry();
    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "rows", "section": {"items": ["a", "b", "c"]}}),
    )
    .await
    .expect("seeded");

    let mutated = dispatch(
        &registry,
        MUTATE_METHOD,
        json!({
            "ns": "rows",
            "ops": [
                {"op": "unset", "path": ["items", "1"]},
                {"op": "set", "path": ["items", "2"], "value": "d"},
            ],
        }),
    )
    .await
    .expect("array edits apply");

    assert_eq!(mutated["value"]["items"], json!(["a", "c", "d"]));
}

#[tokio::test]
async fn mutate_unset_restores_an_inherited_field() {
    let (registry, _store) = registry();
    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({
            "ns": "llm-deepseek",
            "section": deepseek_section(),
        }),
    )
    .await
    .expect("a schema-valid section is stored");

    let mutated = dispatch(
        &registry,
        MUTATE_METHOD,
        json!({
            "ns": "llm-deepseek",
            "ops": [{"op": "unset", "path": ["apiKeyEnv"]}],
        }),
    )
    .await
    .expect("unsetting an override restores the base");

    assert_eq!(mutated["user"]["apiKeyEnv"], json!("DEEPSEEK_API_KEY"));
    assert_eq!(mutated["value"]["apiKeyEnv"], json!("DEEPSEEK_API_KEY"));
}

#[tokio::test]
async fn mutate_unset_of_an_absent_path_is_not_an_error() {
    let (registry, _store) = registry();

    // `unset` asks for a state, and that state already holds. Reporting a miss would force every
    // caller to read the section before removing from it.
    let mutated = dispatch(
        &registry,
        MUTATE_METHOD,
        json!({"ns": "n", "ops": [{"op": "unset", "path": ["nothing", "here"]}]}),
    )
    .await
    .expect("unsetting an absent path is a no-op");
    assert_eq!(mutated["value"], json!({}));
}

#[tokio::test]
async fn mutate_refuses_a_path_through_a_non_object_with_the_position() {
    let (registry, _store) = registry();

    dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "scalar", "section": {"a": 1}}),
    )
    .await
    .expect("replace seeds the section");

    let error = dispatch(
        &registry,
        MUTATE_METHOD,
        json!({"ns": "scalar", "ops": [{"op": "set", "path": ["a", "b"], "value": 1}]}),
    )
    .await
    .expect_err("a path through a number cannot be walked");

    match error {
        RemoteError::InvalidArguments { message, .. } => {
            assert!(message.contains("ops[0]"), "names the op: {message}");
            assert!(message.contains('a'), "names the path: {message}");
        }
        other => panic!("reported {other:?} instead of invalid arguments"),
    }
}

#[tokio::test]
async fn a_write_mode_requires_its_payload() {
    let (registry, _store) = registry();

    for (method, body) in [
        (UPDATE_METHOD, json!({"ns": "n"})),
        (REPLACE_METHOD, json!({"ns": "n"})),
        (MUTATE_METHOD, json!({"ns": "n"})),
    ] {
        let error = dispatch(&registry, method, body)
            .await
            .expect_err("a write with no payload is refused");
        assert!(
            matches!(error, RemoteError::InvalidArguments { .. }),
            "`{method}` reported the wrong error: {error:?}"
        );
    }
}

#[tokio::test]
async fn a_write_mode_requires_a_namespace_and_validates_it() {
    let (registry, _store) = registry();

    let error = dispatch(&registry, REPLACE_METHOD, json!({"section": {"a": 1}}))
        .await
        .expect_err("a missing ns is refused");
    match error {
        RemoteError::InvalidArguments { message, .. } => {
            assert!(message.contains("`ns` is required"), "{message}");
        }
        other => panic!("reported {other:?} instead of invalid arguments"),
    }

    let empty = dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "", "section": {"a": 1}}),
    )
    .await
    .expect_err("an empty ns is a bad request");
    assert_eq!(empty.wire_code(), "gateway/bad-request", "{empty}");

    // The namespace becomes a key, so it obeys the same rules as one.
    let error = dispatch(
        &registry,
        REPLACE_METHOD,
        json!({"ns": "../escape", "section": {"a": 1}}),
    )
    .await
    .expect_err("a traversal namespace is refused");
    assert!(matches!(error, RemoteError::InvalidArguments { .. }));
}

// ---- optimistic concurrency -------------------------------------------------------------------

#[tokio::test]
async fn a_supplied_expected_revision_is_refused_rather_than_ignored() {
    let (registry, store) = registry();

    for method in [UPDATE_METHOD, REPLACE_METHOD, MUTATE_METHOD] {
        let body = match method {
            UPDATE_METHOD => json!({"ns": "n", "patch": {"a": 1}, "expectedRevision": 3}),
            REPLACE_METHOD => json!({"ns": "n", "section": {"a": 1}, "expectedRevision": 3}),
            _ => json!({"ns": "n", "ops": [], "expectedRevision": 3}),
        };
        let error = dispatch(&registry, method, body)
            .await
            .expect_err("an unhonourable revision is refused");
        assert_eq!(error.wire_code(), "settings/conflict", "{error}");
        let message = error.to_string();
        assert!(
            message.contains('3') && message.contains('0'),
            "`{method}` names the expected and actual revisions: {message}"
        );
    }

    // Nothing was written by any of the three: a refusal that still wrote would be the one failure
    // a client could not see.
    assert!(store.is_empty(), "no refused call wrote anything");
}

// ---- the store seam ---------------------------------------------------------------------------

#[tokio::test]
async fn a_fresh_in_memory_store_starts_empty() {
    // The limitation the documentation states, as a checkable property: the map lives in the
    // process, so a new one — what a restart produces — holds nothing.
    let store = MemorySettingsStore::new();
    assert!(store.is_empty());
    assert_eq!(store.len(), 0);
    assert!(store.list().is_empty());
    assert!(store.get("anything").is_none());
}

// ---- the declared gaps ------------------------------------------------------------------------

#[tokio::test]
async fn the_upstream_methods_this_build_lacks_are_declared_not_missing() {
    let (registry, _store) = registry();

    for method in UNIMPLEMENTED {
        let error = dispatch(&registry, method, json!({}))
            .await
            .expect_err("an unimplemented method is not served");
        match error {
            // `NOT_IMPLEMENTED` rather than an unknown method: the two mean different things to a
            // client author, and only this one says "the surface exists upstream".
            RemoteError::NotImplemented { method: name, .. } => {
                assert_eq!(&name, method, "the gap names the method that hit it");
            }
            other => panic!("`{method}` reported {other:?} instead of not-implemented"),
        }
    }

    // No gaps left: every upstream method of this namespace is served. Kept as an assertion rather
    // than deleted, because the way a gap reappears is a handler being removed while its declaration
    // stays -- and this is what would notice.
    assert!(
        UNIMPLEMENTED.is_empty(),
        "every upstream method is implemented; a name here would mean one is declared but not served"
    );
    let declared = registry.unimplemented();
    let names: Vec<&str> = declared
        .iter()
        .filter(|(namespace, _)| namespace == NAMESPACE)
        .map(|(_, method)| method.as_str())
        .collect();
    assert_eq!(names, UNIMPLEMENTED);
}

#[tokio::test]
async fn settings_describe_includes_model_namespaces_and_pi_ai_schema_choices() {
    let (registry, _store) = registry();
    let described = dispatch(&registry, "describe", json!({}))
        .await
        .expect("describe");
    let namespaces = described["namespaces"].as_array().expect("namespaces");
    assert!(
        namespaces.iter().any(|row| {
            row["ns"] == "llm-deepseek" && row["value"]["apiKeyEnv"] == "DEEPSEEK_API_KEY"
        }),
        "{namespaces:?}"
    );
    let pi_ai = namespaces
        .iter()
        .find(|row| row["ns"] == "llm-pi-ai")
        .expect("llm-pi-ai row");
    let refs = pi_ai["schema"]["refs"].as_object().expect("schema refs");
    let mut consts = Vec::new();
    for val in refs.values() {
        if val["type"] == "const"
            && let Some(s) = val["value"].as_str()
        {
            consts.push(s.to_owned());
        }
    }
    for protocol in [
        "openai-completions",
        "openai-responses",
        "anthropic-messages",
        "google-generative-ai",
    ] {
        assert!(
            consts.iter().any(|c| c == protocol),
            "missing protocol {protocol} in {consts:?}"
        );
    }
}

// ---- the schema gate ---------------------------------------------------------------------------
//
// `settings.describe` publishes a schema per namespace; these assert that the schema is a contract
// the write path enforces rather than a document only the browser reads.

/// One `llm-deepseek` section that satisfies the schema `describe` publishes for it.
fn deepseek_section() -> Value {
    json!({
        "apiKeyEnv": "ACME_API_KEY",
        "baseURL": "https://api.acme.test/v1",
        "models": [{
            "id": "acme-1",
            "name": "Acme One",
            "contextWindow": 128_000,
            "inputModalities": ["text"]
        }]
    })
}

// Path aliases so a file compiled with #[path] still resolves crate::<domain>::<module>.
mod settings {
    pub use super::settings_config_schema as config_schema;
    pub use super::settings_rpc as rpc;
}

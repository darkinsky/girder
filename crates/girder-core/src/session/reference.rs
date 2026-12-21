//! `sessionReferenceResolver.candidates`: the sessions a `@`-mention may point at.
//!
//! Upstream `packages/context/session-reference`. A person typing `@` needs a short list of sessions
//! they might mean, ranked so the ones in the same directory come first. The Remote face returns
//! `SessionReferenceMentionCandidate[]` as `result.value`, not an object wrapping `candidates`.
//!
//! Titles come from a catalog `read`, because [`SessionCatalog::list`] leaves `events` empty. A
//! session without a title is labelled by its id.

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry, SessionCatalog, call_cancel};
use crate::context::context::{
    CandidateRecord, DEFAULT_CANDIDATE_LIMIT, format_mention, rank_candidates,
};

/// The namespace this method registers under, as upstream spells it.
pub const NAMESPACE: &str = "sessionReferenceResolver";

/// The one endpoint.
pub const CANDIDATES_METHOD: &str = "candidates";

/// How many candidates a caller gets when it names no limit.
///
/// Upstream `DEFAULT_CANDIDATE_LIMIT`.
pub const DEFAULT_LIMIT: usize = DEFAULT_CANDIDATE_LIMIT;

/// One session a mention could point at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// The session id, which is what a mention resolves to.
    pub session_id: String,
    /// A short label.
    pub label: String,
    /// A display title.
    pub display_title: String,
    /// The session's working directory, when it recorded one.
    pub cwd: Option<String>,
    /// Whether that directory is the caller's.
    pub same_workspace: bool,
    /// Creation time, milliseconds since the epoch.
    pub created_at: i64,
    /// Canonical `@[label](dsh-session:…)` mention.
    pub mention: String,
}

/// Renders one candidate for the wire.
fn to_wire(candidate: &Candidate) -> Value {
    let mut value = json!({
        "sessionId": candidate.session_id,
        "label": candidate.label,
        "displayTitle": candidate.display_title,
        "sameWorkspace": candidate.same_workspace,
        "createdAt": candidate.created_at,
        "mention": candidate.mention,
    });
    if let Some(cwd) = &candidate.cwd {
        value["cwd"] = json!(cwd);
    }
    value
}

/// The candidates for one query, ordered as upstream orders them.
///
/// # Errors
///
/// The invalid limit, which upstream reports as `SESSION_REFERENCE_INVALID_REFERENCE`.
pub fn candidates(
    records: &[Value],
    query: &str,
    target_cwd: Option<&str>,
    exclude: Option<&str>,
    limit: i64,
) -> Result<Vec<Candidate>, String> {
    if limit <= 0 {
        return Err("candidate limit must be a positive integer".to_owned());
    }
    let limit = usize::try_from(limit).unwrap_or(DEFAULT_LIMIT);
    let target_id = exclude.unwrap_or("");
    let labelled: Vec<CandidateRecord> = records
        .iter()
        .filter_map(|record| {
            let session_id = record
                .get("id")
                .or_else(|| record.get("sessionId"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if session_id.is_empty() {
                return None;
            }
            let title = record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(&session_id)
                .to_owned();
            let display_title = record
                .get("displayTitle")
                .and_then(Value::as_str)
                .unwrap_or(&title)
                .to_owned();
            Some(CandidateRecord {
                session_id,
                label: title,
                display_title,
                cwd: record.get("cwd").and_then(Value::as_str).map(str::to_owned),
                created_at: record.get("createdAt").and_then(Value::as_i64).unwrap_or(0),
            })
        })
        .collect();
    let ranked = rank_candidates(&labelled, target_id, target_cwd, query, limit)
        .map_err(|error| error.message().to_owned())?;
    Ok(ranked
        .into_iter()
        .map(|candidate| {
            let mention = format_mention(
                &candidate.session_id,
                Some(candidate.display_title.as_str()),
            );
            Candidate {
                session_id: candidate.session_id,
                label: candidate.label,
                display_title: candidate.display_title,
                cwd: candidate.cwd,
                same_workspace: candidate.same_workspace,
                created_at: candidate.created_at,
                mention,
            }
        })
        .collect())
}

async fn labelled_records(catalog: &dyn SessionCatalog) -> Vec<Value> {
    let listed = catalog.list().await;
    let mut records = Vec::new();
    for record in listed {
        let (title, display_title) = if let Some(full) = catalog.read(&record.id).await {
            let title = full
                .events
                .iter()
                .rev()
                .find_map(|event| match event {
                    crate::session::SessionEvent::SessionTitle { title, .. } => Some(title.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| record.id.clone());
            let subagent = full.events.iter().rev().find_map(|event| match event {
                crate::session::SessionEvent::SubagentDescriptor(data) => match data {
                    crate::subagent::descriptor::SubagentDescriptorData::OneShot {
                        label: Some(label),
                        ..
                    } if !label.is_empty() => Some(label.clone()),
                    crate::subagent::descriptor::SubagentDescriptorData::Continuable {
                        label,
                        ..
                    } if !label.is_empty() => Some(label.clone()),
                    _ => None,
                },
                _ => None,
            });
            let display_title = subagent.unwrap_or_else(|| title.clone());
            (title, display_title)
        } else {
            (record.id.clone(), record.id.clone())
        };
        let cwd = catalog.working_directory(&record.id);
        let created_at = catalog
            .created_at(&record.id)
            .and_then(|value| i64::try_from(value).ok())
            .unwrap_or(0);
        let mut value = json!({
            "id": record.id,
            "title": title,
            "displayTitle": display_title,
            "createdAt": created_at,
        });
        if let Some(cwd) = cwd {
            value["cwd"] = json!(cwd);
        }
        records.push(value);
    }
    records
}

/// Registers `sessionReferenceResolver.candidates`.
pub fn register_session_reference_methods(
    registry: &mut RemoteRegistry,
    catalog: &std::sync::Arc<dyn SessionCatalog>,
) {
    let listing = std::sync::Arc::clone(catalog);
    registry.register(NAMESPACE, CANDIDATES_METHOD, move |call: RemoteCall| {
        let catalog = std::sync::Arc::clone(&listing);
        Box::pin(async move {
            let cancel = call_cancel();
            if cancel.is_cancelled() {
                return Err(RemoteError::Failed(
                    "SESSION_REFERENCE_CANCELLED: session reference preparation was cancelled"
                        .to_owned(),
                ));
            }
            let query = call.args.get("query").and_then(Value::as_str).unwrap_or("");
            let agent_id = call
                .args
                .get("agentId")
                .or_else(|| call.args.get("agent"))
                .or_else(|| call.args.get("sessionId"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let target_cwd = agent_id
                .and_then(|id| catalog.working_directory(id))
                .or_else(|| {
                    call.args
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let limit = call
                .args
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(i64::try_from(DEFAULT_LIMIT).unwrap_or(50));
            let records = labelled_records(catalog.as_ref()).await;
            if cancel.is_cancelled() {
                return Err(RemoteError::Failed(
                    "SESSION_REFERENCE_CANCELLED: session reference preparation was cancelled"
                        .to_owned(),
                ));
            }
            let found = candidates(&records, query, target_cwd.as_deref(), agent_id, limit)
                .map_err(|message| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: CANDIDATES_METHOD.to_owned(),
                    message,
                })?;
            Ok(Value::Array(found.iter().map(to_wire).collect()))
        })
    });
    registry.declare(
        NAMESPACE,
        CANDIDATES_METHOD,
        crate::guard::access::Declaration::read("session"),
    );
}

/// A lookup from session id to the label a caller would recognise.
#[must_use]
pub fn labels(candidates: &[Candidate]) -> std::collections::BTreeMap<String, String> {
    candidates
        .iter()
        .map(|candidate| (candidate.session_id.clone(), candidate.label.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, title: &str, cwd: Option<&str>) -> Value {
        match cwd {
            Some(cwd) => json!({ "id": id, "title": title, "cwd": cwd, "createdAt": 1 }),
            None => json!({ "id": id, "title": title, "createdAt": 1 }),
        }
    }

    #[test]
    fn the_same_workspace_ranks_first() {
        let records = vec![
            record("other", "Other", Some("/elsewhere")),
            record("mine", "Mine", Some("/repo")),
        ];
        let found = candidates(&records, "", Some("/repo"), None, 10).expect("ok");
        assert_eq!(found[0].session_id, "mine");
        assert!(found[0].same_workspace);
        assert!(!found[1].same_workspace);
        assert!(found[0].mention.contains("dsh-session:"));
    }

    #[test]
    fn a_session_with_no_directory_ranks_before_another_workspace() {
        let records = vec![
            record("nowhere", "Nowhere", None),
            record("other", "Other", Some("/elsewhere")),
        ];
        let found = candidates(&records, "", Some("/repo"), None, 10).expect("ok");
        assert_eq!(found[0].session_id, "nowhere");
        assert_eq!(found[1].session_id, "other");
    }

    #[test]
    fn equal_ranks_keep_the_catalogue_order() {
        let records = vec![
            record("b", "B", Some("/elsewhere")),
            record("a", "A", Some("/elsewhere")),
        ];
        let found = candidates(&records, "", Some("/repo"), None, 10).expect("ok");
        let ids: Vec<&str> = found.iter().map(|c| c.session_id.as_str()).collect();
        assert_eq!(ids, vec!["b", "a"]);
    }

    #[test]
    fn every_field_a_person_might_remember_matches() {
        let records = vec![record("session-42", "The importer", Some("/repo/sub"))];
        for needle in ["session-42", "importer", "repo"] {
            let found = candidates(&records, needle, None, None, 10).expect("ok");
            assert_eq!(found.len(), 1, "`{needle}` should match");
        }
    }

    #[test]
    fn the_callers_own_session_is_never_a_candidate() {
        let records = vec![
            record("self", "Me", Some("/repo")),
            record("other", "Other", Some("/repo")),
        ];
        let found = candidates(&records, "", Some("/repo"), Some("self"), 10).expect("ok");
        let ids: Vec<&str> = found.iter().map(|c| c.session_id.as_str()).collect();
        assert_eq!(ids, vec!["other"]);
    }

    #[test]
    fn a_zero_limit_is_refused_rather_than_clamped() {
        let error = candidates(&[], "", None, None, 0).expect_err("refused");
        assert!(error.contains("positive"), "{error}");
    }

    #[test]
    fn the_default_limit_is_fifty() {
        assert_eq!(DEFAULT_LIMIT, 50);
        let records: Vec<Value> = (0..60)
            .map(|index| record(&format!("s{index}"), "t", None))
            .collect();
        let found = candidates(&records, "", None, None, 50).expect("ok");
        assert_eq!(found.len(), 50);
    }

    #[test]
    fn the_limit_caps_the_answer() {
        let records: Vec<Value> = (0..20)
            .map(|index| record(&format!("s{index}"), "t", None))
            .collect();
        let found = candidates(&records, "", None, None, 3).expect("ok");
        assert_eq!(found.len(), 3);
    }
}

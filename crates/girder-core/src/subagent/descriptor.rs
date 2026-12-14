//! Durable `subagent/descriptor` event and the `subagent` / `subagentTiming` projections.
//!
//! Aligns with DSH `packages/subagent/subagent/src/{descriptor,projection,projection-types}.ts`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use girder_core::session::projection::{Projection, Seq};
use girder_core::session::{SessionEvent, TurnEndReason};
use girder_core::session::stats_rollup::TimeSource;

/// Current descriptor format version (DSH `SUBAGENT_DESCRIPTOR_VERSION`).
pub const SUBAGENT_DESCRIPTOR_VERSION: u64 = 3;

/// Tool allow/deny lists carried on a continuable descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolFilter {
    /// Allowed tool names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<Vec<String>>,
    /// Denied tool names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny: Option<Vec<String>>,
}

impl ToolFilter {
    /// Whether the filter names at least one tool.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.allow
            .as_ref()
            .is_some_and(|v| !v.is_empty())
            || self.deny.as_ref().is_some_and(|v| !v.is_empty())
    }
}

/// Durable identity of a session-backed subagent child.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SubagentDescriptorData {
    /// Terminal one-shot child (historical / import).
    #[serde(rename = "one-shot")]
    OneShot {
        /// Format version.
        version: u64,
        /// Establishing provider name (`spawn` / `fork` / …).
        provider: String,
        /// Short creation label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Resumable child conversation.
    Continuable {
        /// Format version.
        version: u64,
        /// Establishing provider name.
        provider: String,
        /// Short creation label (required).
        label: String,
        /// Child agent provider route, when declared.
        #[serde(rename = "agentProvider", default, skip_serializing_if = "Option::is_none")]
        agent_provider: Option<String>,
        /// Child model, when declared.
        #[serde(rename = "agentModel", default, skip_serializing_if = "Option::is_none")]
        agent_model: Option<String>,
        /// Child reasoning effort, when declared.
        #[serde(
            rename = "agentReasoningEffort",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        agent_reasoning_effort: Option<String>,
        /// Per-child persona.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persona: Option<String>,
        /// Tool scoping.
        #[serde(rename = "toolFilter", default, skip_serializing_if = "Option::is_none")]
        tool_filter: Option<ToolFilter>,
    },
}

impl SubagentDescriptorData {
    /// Continuable descriptor for an in-process spawn/fork.
    #[must_use]
    pub fn continuable(
        provider: impl Into<String>,
        label: impl Into<String>,
        agent_provider: Option<String>,
        agent_model: Option<String>,
        agent_reasoning_effort: Option<String>,
    ) -> Self {
        Self::Continuable {
            version: SUBAGENT_DESCRIPTOR_VERSION,
            provider: provider.into(),
            label: label.into(),
            agent_provider: nonempty(agent_provider),
            agent_model: nonempty(agent_model),
            agent_reasoning_effort: nonempty(agent_reasoning_effort),
            persona: None,
            tool_filter: None,
        }
    }

    /// Whether this payload is a trusted current-version record.
    #[must_use]
    pub fn is_credible(&self) -> bool {
        match self {
            Self::OneShot { version, provider, .. } => {
                *version == SUBAGENT_DESCRIPTOR_VERSION && !provider.is_empty()
            }
            Self::Continuable {
                version,
                provider,
                label,
                tool_filter,
                ..
            } => {
                *version == SUBAGENT_DESCRIPTOR_VERSION
                    && !provider.is_empty()
                    && !label.is_empty()
                    && tool_filter.as_ref().is_none_or(ToolFilter::is_valid)
            }
        }
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

/// Folds the last credible descriptor into the `subagent` projection value.
pub struct SubagentProjection;

impl Projection for SubagentProjection {
    fn key(&self) -> &'static str {
        "subagent"
    }

    fn init(&self) -> Value {
        json!({})
    }

    fn apply(&self, state: Value, event: &SessionEvent, seq: Seq) -> Value {
        let SessionEvent::SubagentDescriptor(data) = event else {
            return state;
        };
        if !data.is_credible() {
            return json!({});
        }
        let identity = match data {
            SubagentDescriptorData::OneShot { label, .. } => {
                let mut map = serde_json::Map::new();
                map.insert("mode".to_owned(), json!("one-shot"));
                map.insert("seq".to_owned(), json!(seq));
                if let Some(label) = label {
                    map.insert("label".to_owned(), json!(label));
                }
                Value::Object(map)
            }
            SubagentDescriptorData::Continuable { label, .. } => json!({
                "mode": "continuable",
                "label": label,
                "seq": seq,
            }),
        };
        json!({ "identity": identity })
    }

    fn wire(&self, state: &Value) -> Value {
        state
            .get("identity")
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn in_summary(&self) -> bool {
        true
    }
}

/// Timing fold for a child session after its descriptor.
pub struct SubagentTimingProjection {
    clock: Arc<dyn TimeSource>,
}

impl SubagentTimingProjection {
    /// Builds a timing projection over `clock`.
    #[must_use]
    pub fn new(clock: Arc<dyn TimeSource>) -> Self {
        Self { clock }
    }
}

impl Projection for SubagentTimingProjection {
    fn key(&self) -> &'static str {
        "subagentTiming"
    }

    fn init(&self) -> Value {
        json!({
            "settledMs": 0u64,
            "descriptorSeen": false,
        })
    }

    fn apply(&self, mut state: Value, event: &SessionEvent, seq: Seq) -> Value {
        let t = self.clock.at_ms(seq);
        match event {
            SessionEvent::TurnStart { .. } => {
                if let Some(obj) = state.as_object_mut() {
                    obj.remove("lastTurnCompleted");
                }
                let seen = state
                    .get("descriptorSeen")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if seen {
                    if let Some(ms) = t {
                        state["active"] = json!({ "since": ms, "through": ms });
                    }
                } else if let Some(ms) = t {
                    state["pendingTurnStart"] = json!(ms);
                }
            }
            SessionEvent::SubagentDescriptor(_) => {
                let since = state
                    .pointer("/active/since")
                    .and_then(Value::as_i64)
                    .or_else(|| state.get("pendingTurnStart").and_then(Value::as_i64));
                state = json!({
                    "settledMs": 0u64,
                    "descriptorSeen": true,
                });
                if let (Some(since), Some(ms)) = (since, t) {
                    state["active"] = json!({ "since": since, "through": ms });
                } else if let Some(ms) = t {
                    // Descriptor with no prior turn/start: open active at descriptor time.
                    state["active"] = json!({ "since": ms, "through": ms });
                }
            }
            SessionEvent::TurnEnd { reason, .. } => {
                let seen = state
                    .get("descriptorSeen")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !seen {
                    if let Some(obj) = state.as_object_mut() {
                        obj.remove("pendingTurnStart");
                    }
                    return state;
                }
                if let Some(active) = state.get("active").cloned() {
                    let since = active.get("since").and_then(Value::as_i64).unwrap_or(0);
                    if let Some(ms) = t {
                        let settled = state
                            .get("settledMs")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let delta = u64::try_from((ms - since).max(0)).unwrap_or(0);
                        state["settledMs"] = json!(settled.saturating_add(delta));
                    }
                    state["lastTurnCompleted"] =
                        json!(matches!(reason, TurnEndReason::Completed));
                    if let Some(obj) = state.as_object_mut() {
                        obj.remove("active");
                    }
                }
            }
            _ => {
                if let (Some(ms), Some(active)) = (t, state.get("active").cloned()) {
                    if let Some(since) = active.get("since").cloned() {
                        state["active"] = json!({ "since": since, "through": ms });
                    }
                }
            }
        }
        state
    }

    fn wire(&self, state: &Value) -> Value {
        let settled = state
            .get("settledMs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut out = serde_json::Map::new();
        out.insert("settledMs".to_owned(), json!(settled));
        if let Some(active) = state.get("active") {
            out.insert("active".to_owned(), active.clone());
        }
        if let Some(done) = state.get("lastTurnCompleted") {
            out.insert("lastTurnCompleted".to_owned(), done.clone());
        }
        Value::Object(out)
    }

    fn in_summary(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use girder_core::session::stats_rollup::Untimed;

    #[test]
    fn empty_log_wires_null_subagent_and_zero_timing() {
        let identity = SubagentProjection;
        assert_eq!(identity.wire(&identity.init()), Value::Null);
        let timing = SubagentTimingProjection::new(Arc::new(Untimed));
        assert_eq!(
            timing.wire(&timing.init()),
            json!({ "settledMs": 0 })
        );
    }

    #[test]
    fn continuable_identity_keeps_label_and_seq() {
        let projection = SubagentProjection;
        let state = projection.apply(
            projection.init(),
            &SessionEvent::SubagentDescriptor(SubagentDescriptorData::continuable(
                "spawn",
                "review",
                None,
                None,
                None,
            )),
            3,
        );
        assert_eq!(
            projection.wire(&state),
            json!({ "mode": "continuable", "label": "review", "seq": 3 })
        );
    }

    #[test]
    fn bad_version_resets_identity_to_null() {
        let projection = SubagentProjection;
        let state = projection.apply(
            projection.init(),
            &SessionEvent::SubagentDescriptor(SubagentDescriptorData::OneShot {
                version: 4,
                provider: "spawn".to_owned(),
                label: None,
            }),
            1,
        );
        assert_eq!(projection.wire(&state), Value::Null);
    }
}

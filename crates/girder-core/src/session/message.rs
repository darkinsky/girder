//! The message model: identity, provenance, and the five roles.
//!
//! Upstream's message model carries a `source` alongside every message, and the reason is worth
//! stating: a conversation log has to answer "who produced this" separately from "what role is it".
//! A user-role message may come from the person, from another agent relaying, or from a plugin
//! injecting context — all `role: user`, all different provenance.
//!
//! # The five roles
//!
//! | role | produced by | why it is not another role |
//! |---|---|---|
//! | `system` | the system-prompt plugin | sent once, not part of the conversation turn |
//! | `developer` | tool changes | a tool addition/removal rides a turn but is not the model speaking |
//! | `user` | the person, or anything injecting into their turn | |
//! | `assistant` | the model | carries provider identity for replay |
//! | `tool` | a tool's result | carries the call id it answers |
//!
//! # Why provenance is a separate axis
//!
//! `kind` answers *who produced this*; `form` answers *what kind of thing it is*. They are
//! deliberately independent: several producers share one form, and one producer may emit more than
//! one form over a session. Collapsing them would make "show instructions differently from a
//! notice" impossible without teaching every consumer about every producer.

use serde::{Deserialize, Serialize};

use crate::llm::ContentBlock;
use crate::util::brand::MessageId;

/// The bound on a one-line context summary.
///
/// Producers commit this to a durable log, and its inputs — task labels, goal objectives, tool
/// arguments — are caller text with no length of their own.
pub const CONTEXT_SUMMARY_MAX_CHARS: usize = 120;

/// Bounds a summary, ellipsizing when it exceeds the limit.
#[must_use]
pub fn bound_context_summary(summary: &str) -> String {
    if summary.chars().count() <= CONTEXT_SUMMARY_MAX_CHARS {
        return summary.to_owned();
    }
    let mut bounded: String = summary
        .chars()
        .take(CONTEXT_SUMMARY_MAX_CHARS - 1)
        .collect();
    bounded.push('…');
    bounded
}

/// What kind of information a producer supplied.
///
/// Semantic, never visual: a value says the content is a file's instructions or a catalog of
/// available items, and the consumer decides what that looks like. Colours, icons, and collapse
/// defaults are the consumer's business and must not enter this enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContextForm {
    /// Instructions read out of workspace files the model is expected to follow.
    Instructions,
    /// A catalog of items available in this session, republished as it changes.
    Catalog,
    /// Current state, where a later snapshot supersedes an earlier one.
    Snapshot,
    /// A one-off account of something that just happened; supersedes nothing.
    Notice,
    /// A message another agent addressed to this one.
    Relay,
    /// Material lifted out of another session's log, possibly reduced on the way in.
    Recall,
}

/// One named contribution to a snapshot-form context, in assembly order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshotSection {
    /// The contributing subsystem's name.
    pub name: String,
    /// Its model-facing text, exactly as assembled.
    pub text: String,
}

/// Where a message came from.
///
/// A tagged union rather than a `role` plus flags: the fields a source needs differ, and a
/// `#[serde(tag = "kind")]` makes an unknown source a decode error rather than a silently ignored
/// field. Upstream is merge-extensible here; Rust's closed enums mean every producer's kind lands in
/// this one place, which is a real cost paid for compile-time exhaustiveness.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum MessageSource {
    /// The person.
    User {
        /// What kind of context this is, when the producer declared one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<ContextForm>,
        /// The browser prompt that produced this message.
        ///
        /// The composer retires its local echo only when a user message or an inbox row carries
        /// this id. Absent on messages that were not admitted through `session.prompt`.
        #[serde(default, rename = "rpcId", skip_serializing_if = "Option::is_none")]
        rpc_id: Option<String>,
        /// Canonical IANA time zone (or `UTC`) reported by the caller on `session.prompt`.
        #[serde(
            default,
            rename = "clientTimeZone",
            skip_serializing_if = "Option::is_none"
        )]
        client_time_zone: Option<String>,
    },

    /// A retry continuation after a continuable model/transport failure.
    Retry {
        /// The browser prompt request id that admitted this retry.
        #[serde(default, rename = "rpcId", skip_serializing_if = "Option::is_none")]
        rpc_id: Option<String>,
        /// Canonical IANA time zone (or `UTC`) reported by the caller.
        #[serde(
            default,
            rename = "clientTimeZone",
            skip_serializing_if = "Option::is_none"
        )]
        client_time_zone: Option<String>,
    },

    /// The model, with the provider identity needed to replay its response.
    Model {
        /// Provider route that produced the message.
        provider: String,
        /// Model id that produced it.
        model: String,
        /// Lossless-JSON adapter state for replaying the response.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_state: Option<serde_json::Value>,
    },

    /// A tool's result.
    Tool {
        /// The call this answers.
        call_id: crate::util::brand::ToolCallId,
    },

    /// The system prompt.
    ///
    /// Whole-prompt messages omit `sections`. Incremental updates record named sections so a
    /// resume can tell a retirement from a rewrite of the surrounding prose.
    SystemPrompt {
        /// Whether this update resets earlier sections.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reset: bool,
        /// Whether this snapshot is a complete-section replacement.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        complete: bool,
        /// Named section updates, when the producer recorded them.
        ///
        /// `None` means a whole-prompt message. `Some` means the fold inspects each named section.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<Vec<SystemPromptSection>>,
    },

    /// Another agent relaying a message.
    Relay {
        /// The sending agent.
        from: crate::util::brand::AgentId,
    },

    /// An automatic continuation of the session's current goal.
    ///
    /// The text is the round prompt. The source names the goal revision that admitted the round, so
    /// a replay can tell it from a person typing the same words.
    Goal {
        /// The goal this round continues.
        #[serde(rename = "goalId")]
        goal_id: String,
        /// The goal revision at admission.
        revision: u64,
        /// The admitted continuation round, starting at 1.
        round: u32,
    },

    /// A late answer to a continued `ask_user_question`.
    ///
    /// The browser hides the card while this message sits in the inbox, and shows it again if the
    /// reply is discarded before the turn admits it. The text still carries the answer batch.
    UserQuestionReply {
        /// The continued tool call this answers.
        #[serde(rename = "callId")]
        call_id: String,
        /// `answered` once the person submitted the batch.
        outcome: String,
    },

    /// Injected runtime-context snapshot (`kind: runtime-context` upstream).
    ///
    /// Still a user-role row for the model, but not a person prompt: counting these as turns made
    /// the second real prompt become turn 3 after one snapshot.
    RuntimeContext {
        /// Snapshot form when the producer declared one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<ContextForm>,
        /// Named contributions that formed this snapshot.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<ContextSnapshotSection>,
    },

    /// Injected time-context notice (`kind: time-context` upstream).
    TimeContext {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<ContextForm>,
        /// Named snapshot sections. Upstream writes `[{ name: "time-context", text }]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<ContextSnapshotSection>,
    },

    /// Injected tmux-context notice (`kind: tmux-context` upstream).
    TmuxContext {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<ContextForm>,
        /// Named snapshot sections. Upstream writes `[{ name: "tmux-context", text }]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sections: Vec<ContextSnapshotSection>,
    },

    /// Workspace instruction baseline or refresh (`kind: agent-instructions` upstream).
    AgentInstructions {
        /// Always `instructions` when the producer declared a form.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<ContextForm>,
        /// Marks the complete startup/resume baseline rather than a later delta.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        baseline: bool,
        /// Discovery, precedence, and budget identity used to validate a resumed baseline.
        #[serde(
            default,
            rename = "baselineIdentity",
            skip_serializing_if = "Option::is_none"
        )]
        baseline_identity: Option<String>,
        /// The set/replace/remove transitions this message represents.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<AgentInstructionChange>,
    },

    /// Tool-registry declaration change. Upstream `kind: tool-registry`.
    ToolRegistry,

    /// Cross-session snapshot (`kind: session-reference` upstream).
    SessionReference {
        /// Always `recall` when the producer declared a form.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        form: Option<ContextForm>,
        /// Source-record format; upstream writes `1`.
        #[serde(default = "session_reference_version")]
        version: u32,
        /// Frozen capture facts for each cited session, in citation order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        references: Vec<SessionReferenceRecord>,
    },
}

fn session_reference_version() -> u32 {
    1
}

/// One named section recorded on a `system-prompt` source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemPromptSection {
    /// Section name, such as `harness:source`.
    pub name: String,
    /// `active` or `retired`, when the producer declared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Index of this section's text in the message content, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_index: Option<usize>,
    /// Assembly order, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
    /// Content indexes of retirement or replacement notices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notice_index: Vec<usize>,
}

/// One instruction-file transition stored on an `agent-instructions` source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInstructionChange {
    /// `set`, `replace`, or `remove`.
    pub action: String,
    /// Per-candidate scope key.
    pub scope: String,
    /// Model-facing path.
    pub path: String,
    /// SHA-1 of the rendered content, when the file was loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// Frozen capture facts for one cited session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionReferenceRecord {
    /// Opaque source session identity.
    pub session_id: String,
    /// Label the snapshot was rendered under.
    pub label: String,
    /// Source session format generation; absence denotes version 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_format_version: Option<u64>,
    /// Last event sequence the snapshot covers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_through_seq: Option<u64>,
    /// Whether the source contained a compaction checkpoint.
    pub compacted: bool,
    /// Messages the projection produced before retention.
    pub original_messages: usize,
    /// Messages the preview carries.
    pub retained_messages: usize,
    /// Whole messages dropped.
    pub omitted_messages: usize,
    /// UTF-8 text bytes dropped.
    pub omitted_bytes: u64,
    /// Whether anything was given up.
    pub truncated: bool,
    /// Position of this reference in the prepared message.
    pub input_index: usize,
}

impl MessageSource {
    /// A whole-prompt system source with no incremental section metadata.
    #[must_use]
    pub const fn system_prompt() -> Self {
        Self::SystemPrompt {
            reset: false,
            complete: false,
            sections: None,
        }
    }

    /// Whether this source is a model.
    #[must_use]
    pub fn is_model(&self) -> bool {
        matches!(self, Self::Model { .. })
    }

    /// Whether this source is the system prompt.
    #[must_use]
    pub fn is_system_prompt(&self) -> bool {
        matches!(self, Self::SystemPrompt { .. })
    }

    /// The call id a tool source answers, when it is one.
    #[must_use]
    pub fn call_id(&self) -> Option<&crate::util::brand::ToolCallId> {
        match self {
            Self::Tool { call_id } => Some(call_id),
            _ => None,
        }
    }
}

/// Who authored a message.
///
/// Five roles rather than three because `developer` exists: a tool addition or removal rides a turn
/// but is not the model speaking and not the person speaking, and folding it into either would make
/// replay ambiguous.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// The system prompt.
    System,
    /// Tool changes riding a turn.
    Developer,
    /// The person, or anything injecting into their turn.
    User,
    /// The model.
    Assistant,
    /// A tool's result.
    Tool,
}

/// One conversation message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Stable identity, preserved across every representation boundary.
    pub id: MessageId,
    /// Who authored it.
    pub role: Role,
    /// Who produced it, in the harness's own vocabulary.
    pub source: MessageSource,
    /// Its blocks.
    pub content: Vec<ContentBlock>,
}

impl Message {
    /// Builds a message.
    #[must_use]
    pub fn new(
        id: MessageId,
        role: Role,
        source: MessageSource,
        content: Vec<ContentBlock>,
    ) -> Self {
        Self {
            id,
            role,
            source,
            content,
        }
    }

    /// Builds a user message.
    #[must_use]
    pub fn user(id: MessageId, text: impl Into<String>) -> Self {
        Self {
            id,
            role: Role::User,
            source: MessageSource::User {
                form: None,
                rpc_id: None,
                client_time_zone: None,
            },
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// Builds a system message.
    #[must_use]
    pub fn system(id: MessageId, text: impl Into<String>) -> Self {
        Self {
            id,
            role: Role::System,
            source: MessageSource::system_prompt(),
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// The concatenated visible text.
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Whether a role and its source agree.
    ///
    /// A mismatch is a producer bug, not a runtime condition: an `assistant` message must come from
    /// a model, a `tool` message must answer a call. Checking it at construction would be better,
    /// but the log is decoded from the wire where a hand-edited file is possible, so this is the
    /// check a replay runs to refuse a corrupt history rather than act on it.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        match self.role {
            Role::Assistant => self.source.is_model(),
            Role::Tool => self.source.call_id().is_some(),
            Role::System => self.source.is_system_prompt(),
            // A user or developer turn may carry any producer: that is the point of separating the
            // two axes.
            Role::User | Role::Developer => true,
        }
    }
}

/// The failure a replay reports for an inconsistent history.
#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    /// A role and its source disagree.
    #[error("message `{id}` is role {role:?} but its source is {detail}")]
    InconsistentRole {
        /// The message.
        id: String,
        /// Its role.
        role: Role,
        /// Its source, formatted.
        detail: String,
    },
}

/// Checks that every message's role and source agree.
///
/// # Errors
///
/// Returns the first inconsistency, naming the message.
pub fn check_history(messages: &[Message]) -> Result<(), MessageError> {
    for message in messages {
        if !message.is_consistent() {
            return Err(MessageError::InconsistentRole {
                id: message.id.to_string(),
                role: message.role,
                detail: format!("{:?}", message.source),
            });
        }
    }
    Ok(())
}

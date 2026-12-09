//! Durable admission state for the dynamic runtime-context snapshot.
//!
//! Upstream `packages/core/agent-loop/src/runtime-context.ts`. The projection does not own the
//! session write: it only decides whether the current sections differ from the last snapshot this
//! agent admitted, and returns the reminder text when they do.

use crate::core::system_prompt::ContextSnapshotSection;
use crate::llm::{ContentBlock, Message, Role};

const FIRST_INTRO: &str = "The following information describes your current session:";
const LATER_INTRO: &str = "The following information describes your current session. It replaces earlier versions of this context, including any retained in conversation summaries.";
const CLEARED: &str = "<system-reminder>\nCurrent runtime context: none. Earlier runtime-context snapshots no longer apply.\n</system-reminder>";
const REMINDER_PREFIX: &str = "<system-reminder>\n";

/// `None` means no snapshot was ever admitted. `Some(None)` means the last admission cleared it.
#[derive(Clone, Debug, Default)]
pub struct RuntimeContextProjection {
    retained: Option<Option<String>>,
}

impl RuntimeContextProjection {
    /// Starts with no admitted snapshot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuilds retained state from messages already in the transcript.
    ///
    /// A process restart has no in-memory projection. The newest reminder in `messages` is the
    /// committed snapshot, so an unchanged directory is not admitted again.
    pub fn restore(&mut self, messages: &[Message]) {
        if self.retained.is_some() {
            return;
        }
        let Some(text) = messages.iter().rev().find_map(reminder_text) else {
            return;
        };
        self.retained = Some(if text == CLEARED {
            None
        } else {
            Some(body_of(text).unwrap_or_default())
        });
    }

    /// Returns a reminder when `sections` differ from the retained snapshot.
    ///
    /// The first snapshot uses the short intro. A later one says it replaces earlier snapshots,
    /// including facts kept inside a compaction summary. An empty section list after a snapshot
    /// was admitted emits the cleared reminder. Identical sections return `None`.
    #[must_use]
    pub fn project(&mut self, sections: &[ContextSnapshotSection]) -> Option<String> {
        let body = sections
            .iter()
            .map(|section| section.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let same = match &self.retained {
            None => sections.is_empty(),
            Some(None) => sections.is_empty(),
            Some(Some(previous)) => !sections.is_empty() && previous == &body,
        };
        if same {
            return None;
        }
        let first = self.retained.is_none();
        let text = if sections.is_empty() {
            CLEARED.to_owned()
        } else {
            let intro = if first { FIRST_INTRO } else { LATER_INTRO };
            let escaped = escape_reminder_close(&body);
            format!("{REMINDER_PREFIX}{intro}\n\n{escaped}\n</system-reminder>")
        };
        self.retained = Some(if sections.is_empty() {
            None
        } else {
            Some(body)
        });
        Some(text)
    }
}

/// Inserts `text` immediately before the latest user message, in both the live request and the
/// transcript the next step rebuilds from.
pub fn admit(messages: &mut Vec<Message>, request_messages: &mut Vec<Message>, text: String) {
    let block = vec![ContentBlock::Text { text: text.clone() }];
    insert_before_last_user(request_messages, Message::new(Role::User, block.clone()));
    insert_before_last_user(messages, Message::new(Role::User, block));
}

fn insert_before_last_user(messages: &mut Vec<Message>, message: Message) {
    let index = messages
        .iter()
        .rposition(|message| message.role == Role::User)
        .unwrap_or(messages.len());
    messages.insert(index, message);
}

fn reminder_text(message: &Message) -> Option<&str> {
    if message.role != Role::User {
        return None;
    }
    let ContentBlock::Text { text } = message.content.first()? else {
        return None;
    };
    text.starts_with(REMINDER_PREFIX).then_some(text.as_str())
}

fn body_of(text: &str) -> Option<String> {
    let inner = text
        .strip_prefix(REMINDER_PREFIX)?
        .strip_suffix("\n</system-reminder>")?;
    let body = inner.split_once("\n\n")?.1;
    Some(body.to_owned())
}

/// Upstream replaces a closing reminder tag inside section text so the wrapper cannot be cut short.
fn escape_reminder_close(body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let mut out = String::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        if lower[index..].starts_with("</system-reminder")
            && let Some(end) = lower[index..].find('>')
        {
            out.push_str("<\\");
            out.push_str(&body[index + 1..index + end + 1]);
            index += end + 1;
            continue;
        }
        let ch = body[index..].chars().next().unwrap_or(' ');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(text: &str) -> ContextSnapshotSection {
        ContextSnapshotSection {
            name: "cwd".to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn the_first_empty_snapshot_is_omitted_and_a_repeat_is_silent() {
        let mut projection = RuntimeContextProjection::new();
        assert!(projection.project(&[]).is_none());
        let first = projection.project(&[section("cwd /work")]).expect("admit");
        assert!(first.contains(FIRST_INTRO));
        assert!(first.contains("cwd /work"));
        assert!(projection.project(&[section("cwd /work")]).is_none());
    }

    #[test]
    fn a_changed_snapshot_says_it_replaces_the_previous_one() {
        let mut projection = RuntimeContextProjection::new();
        let _ = projection.project(&[section("cwd /a")]);
        let next = projection.project(&[section("cwd /b")]).expect("replace");
        assert!(next.contains(LATER_INTRO));
        assert!(next.contains("cwd /b"));
    }

    #[test]
    fn clearing_after_a_snapshot_emits_the_none_reminder() {
        let mut projection = RuntimeContextProjection::new();
        let _ = projection.project(&[section("cwd /a")]);
        assert_eq!(projection.project(&[]).as_deref(), Some(CLEARED));
        assert!(projection.project(&[]).is_none());
    }

    #[test]
    fn a_closing_tag_inside_a_section_cannot_end_the_wrapper() {
        let mut projection = RuntimeContextProjection::new();
        let text = projection
            .project(&[section("see </system-reminder> now")])
            .expect("admit");
        assert!(text.contains("<\\/system-reminder>"));
        assert!(text.ends_with("</system-reminder>"));
    }

    #[test]
    fn restore_treats_an_existing_reminder_as_already_admitted() {
        let mut projection = RuntimeContextProjection::new();
        let admitted = projection
            .project(&[section("cwd /work")])
            .expect("admit");
        let mut again = RuntimeContextProjection::new();
        again.restore(&[Message::new(
            Role::User,
            vec![ContentBlock::Text { text: admitted }],
        )]);
        assert!(again.project(&[section("cwd /work")]).is_none());
    }
}

//! Session log export: canonical JSONL text and a ZIP archive for download.
//!
//! Upstream `session-log-export` streams a ZIP with the session log plus attachments. This module
//! packs JSONL and optional attachment bytes into a store-method ZIP; HTTP download routes live in
//! `girder-rpc`.

use std::collections::BTreeSet;
use std::io::Write;

use serde_json::json;

use crate::api::remote::SessionHeaderMeta;
use crate::session::SessionEvent;

/// Current session format generation used in export basenames (`session.v4.jsonl`).
pub const SESSION_FORMAT_VERSION: u64 = 4;

/// Canonical filename for the root session log inside an export archive.
pub const SESSION_LOG_FILENAME: &str = "session.v4.jsonl";

/// Sidecar listing attachment paths that could not be resolved into the archive.
pub const ATTACHMENTS_MISSING_FILENAME: &str = "attachments-missing.txt";

/// One named byte blob to place in a ZIP.
#[derive(Clone, Debug)]
pub struct ZipEntry {
    /// Path inside the archive (`session.v4.jsonl`, `media/<id>.png`, …).
    pub path: String,
    /// File bytes.
    pub bytes: Vec<u8>,
}

/// Physical header line fields for a canonical session-log export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportSessionHeader {
    /// Session id.
    pub id: String,
    /// Format generation (defaults to [`SESSION_FORMAT_VERSION`]).
    pub version: u64,
    /// Creation time in milliseconds since the epoch.
    pub created_at: u64,
    /// Working directory, when recorded.
    pub cwd: Option<String>,
    /// Parent session id, when this log was forked or seeded.
    pub parent_session: Option<String>,
    /// Whether the log starts with inherited seed events.
    pub is_seeded: bool,
    /// Origin tag (`subagent`, …).
    pub origin: Option<String>,
    /// Distance from the root session.
    pub delegation_depth: u64,
    /// Agent preset name, when recorded.
    pub agent_preset: Option<String>,
}

impl ExportSessionHeader {
    /// Builds an export header from catalog metadata.
    #[must_use]
    pub fn from_meta(id: impl Into<String>, meta: &SessionHeaderMeta) -> Self {
        Self {
            id: id.into(),
            version: SESSION_FORMAT_VERSION,
            created_at: meta.created_at,
            cwd: meta.cwd.clone(),
            parent_session: meta.parent_session.clone(),
            is_seeded: meta.is_seeded,
            origin: meta.origin.clone(),
            delegation_depth: meta.delegation_depth,
            agent_preset: meta.agent_preset.clone(),
        }
    }

    /// Minimal header when only the id is known (cold path / unit tests).
    #[must_use]
    pub fn minimal(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: SESSION_FORMAT_VERSION,
            created_at: 0,
            cwd: None,
            parent_session: None,
            is_seeded: false,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        }
    }

    fn to_header_line(&self) -> serde_json::Value {
        let mut object = json!({
            "type": "session",
            "version": self.version,
            "id": self.id,
            "createdAt": self.created_at,
            "isSeeded": self.is_seeded,
            "delegationDepth": self.delegation_depth,
        });
        let map = object.as_object_mut().expect("object");
        if let Some(cwd) = &self.cwd {
            map.insert("cwd".to_owned(), json!(cwd));
        }
        if let Some(parent) = &self.parent_session {
            map.insert("parentSession".to_owned(), json!(parent));
        }
        if let Some(origin) = &self.origin {
            map.insert("origin".to_owned(), json!(origin));
        }
        if let Some(preset) = &self.agent_preset {
            map.insert("agentPreset".to_owned(), json!(preset));
        }
        object
    }
}

/// Serializes events as canonical JSONL: one physical header line, then one event per line,
/// with a trailing newline (DSH `serializeSessionLog`).
#[must_use]
pub fn serialize_session_log_jsonl(header: &ExportSessionHeader, events: &[SessionEvent]) -> String {
    let mut out = String::new();
    out.push_str(&header.to_header_line().to_string());
    out.push('\n');
    for event in events {
        match serde_json::to_string(event) {
            Ok(line) => {
                out.push_str(&line);
                out.push('\n');
            }
            Err(_) => {
                out.push_str(
                    &json!({
                        "type": "export-error",
                        "message": "event could not be serialized",
                    })
                    .to_string(),
                );
                out.push('\n');
            }
        }
    }
    out
}

/// Attachment ids referenced by exportable events (image offload + any `attachments` arrays).
#[must_use]
pub fn attachment_ids_in_events(events: &[SessionEvent]) -> Vec<String> {
    let mut ids = BTreeSet::new();
    for event in events {
        if let SessionEvent::ImageOffload { attachments } = event {
            for id in attachments {
                if !id.is_empty() {
                    ids.insert(id.clone());
                }
            }
        }
    }
    ids.into_iter().collect()
}

/// One child session log to nest under `subagents/<id>/`.
#[derive(Clone, Debug)]
pub struct SubagentExportLog {
    /// Child session header (id used as path segment).
    pub header: ExportSessionHeader,
    /// Child events.
    pub events: Vec<SessionEvent>,
}

/// One attachment path that could not be resolved into archive bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingAttachment {
    /// Archive-relative path that would have been written.
    pub path: String,
    /// Human-readable reason (DSH wording when known).
    pub reason: String,
}

/// Builds a ZIP with the root log, optional subagent logs, `media/`, `files/`, and an optional
/// `attachments-missing.txt` sidecar.
#[must_use]
pub fn session_log_zip_bundle(
    header: &ExportSessionHeader,
    events: &[SessionEvent],
    subagents: &[SubagentExportLog],
    media: &[(String, Vec<u8>, &str)],
    files: &[(String, Vec<u8>, &str)],
    missing: &[MissingAttachment],
) -> Vec<u8> {
    let body = serialize_session_log_jsonl(header, events);
    let mut entries = vec![ZipEntry {
        path: SESSION_LOG_FILENAME.to_owned(),
        bytes: body.into_bytes(),
    }];
    for child in subagents {
        let safe = safe_segment(&child.header.id);
        entries.push(ZipEntry {
            path: format!("subagents/{safe}/{SESSION_LOG_FILENAME}"),
            bytes: serialize_session_log_jsonl(&child.header, &child.events).into_bytes(),
        });
    }
    for (id, bytes, ext) in media {
        entries.push(ZipEntry {
            path: format!("media/{}.{ext}", safe_segment(id)),
            bytes: bytes.clone(),
        });
    }
    for (digest_or_id, bytes, name) in files {
        entries.push(ZipEntry {
            path: file_entry_path(digest_or_id, name),
            bytes: bytes.clone(),
        });
    }
    if !missing.is_empty() {
        let mut report = String::new();
        for entry in missing {
            report.push_str(&entry.path);
            report.push('\t');
            report.push_str(&entry.reason);
            report.push('\n');
        }
        entries.push(ZipEntry {
            path: ATTACHMENTS_MISSING_FILENAME.to_owned(),
            bytes: report.into_bytes(),
        });
    }
    zip_entries(&entries)
}

/// Builds a ZIP with the session log and optional attachment entries under `media/`.
#[must_use]
pub fn session_log_zip_with_attachments(
    session_id: &str,
    events: &[SessionEvent],
    attachments: &[(String, Vec<u8>, &str)],
) -> Vec<u8> {
    let header = ExportSessionHeader::minimal(session_id);
    session_log_zip_bundle(&header, events, &[], attachments, &[], &[])
}

/// Builds a ZIP whose sole entry is the session log JSONL.
#[must_use]
pub fn session_log_zip(session_id: &str, events: &[SessionEvent]) -> Vec<u8> {
    session_log_zip_with_attachments(session_id, events, &[])
}

/// Suggested download filename: `dsh-session-<id>.zip` (DSH archive naming).
#[must_use]
pub fn session_log_zip_filename(session_id: &str) -> String {
    let safe = safe_segment(session_id);
    if safe.is_empty() {
        "dsh-session.zip".to_owned()
    } else {
        format!("dsh-session-{safe}.zip")
    }
}

/// Archive path for a generic file attachment (`files/<2>/<digest>/<name>`).
#[must_use]
pub fn file_entry_path(digest_or_id: &str, name: &str) -> String {
    let digest = digest_or_id.strip_prefix("sha256:").unwrap_or(digest_or_id);
    let digest = safe_segment(digest);
    let prefix: String = digest.chars().take(2).collect();
    let name = {
        let cleaned = name
            .chars()
            .map(|c| match c {
                '\\' | '/' | '\0'..='\u{001f}' | '\u{007f}' => '_',
                other => other,
            })
            .collect::<String>();
        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            "file".to_owned()
        } else {
            cleaned
        }
    };
    format!("files/{prefix}/{digest}/{name}")
}

fn safe_segment(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Packs owned entries into a ZIP archive (store method).
#[must_use]
pub fn zip_entries(entries: &[ZipEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offsets = Vec::new();

    for entry in entries {
        let name_bytes = entry.path.as_bytes();
        let data = entry.bytes.as_slice();
        let crc = crc32(data);
        let size = data.len() as u32;
        offsets.push(out.len() as u32);

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offsets.last().copied().unwrap_or(0).to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);

    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    let _ = out.flush();
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (!(crc & 1)).wrapping_add(1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_starts_with_physical_header_then_events() {
        let header = ExportSessionHeader {
            id: "s1".to_owned(),
            version: SESSION_FORMAT_VERSION,
            created_at: 42,
            cwd: Some("/work".to_owned()),
            parent_session: None,
            is_seeded: false,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        };
        let events = vec![SessionEvent::SessionFeedbackRecord {
            text: Some("ok".to_owned()),
            category: None,
        }];
        let text = serialize_session_log_jsonl(&header, &events);
        let mut lines = text.lines();
        let first = lines.next().expect("header");
        assert!(first.contains(r#""type":"session""#));
        assert!(first.contains(r#""id":"s1""#));
        assert!(first.contains(r#""version":4"#));
        assert!(first.contains(r#""cwd":"/work""#));
        assert_eq!(lines.count(), 1);
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn zip_embeds_attachments_under_media() {
        let events = vec![SessionEvent::ImageOffload {
            attachments: vec!["img1".to_owned()],
        }];
        assert_eq!(attachment_ids_in_events(&events), vec!["img1".to_owned()]);
        let zip = session_log_zip_with_attachments(
            "s1",
            &events,
            &[("img1".to_owned(), b"PNG".to_vec(), "png")],
        );
        assert!(zip.windows(4).any(|w| w == [0x50, 0x4b, 0x03, 0x04]));
        assert!(
            zip.windows(b"media/img1.png".len())
                .any(|w| w == b"media/img1.png")
        );
        assert!(
            zip.windows(SESSION_LOG_FILENAME.len())
                .any(|w| w == SESSION_LOG_FILENAME.as_bytes())
        );
    }

    #[test]
    fn zip_bundle_nests_subagents_files_and_missing_report() {
        let root = ExportSessionHeader::minimal("root");
        let child = SubagentExportLog {
            header: ExportSessionHeader {
                id: "child-a".to_owned(),
                origin: Some("subagent".to_owned()),
                parent_session: Some("root".to_owned()),
                ..ExportSessionHeader::minimal("child-a")
            },
            events: vec![],
        };
        let missing = [MissingAttachment {
            path: "media/gone.png".to_owned(),
            reason: "Attachment object is missing.".to_owned(),
        }];
        let zip = session_log_zip_bundle(
            &root,
            &[],
            &[child],
            &[],
            &[(
                "sha256:abcd1234".to_owned(),
                b"PDF".to_vec(),
                "notes.pdf",
            )],
            &missing,
        );
        assert!(
            zip.windows(b"subagents/child-a/session.v4.jsonl".len())
                .any(|w| w == b"subagents/child-a/session.v4.jsonl")
        );
        assert!(
            zip.windows(b"files/ab/abcd1234/notes.pdf".len())
                .any(|w| w == b"files/ab/abcd1234/notes.pdf")
        );
        assert!(
            zip.windows(ATTACHMENTS_MISSING_FILENAME.len())
                .any(|w| w == ATTACHMENTS_MISSING_FILENAME.as_bytes())
        );
        assert_eq!(
            session_log_zip_filename("root"),
            "dsh-session-root.zip"
        );
    }
}

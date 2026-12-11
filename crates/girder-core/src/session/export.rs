//! Session log export: canonical JSONL text and a ZIP archive for download.
//!
//! Upstream `session-log-export` streams a ZIP with the session log plus attachments. This module
//! packs JSONL and optional attachment bytes into a store-method ZIP; HTTP download routes live in
//! `girder-rpc`.

use std::collections::BTreeSet;
use std::io::Write;

use serde_json::json;

use crate::session::SessionEvent;

/// Canonical filename for the root session log inside an export archive.
pub const SESSION_LOG_FILENAME: &str = "session.jsonl";

/// One named byte blob to place in a ZIP.
#[derive(Clone, Debug)]
pub struct ZipEntry {
    /// Path inside the archive (`session.jsonl`, `media/<id>.png`, …).
    pub path: String,
    /// File bytes.
    pub bytes: Vec<u8>,
}

/// Serializes events as canonical JSONL (one JSON object per line, trailing newline).
#[must_use]
pub fn serialize_session_log_jsonl(events: &[SessionEvent]) -> String {
    let mut out = String::new();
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

/// Builds a ZIP with the session log and optional attachment entries under `media/`.
#[must_use]
pub fn session_log_zip_with_attachments(
    _session_id: &str,
    events: &[SessionEvent],
    attachments: &[(String, Vec<u8>, &str)],
) -> Vec<u8> {
    let body = serialize_session_log_jsonl(events);
    let mut entries = vec![ZipEntry {
        path: SESSION_LOG_FILENAME.to_owned(),
        bytes: body.into_bytes(),
    }];
    for (id, bytes, ext) in attachments {
        let safe: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let ext = if ext.is_empty() { "bin" } else { ext };
        entries.push(ZipEntry {
            path: format!("media/{safe}.{ext}"),
            bytes: bytes.clone(),
        });
    }
    zip_entries(&entries)
}

/// Builds a ZIP whose sole entry is the session log JSONL.
#[must_use]
pub fn session_log_zip(session_id: &str, events: &[SessionEvent]) -> Vec<u8> {
    session_log_zip_with_attachments(session_id, events, &[])
}

/// Suggested download filename: `session-<id>.zip`.
#[must_use]
pub fn session_log_zip_filename(session_id: &str) -> String {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if safe.is_empty() {
        "session.zip".to_owned()
    } else {
        format!("session-{safe}.zip")
    }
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
    fn jsonl_is_one_line_per_event() {
        let events = vec![SessionEvent::SessionFeedbackRecord {
            text: Some("ok".to_owned()),
            category: None,
        }];
        let text = serialize_session_log_jsonl(&events);
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("ok"));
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
    }
}

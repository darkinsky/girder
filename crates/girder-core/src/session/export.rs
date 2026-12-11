//! Session log export: canonical JSONL text and a ZIP archive for download.
//!
//! Upstream `session-log-export` streams a ZIP with the session log plus attachments. This module
//! covers the host-side archive half: serialize the logical log as JSONL and pack it into a ZIP
//! (stored entries). Attachment embedding and HTTP download routes stay with the RPC/host layer.

use std::io::Write;

use serde_json::json;

use crate::session::SessionEvent;

/// Canonical filename for the root session log inside an export archive.
pub const SESSION_LOG_FILENAME: &str = "session.jsonl";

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
                // A single event that cannot serialize must not abort the whole export: skip it
                // with a placeholder so the archive still opens and surrounding events remain.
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

/// Builds a ZIP whose sole entry is the session log JSONL under [`SESSION_LOG_FILENAME`].
///
/// Entries use the store (no compression) method so the archive needs no DEFLATE dependency beyond
/// what the crate already carries for other paths; CRC-32 is still written so unzip tools accept it.
#[must_use]
pub fn session_log_zip(session_id: &str, events: &[SessionEvent]) -> Vec<u8> {
    let body = serialize_session_log_jsonl(events);
    let name = if session_id.is_empty() {
        SESSION_LOG_FILENAME.to_owned()
    } else {
        // Keep a stable, path-safe name: one log per archive root for the common single-session case.
        SESSION_LOG_FILENAME.to_owned()
    };
    zip_store(&[(&name, body.as_bytes())])
}

/// Suggested download filename: `session-<id>.zip`, falling back when the id is blank.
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

/// Packs named byte slices into a ZIP archive (store method).
fn zip_store(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offsets = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = data.len() as u32;
        offsets.push(out.len() as u32);

        // Local file header.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // signature
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method = store
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes()); // compressed
        out.extend_from_slice(&size.to_le_bytes()); // uncompressed
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header (filled after loop into `central`).
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // int attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
        central.extend_from_slice(&offsets.last().copied().unwrap_or(0).to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory.
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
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
    use crate::session::SessionEvent;

    #[test]
    fn jsonl_is_one_line_per_event() {
        let events = vec![
            SessionEvent::SessionFeedbackRecord {
                text: Some("ok".to_owned()),
                category: None,
            },
        ];
        let text = serialize_session_log_jsonl(&events);
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("ok"));
    }

    #[test]
    fn zip_contains_local_header_and_filename() {
        let zip = session_log_zip("abc", &[]);
        assert!(zip.windows(4).any(|w| w == [0x50, 0x4b, 0x03, 0x04]));
        assert!(zip.windows(SESSION_LOG_FILENAME.len()).any(|w| w == SESSION_LOG_FILENAME.as_bytes()));
        assert_eq!(session_log_zip_filename("a/b"), "session-a-b.zip");
    }
}

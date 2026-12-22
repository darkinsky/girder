//! Base64 output transport used by the E2B subprocess wrapper.

use super::{E2BError, decode_base64, encode_base64};

/// Reserved non-base64 frame proving that one remote encoder reached clean EOF.
pub const OUTPUT_COMPLETE_FRAME: &str = "!dsh-e2b-output-complete!";

/// Incrementally decode newline-delimited base64 frames.
#[derive(Debug, Default)]
pub struct Base64Decoder {
    pending: String,
    complete: bool,
}

impl Base64Decoder {
    /// Decode every complete newline-delimited frame in one arbitrarily split callback.
    pub fn push(&mut self, text: &str) -> Result<Vec<u8>, E2BError> {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        self.pending.push_str(text);
        let mut decoded = Vec::new();
        loop {
            let Some(boundary) = self.pending.find('\n') else {
                break;
            };
            let frame = self.pending[..boundary].to_owned();
            self.pending = self.pending[boundary + 1..].to_owned();
            if frame == OUTPUT_COMPLETE_FRAME {
                if self.complete {
                    return Err(E2BError::Protocol(
                        "subprocess-e2b: duplicate output transport completion".to_owned(),
                    ));
                }
                self.complete = true;
                continue;
            }
            if self.complete {
                return Err(E2BError::Protocol(
                    "subprocess-e2b: output transport continued after completion".to_owned(),
                ));
            }
            if frame.is_empty()
                || !frame.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
                })
            {
                return Err(E2BError::Protocol(
                    "subprocess-e2b: invalid base64 output transport".to_owned(),
                ));
            }
            let bytes = decode_base64(&frame).ok_or_else(|| {
                E2BError::Protocol("subprocess-e2b: invalid base64 output transport".to_owned())
            })?;
            if encode_base64(&bytes) != frame {
                return Err(E2BError::Protocol(
                    "subprocess-e2b: invalid base64 output transport".to_owned(),
                ));
            }
            decoded.extend_from_slice(&bytes);
        }
        Ok(decoded)
    }

    /// Validate clean encoder completion.
    pub fn finish(&mut self, require_complete: bool) -> Result<(), E2BError> {
        if !require_complete {
            self.pending.clear();
            return Ok(());
        }
        if !self.pending.is_empty() {
            return Err(E2BError::Protocol(
                "subprocess-e2b: truncated base64 output transport".to_owned(),
            ));
        }
        if !self.complete {
            return Err(E2BError::Protocol(
                "subprocess-e2b: incomplete output transport".to_owned(),
            ));
        }
        Ok(())
    }
}

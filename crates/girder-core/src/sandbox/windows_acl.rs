//! Deterministic identities used by the Windows ACL sandbox.
//!
//! These functions deliberately stop at SID derivation.  Creating restricted tokens, writing
//! NTFS ACEs, and spawning with those tokens are Windows-only effects owned by the eventual ACL
//! runner; deriving an identity is pure and can be verified on every host.  Callers must pass the
//! canonical path string, matching the upstream contract.

use sha2::{Digest, Sha256};

const SUBAUTHORITY_MODULUS: u32 = (1 << 30) - 1;

fn subauthorities(input: &[u8]) -> (u32, u32) {
    let digest = Sha256::digest(input);
    let first = (u32::from_le_bytes(digest[0..4].try_into().expect("fixed digest width"))
        % SUBAUTHORITY_MODULUS)
        + 1;
    let second = (u32::from_le_bytes(digest[4..8].try_into().expect("fixed digest width"))
        % SUBAUTHORITY_MODULUS)
        + 1;
    (first, second)
}

/// Derives the stable write identity for one canonical workspace.
///
/// The returned SDDL form is `S-1-4-x-y`.  The identity has no authority by itself: it becomes
/// useful only when an ACL grants it access and a restricted token carries it.
#[must_use]
pub fn workspace_write_sid(canonical_workspace: &str) -> String {
    let (first, second) = subauthorities(canonical_workspace.as_bytes());
    format!("S-1-4-{first}-{second}")
}

/// Derives the private write identity for one canonical temporary directory.
///
/// The `temp\0` domain separator and trailing `-1` keep temporary-directory identities distinct
/// from workspace identities and from one another.
#[must_use]
pub fn temp_write_sid(canonical_temp_dir: &str) -> String {
    let mut input = Vec::with_capacity(5 + canonical_temp_dir.len());
    input.extend_from_slice(b"temp\0");
    input.extend_from_slice(canonical_temp_dir.as_bytes());
    let (first, second) = subauthorities(&input);
    format!("S-1-4-{first}-{second}-1")
}

#[cfg(test)]
mod tests {
    use super::{temp_write_sid, workspace_write_sid};

    #[test]
    fn workspace_sid_is_stable_and_uses_the_workspace_domain() {
        assert_eq!(
            workspace_write_sid(r"C:\work\repo"),
            "S-1-4-134294048-709749585"
        );
        assert_eq!(
            workspace_write_sid(r"C:\work\repo"),
            workspace_write_sid(r"C:\work\repo")
        );
    }

    #[test]
    fn temp_sid_is_domain_separated_from_workspace_sid() {
        assert_eq!(
            temp_write_sid(r"C:\Users\alice\AppData\Local\Temp\girder-abc"),
            "S-1-4-900620610-69315959-1"
        );
        assert_ne!(
            temp_write_sid(r"C:\work\repo"),
            workspace_write_sid(r"C:\work\repo")
        );
    }
}

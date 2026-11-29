//! Scope salting for cache keys (#2267).
//!
//! Per-scope stores already live in separate directories; salting the key as
//! well means a store mounted in the wrong place still cannot produce a hit.

use crate::ContentHash;

/// Mix `scope` into `key`. `None` returns `key` unchanged, so unscoped keys
/// stay bit-identical to keys from before scopes existed.
#[must_use]
pub fn scope_salted_key(key: ContentHash, scope: Option<&str>) -> ContentHash {
    let Some(scope) = scope else { return key };
    let mut hasher = kernal_api::hash::Blake3Hasher::new();
    hasher.update(b"zccache-scope-key-v1\0");
    hasher.update(&(scope.len() as u64).to_le_bytes());
    hasher.update(scope.as_bytes());
    hasher.update(key.as_bytes());
    ContentHash::from_bytes(*hasher.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unscoped_is_identity_and_scopes_separate() {
        let base = crate::hash_bytes(b"artifact");
        assert_eq!(scope_salted_key(base, None), base);
        let a = scope_salted_key(base, Some("A"));
        assert_ne!(a, base);
        assert_ne!(a, scope_salted_key(base, Some("B")));
        assert_eq!(a, scope_salted_key(base, Some("A")));
    }
}

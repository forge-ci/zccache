//! #2267: with `ZCCACHE_SCOPE` unset, artifact keys are bit-identical to the
//! pre-scope keys, and a scope id changes them.

use super::make_context;
use crate::context::{compute_artifact_key, compute_context_key};

const GOLDEN_CC_ARTIFACT_KEY: &str =
    "14d1a993dddbdd1bff5bcd129af655b2ea9b51b66745241d67e54df677025159";

#[test]
fn unscoped_cc_artifact_key_is_unchanged() {
    let ctx = make_context("/src/main.cpp", &["/src/include"], &["FOO=1"]);
    let context_key = compute_context_key(&ctx, None, None);
    let mut files = vec![(
        std::path::PathBuf::from("/src/main.cpp"),
        zccache_hash::hash_bytes(b"int main() { return 0; }"),
    )];
    let key = compute_artifact_key(&context_key, &mut files, None);
    assert_eq!(key.hash().to_hex(), GOLDEN_CC_ARTIFACT_KEY);
}

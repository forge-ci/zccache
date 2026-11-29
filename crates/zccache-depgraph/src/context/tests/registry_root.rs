//! Guards for registry-crate keys across cargo homes (forge-ci/soldr#4402).
//!
//! rustc embeds a registry crate's absolute source path in panic locations
//! and debuginfo, so the key must keep that path unless a remap rewrites it.
//! The fix for the cross-repo 0-hit split therefore lives in soldr (one
//! `CARGO_HOME` per host), not in relaxing these keys.

use std::path::Path;

use super::make_rustc_context;

const SRC: &str = "registry/src/index.crates.io-1949cf8c6b5b557f/foo-1.0.0/src/lib.rs";

#[test]
fn registry_source_path_differs_keys_without_remap() {
    let a = make_rustc_context(&format!("/A/{SRC}"), "2021");
    let b = make_rustc_context(&format!("/B/{SRC}"), "2021");

    assert_ne!(a.context_key(), b.context_key());
    // Not even a workspace root makes them equal: the registry is outside it.
    assert_ne!(
        a.context_key_with_root(Some(Path::new("/work/a"))),
        b.context_key_with_root(Some(Path::new("/work/b"))),
        "different registry roots must stay cache-distinct without a remap"
    );
}

#[test]
fn same_cargo_home_same_key() {
    let source = format!("/home/u/.cargo/{SRC}");
    let mut a = make_rustc_context(&source, "2021");
    a.remap_path_prefixes = vec!["/a/zccache=.".to_string()];
    let mut b = make_rustc_context(&source, "2021");
    b.remap_path_prefixes = vec!["/b/zccache-preprune=.".to_string()];

    assert_eq!(
        a.context_key_with_root(Some(Path::new("/a/zccache"))),
        b.context_key_with_root(Some(Path::new("/b/zccache-preprune"))),
        "one CARGO_HOME plus a worktree remap must share the registry artifact"
    );
}

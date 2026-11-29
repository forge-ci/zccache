//! zccache#2275 bug 3: a rustc context whose only change is an extern's bytes.
//!
//! A registered context whose source and include set are unchanged but whose
//! `--extern` inputs moved (another target directory built a dependency with
//! different bytes) used to return `CacheVerdict::Cold`. The pipeline then
//! never looked the current key up, so building A, then B, then A again
//! recompiled every time, and the journal called each miss
//! `context_not_found` even though the context existed. The key computed
//! from the current externs is a legitimate lookup key, exactly like the
//! env-dep case (#1021).

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use zccache_core::NormalizedPath;
use zccache_hash::{hash_bytes, ContentHash};

use super::super::context::{CompileContext, ContextKey};
use super::super::scanner::ScanResult;
use super::super::search_paths::IncludeSearchPaths;
use super::{CacheVerdict, DepGraph};

const SOURCE: &str = "/registry/dep-1.0.0/src/lib.rs";
const MODULE: &str = "/registry/dep-1.0.0/src/module.rs";
const EXTERN: &str = "/target-a/debug/deps/libupstream-0123.rlib";

fn context() -> CompileContext {
    CompileContext {
        source_file: NormalizedPath::from(SOURCE),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: hash_bytes(b"test-fixture"),
    }
}

fn hasher(generation: &AtomicU8) -> impl Fn(&Path) -> Option<ContentHash> + '_ {
    move |path: &Path| {
        if path == Path::new(EXTERN) {
            Some(hash_bytes(&[generation.load(Ordering::SeqCst)]))
        } else {
            Some(hash_bytes(path.to_string_lossy().as_bytes()))
        }
    }
}

fn graph_with_warm_context(generation: &AtomicU8) -> (DepGraph, ContextKey, super::ArtifactKey) {
    let graph = DepGraph::new();
    let registration = graph.register_rustc_with_key_and_root_result(
        ContextKey::from_raw([0x75; 32]),
        context(),
        None,
        vec![("upstream".to_string(), NormalizedPath::from(EXTERN))],
        None,
    );
    let artifact = graph
        .update(
            &registration.map_key,
            ScanResult {
                resolved: vec![NormalizedPath::from(MODULE)],
                unresolved: Vec::new(),
                has_computed: false,
            },
            hasher(generation),
        )
        .expect("context must become warm");
    (graph, registration.map_key, artifact)
}

#[test]
fn extern_only_change_looks_up_the_current_key() {
    let generation = AtomicU8::new(1);
    let (graph, key, artifact_1) = graph_with_warm_context(&generation);

    generation.store(2, Ordering::SeqCst);
    let artifact_2 = match graph.check(&key, |_| true, hasher(&generation)) {
        CacheVerdict::SourceChanged { artifact_key } => artifact_key,
        other => panic!("extern-only change must look the current key up, got {other:?}"),
    };
    assert_ne!(artifact_2, artifact_1, "the extern bytes must stay keyed");

    // Back to the first target directory's extern: its key is looked up again.
    generation.store(1, Ordering::SeqCst);
    assert!(matches!(
        graph.check(&key, |_| true, hasher(&generation)),
        CacheVerdict::SourceChanged { artifact_key } if artifact_key == artifact_1
    ));
}

#[test]
fn extern_only_change_is_not_reported_as_a_missing_context() {
    let generation = AtomicU8::new(1);
    let (graph, key, artifact_1) = graph_with_warm_context(&generation);

    generation.store(2, Ordering::SeqCst);
    let (verdict, reason) = graph.check_diagnostic(&key, |_| true, hasher(&generation));
    assert!(
        matches!(verdict, CacheVerdict::SourceChanged { artifact_key } if artifact_key != artifact_1),
        "got {verdict:?} ({reason})"
    );
    assert!(
        reason.starts_with("rustc extern inputs changed"),
        "{reason}"
    );
}

#[test]
fn a_changed_module_still_forces_a_rescan() {
    let generation = AtomicU8::new(1);
    let (graph, key, _) = graph_with_warm_context(&generation);
    generation.store(2, Ordering::SeqCst);
    let drifted = |path: &Path| {
        if path == Path::new(MODULE) {
            Some(hash_bytes(b"edited module"))
        } else {
            hasher(&generation)(path)
        }
    };
    assert!(matches!(
        graph.check(&key, |_| true, drifted),
        CacheVerdict::HeadersChanged { .. }
    ));
}

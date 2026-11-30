use super::*;
use crate::{IncludeSearchPaths, ScanResult};

#[test]
fn artifact_references_survive_rebase_reload_and_removal() {
    let graph = DepGraph::new();
    let mut context = CompileContext {
        source_file: "/first/source.c".into(),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: zccache_hash::hash_bytes(b"compiler"),
    };
    let first = graph.register_with_root(context.clone(), Some("/first".into()));
    let scan = ScanResult {
        resolved: Vec::new(),
        unresolved: Vec::new(),
        has_computed: false,
    };
    let original = graph
        .update(&first, scan.clone(), |_| {
            Some(zccache_hash::hash_bytes(b"first"))
        })
        .unwrap()
        .hash()
        .to_hex();
    assert!(graph.references_artifact_key(&original));
    context.source_file = "/second/source.c".into();
    let second = graph.register_with_root(context, Some("/second".into()));
    assert_eq!(first, second);
    let first_instance = *graph
        .contexts_iter()
        .find(|entry| entry.context.source_file.as_path() == Path::new("/first/source.c"))
        .unwrap()
        .key();

    let root = tempfile::tempdir().unwrap();
    let snapshot = root.path().join("depgraph.bin");
    crate::save_to_file(&graph, &snapshot).unwrap();
    let graph = crate::load_from_file(&snapshot).unwrap();
    assert_eq!(graph.evict_contexts(&[first_instance]), 1);
    assert!(graph.references_artifact_key(&original));
    let replacement = graph
        .update(&second, scan, |_| Some(zccache_hash::hash_bytes(b"second")))
        .unwrap()
        .hash()
        .to_hex();
    assert!(!graph.references_artifact_key(&original));
    assert!(graph.references_artifact_key(&replacement));
    assert_eq!(
        graph.invalidate_artifact_keys(&[replacement.clone()].into()),
        1
    );
    assert!(!graph.references_artifact_key(&replacement));

    let current = graph
        .update(
            &second,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            |_| Some(zccache_hash::hash_bytes(b"third")),
        )
        .unwrap()
        .hash()
        .to_hex();
    assert!(graph.references_artifact_key(&current));
    graph.clear();
    assert!(!graph.references_artifact_key(&current));
}

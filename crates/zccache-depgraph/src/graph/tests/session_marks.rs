//! #2462: which contexts existed before a session started.

use super::*;
use crate::search_paths::IncludeSearchPaths;
use zccache_core::NormalizedPath;

fn make_ctx(source: &str) -> CompileContext {
    CompileContext {
        source_file: NormalizedPath::from(source),
        include_search: IncludeSearchPaths::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: zccache_hash::hash_bytes(b"test-fixture"),
    }
}

#[test]
fn contexts_registered_after_the_mark_are_not_pre_existing() {
    let graph = DepGraph::new();
    let mark = graph.registration_mark();
    let key = graph.register(make_ctx("/src/a.c"));
    // A second registration of the same unit does not make it older.
    graph.register(make_ctx("/src/a.c"));

    assert!(!graph.registered_before(&key, mark));
    assert!(!graph.had_contexts_before(mark));
}

#[test]
fn contexts_registered_before_the_mark_are_pre_existing() {
    let graph = DepGraph::new();
    let old = graph.register(make_ctx("/src/a.c"));
    let mark = graph.registration_mark();
    let new = graph.register(make_ctx("/src/b.c"));

    assert!(graph.registered_before(&old, mark));
    assert!(!graph.registered_before(&new, mark));
    assert!(graph.had_contexts_before(mark));
}

#[test]
fn unregistered_key_is_not_pre_existing() {
    let graph = DepGraph::new();
    let key = make_ctx("/src/a.c").context_key();
    assert!(!graph.registered_before(&key, graph.registration_mark()));
}

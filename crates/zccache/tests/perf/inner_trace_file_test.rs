//! Wire-shape regression test for the `ZCCACHE_INNER_TRACE` sub-phase trace
//! (issue #940). The writer reads the environment once per process.
//!
//! This exercises the exact `compile_trace::record` writer the deep pipeline
//! seams call through `inner_trace::record_ns`; it asserts the JSONL line shape
//! that soldr's `bench/parse_compile_trace.py` parses.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;

#[test]
fn inner_trace_writes_jsonl_line_per_subphase() {
    use zccache_core::config::{CommandEnvExt as _, EnvKey};
    let dir = tempfile::tempdir().expect("temp dir");
    if crate::common::run_isolated(
        "inner_trace_file_test::inner_trace_writes_jsonl_line_per_subphase",
        |cmd| {
            // #2548: another integration case may already have initialized the writer.
            zccache::compile_trace::record("prior", 1, "other");
            cmd.env_key(
                EnvKey::ZccacheInnerTrace,
                dir.path().join("inner_trace.jsonl"),
            );
        },
    ) {
        return;
    }
    let trace_path = EnvKey::ZccacheInnerTrace.get_os().unwrap();

    // Emit one record per sub-phase #940 enumerates, mirroring what the
    // pipeline seams forward.
    for phase in [
        "input_hash",
        "cache_lookup",
        "cache_load",
        "rustc_spawn",
        "rustc_wait",
        "output_read",
        "cache_store",
    ] {
        zccache::compile_trace::record(phase, 1_234, "z0000002a");
    }

    let mut contents = String::new();
    std::fs::File::open(&trace_path)
        .expect("trace file was created")
        .read_to_string(&mut contents)
        .expect("trace file is readable");

    let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 7, "one JSONL line per sub-phase record");

    // First line carries the exact field order/shape soldr's parser depends on.
    let first = lines[0];
    assert!(
        first.starts_with(r#"{"ts_ns":"#),
        "line starts with ts_ns: {first}"
    );
    assert!(
        first.contains(r#""phase":"input_hash""#),
        "phase field present: {first}"
    );
    assert!(
        first.contains(r#""micros":1234"#),
        "micros field present: {first}"
    );
    assert!(
        first.contains(r#""compile_id":"z0000002a""#),
        "compile_id field present: {first}"
    );

    // Every enumerated sub-phase name made it to disk.
    for phase in [
        "input_hash",
        "cache_lookup",
        "cache_load",
        "rustc_spawn",
        "rustc_wait",
        "output_read",
        "cache_store",
    ] {
        assert!(
            contents.contains(&format!(r#""phase":"{phase}""#)),
            "sub-phase {phase} recorded"
        );
    }
}

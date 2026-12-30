//! Performance benchmark: warm-cache compilation latency.
//!
//! This is a thin shim. The implementation has been split across the
//! `perf_bench/` directory so each file stays under the 1000-LOC limit
//! while still being discoverable as a single `--test perf_bench_test`
//! test binary by cargo.
//!
//! See [`perf_bench/README.md`](perf_bench/README.md) for the module map.
//!
//! Run with: soldr cargo test -p zccache --test perf_bench_test -- --nocapture --ignored

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

#[path = "perf_bench/mod.rs"]
mod perf_bench;
#[path = "common/sccache.rs"]
mod sccache;

#[test]
fn sccache_measurement_never_changes_process_cache_dir() {
    for entry in
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/perf_bench")).unwrap()
    {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains("SccacheDir.set_var") && !source.contains("SccacheDir.remove_var"),
                "process-wide sccache override in {}",
                path.display()
            );
        }
    }
}

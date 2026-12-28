# Unified `integration` test target (RUST-037)

Consolidates all non-benchmark `crates/zccache/tests/` suites (`cache_native`,
`cache_pre_prune`, `cache_rust`, `cli`, `daemon_lifecycle`,
`depgraph_fingerprint`, `perf`, `stress`, `wire`) into a single linked
integration test binary alongside `perf_bench_test` (10 -> 2 binaries,
`forge-ci/zccache#2524`).

Each category subdirectory still holds its test files; `main.rs` mounts them
via `#[path = "../<category>/<file>.rs"] mod <file>;` so module paths
(`<file_stem>::<test_name>`) and per-module inner attributes stay unchanged.

## Adding a test

1. Add the file under its category directory (e.g. `tests/cache_rust/<name>.rs`).
2. Mount it in `tests/integration/main.rs` with `#[path = "../<category>/<name>.rs"] mod <name>;`.
3. Run a single module with:

```
cargo nextest run -p zccache --test integration -E 'test(/^<file_stem>::/)'
```

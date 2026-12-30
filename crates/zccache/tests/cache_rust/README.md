# Rust-toolchain cache — `cache_rust` integration tests

This directory covers the rustc cache (basic, restore, worktree, path remap, async populate), its adversarial matrices, the dylint cache, and the copy-on-write cargo contracts.

These modules share the integration test process (#2524). Use explicit cache roots or hold `crate::cache_env_lock()` across cache environment changes and restoration.

## Adding a test

1. Drop the file in this directory.
2. Register it in `../integration/main.rs` with `#[path = "../cache_rust/<file_stem>.rs"]` and `mod <file_stem>;`.
3. Keep any `#![cfg(...)]` gate or `#![allow(...)]` block as an inner attribute
   at the top of your file — it applies to your module alone.

Its test ID is `cache_rust::<file_stem>::<test_name>`. Run one with:

```
soldr cargo nextest run -p zccache --features zccache-bin,daemon-bin,test-support --test integration -E 'test(/^<file_stem>::/)'
```

## Modules

- `check_from_build` — a check served from an earlier build across a crate chain, on stable and nightly
- `cow_mediated_contracts`
- `cow_readonly_cargo`
- `false_green_check`
- `daemon_dylint_cache_test`
- `daemon_rustc_diagnostic_contract_test`
- `daemon_rustc_adversarial_concurrency_test`
- `daemon_rustc_adversarial_corner_cases_test`
- `daemon_rustc_adversarial_mutations_test`
- `daemon_rustc_cache_basic_test`
- `daemon_rustc_cache_path_remap_test`
- `daemon_rustc_cache_worktree_test`
- `daemon_rustc_issue_210_async_populate_test`
- `daemon_rustc_response_file_test` — cargo-style `rustc @argfile` (one argument per line, spilled past 30,000 characters) compiles and hits
- `daemon_rustc_restore_test`
- `daemon_workspace_pin_747`
- `uncached_passthrough_remap` — a refused unit still gets the worktree remap, so its dependents hit in a sibling worktree (#2464)
- `reflink_worktree_e2e` — `ZCCACHE_MODE` on a real reflink volume: parent/child worktree hits per mode (needs `ZCCACHE_REFLINK_E2E_ROOT`; run by the `reflink-e2e` CI job)

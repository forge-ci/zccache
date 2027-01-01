# CLI surface and wrapper — `cli` integration tests

This directory covers the `zccache` CLI verbs, the compiler wrappers, installer/distribution shape, and the formatter API.

These modules share the integration test process (#2524). Use explicit cache roots or hold `crate::cache_env_lock()` across cache environment changes and restoration.

## Adding a test

1. Drop the file in this directory.
2. Register it in `../integration/main.rs` with `#[path = "../cli/<file_stem>.rs"]` and `mod <file_stem>;`.
3. Keep any `#![cfg(...)]` gate or `#![allow(...)]` block as an inner attribute
   at the top of your file — it applies to your module alone.

Its test ID is `cli::<file_stem>::<test_name>`. Run one with:

```
soldr cargo nextest run -p zccache --features zccache-bin,daemon-bin,test-support --test integration -E 'test(/^<file_stem>::/)'
```

## Modules

- `ci_timeout_and_progress`
- `cli_cache_root`
- `cli_cli_crash_test`
- `cli_daemon_start`
- `cli_defender_exclusions`
- `cli_ino_convert`
- `cli_installers`
- `cli_kv`
- `cli_materialization_mode`
- `cli_meson_configure_cache`
- `cli_fp_key`
- `cli_no_spawn_guard`
- `cli_path_args`
- `cli_rust_plan_lifecycle`
- `cli_session_end`
- `cli_single_daemon_per_session`
- `cli_wrapper_failure_boundaries`
- `cli_wrapper_passthrough`
- `cli_wrapper_startup_budget`
- `formatter_api`
- `single_binary_distribution`

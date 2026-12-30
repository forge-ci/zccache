# Daemon lifecycle — `daemon_lifecycle` integration tests

This directory covers start/stop, cwd release, exe overwrite, stdio detach, spawn budgets and storms, crash minidumps, endpoint-scoped ownership records, and the embedded service.

These modules share the integration test process (#2524). Use explicit cache roots or hold `crate::cache_env_lock()` across cache environment changes and restoration.

## Adding a test

1. Drop the file in this directory.
2. Register it in `../integration/main.rs` with `#[path = "../daemon_lifecycle/<file_stem>.rs"]` and `mod <file_stem>;`.
3. Keep any `#![cfg(...)]` gate or `#![allow(...)]` block as an inner attribute
   at the top of your file — it applies to your module alone.

Its test ID is `daemon_lifecycle::<file_stem>::<test_name>`. Run one with:

```
soldr cargo nextest run -p zccache --features zccache-bin,daemon-bin,test-support --test integration -E 'test(/^<file_stem>::/)'
```

## Modules

- `daemon_cli_flow_test`
- `daemon_crash_minidump_test`
- `daemon_cwd_release`
- `daemon_endpoint_scoped_lock_test`
- `daemon_exe_overwrite`
- `daemon_idle_cpu_budget_test`
- `daemon_integration_test`
- `daemon_lockfile_ownership_test`
- `daemon_session_stats_test`
- `daemon_spawn_lockfile_budget_test`
- `daemon_spawn_storm_test`
- `daemon_stdio_detach`
- `daemon_tokio_console_test`
- `embedded_service_test`

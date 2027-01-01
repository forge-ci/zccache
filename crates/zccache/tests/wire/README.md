# Daemon wire-protocol — `wire` integration tests

This directory covers frame v1, the dispatcher, prost round-trips, protocol versioning, and IPC timeouts.

These modules share the integration test process (#2524). Use explicit cache roots or hold `crate::cache_env_lock()` across cache environment changes and restoration.

## Adding a test

1. Drop the file in this directory.
2. Register it in `../integration/main.rs` with `#[path = "../wire/<file_stem>.rs"]` and `mod <file_stem>;`.
3. Keep any `#![cfg(...)]` gate or `#![allow(...)]` block as an inner attribute
   at the top of your file — it applies to your module alone.

Its test ID is `wire::<file_stem>::<test_name>`. Run one with:

```
soldr cargo nextest run -p zccache --features zccache-bin,daemon-bin,test-support --test integration -E 'test(/^<file_stem>::/)'
```

## Modules

- `daemon_wire_dispatcher`
- `daemon_wire_frame_v1_test`
- `daemon_wire_perf_scaffold`
- `daemon_wire_prost_roundtrip`
- `daemon_wire_protocol_version`
- `ipc_timeout`

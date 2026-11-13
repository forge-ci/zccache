# Documentation Guide

Architecture docs are split by subsystem. Read only what's relevant to your current work.

## Which doc to read

| Working on crate | Read these |
|---|---|
| Starved CI matrices / pre-prune diagnosis | [ci-starved-matrix-runbook.md](ci-starved-matrix-runbook.md) — diagnosis and serial recovery |
| `zccache-cli` | [overview.md](architecture/overview.md) (2.1), [data-flow.md](architecture/data-flow.md) |
| `zccache-daemon` | [overview.md](architecture/overview.md) (2.2), [runtime.md](architecture/runtime.md) |
| `zccache-ipc` | [overview.md](architecture/overview.md) (2.3), [ipc.md](architecture/ipc.md) |
| `zccache-protocol` | [overview.md](architecture/overview.md) (2.4), [ipc.md](architecture/ipc.md) |
| `zccache-fscache` | [metadata-cache.md](architecture/metadata-cache.md) |
| `zccache-watcher` | [metadata-cache.md](architecture/metadata-cache.md) (watcher section) |
| Incremental index/context durability (#1954) | [artifact-store.md](architecture/artifact-store.md#incremental-durability-1954) |
| `zccache-artifact` | [artifact-store.md](architecture/artifact-store.md) |
| Resident payload lifetime and durable publication (#1965) | [artifact-store.md](architecture/artifact-store.md#resident-payload-lifetime-1965), `dylints/ban_resident_artifact_publication/README.md` |
| Compiler-store snapshot export/import and writer exclusion | [artifact-store.md](architecture/artifact-store.md#compiler-store-transport-snapshots-ciyml362) |
| Cross-filesystem COW materialization | [artifact-store.md](architecture/artifact-store.md), [portability.md](architecture/portability.md) |
| `ZCCACHE_MODE` materialization modes (#1683) | [artifact-store.md](architecture/artifact-store.md#materialization-mode-zccache_mode-1683), [embedded-service.md](architecture/embedded-service.md) |
| Private compiler staging paths | [artifact-store.md](architecture/artifact-store.md), [portability.md](architecture/portability.md) |
| Daemon-owned disk retention | [artifact-store.md](architecture/artifact-store.md), [runtime.md](architecture/runtime.md), [embedded-service.md](architecture/embedded-service.md) |
| `zccache-hash` | [overview.md](architecture/overview.md) (2.8) |
| `zccache-compiler` | [overview.md](architecture/overview.md) (2.9), [data-flow.md](architecture/data-flow.md) |
| Nested Dylint compiler caching | [data-flow.md](architecture/data-flow.md#nested-dylint-driver-caching) |
| `zccache-core` | [overview.md](architecture/overview.md) |
| Async state, lock/wait budgets and deadlock prevention | [runtime.md](architecture/runtime.md#bounded-synchronization-and-async-state) |
| Embedded host-daemon integration | [embedded-service.md](architecture/embedded-service.md) |
| Embedded maintenance limits and shutdown | [embedded-service.md](architecture/embedded-service.md#maintenance-limits-and-task-ownership) |
| Embedded bring-up timing and warm-state persistence (#1652) | [embedded-service.md](architecture/embedded-service.md#bring-up-and-warm-state-1652) |
| `zccache-symbols` | Crate README — 128-byte release footer, `<dump>.symref` sidecars, `zccache-stamp` CI helper |
| Perf measurement harness | [/PERF.md](../PERF.md) — local Docker matrix, scenarios, gate semantics |
| Crash and watchdog diagnostics (CLI + daemon) | [runtime.md](architecture/runtime.md#crash-dumper-shared-with-cli) — durable reports and wrapper failure pointers |
| Host-platform boundary (`kernal-api` plus private product adapters) | [portability.md](architecture/portability.md) — canonical native ownership and host-vs-compiler-target rule |
| kernal-api migration baseline (`zccache#1519`) | [kernal-api-migration.md](architecture/kernal-api-migration.md) — capability ownership, characterization, and comparable build evidence |
| Generic tool exec (`zccache exec`, issue #272) | [runtime.md § Generic tool exec](architecture/runtime.md#generic-tool-exec-zccache-exec) — `handle_exec.rs` + `cli/commands/exec.rs` |
| External tool fetch (`zccache fetch`, issue #1469) | [runtime.md § External tool fetch](architecture/runtime.md#external-tool-fetch-zccache-fetch-issue-1469) — `cli/commands/fetch.rs`, blob + extraction CAS |
| Environment boolean grammar and parsing ban (#1969) | `crates/zccache-core/src/config/env_policy.rs`, `dylints/ban_raw_env_flag/README.md` |
| HTTP deadlines and the raw transport ban (#1968) | `crates/zccache-download/README.md`, `dylints/ban_raw_network_access/README.md` |
| Small-tool stderr retention and null-sink ban (#1970) | `crates/zccache-core/README.md` (`small_tool`), `dylints/ban_swallowed_child_stdio/README.md` |
| Platform-specific issues | [portability.md](architecture/portability.md) |
| Python `exec_cached` caller-owned results | [runtime.md](architecture/runtime.md#python-caller-owned-exec_cached), [ipc.md](architecture/ipc.md#wire-selection) |
| Compile journal record shape | [journal-schema.md](journal-schema.md) |
| `ZCCACHE_CACHE_DIR` contract + `zccache cache-root` | [runtime.md § Cache root invariants](architecture/runtime.md#cache-root-invariants) |
| zccache vs sccache feature matrix | [FEATURE-MATRIX.md](FEATURE-MATRIX.md) — generated from [feature-matrix.yaml](feature-matrix.yaml) by `ci/render_feature_matrix.py` |
| Rustc diagnostic rendering keys (#1929) | [artifact-store.md](architecture/artifact-store.md#rustc-diagnostic-rendering-keys-1929) |
| Strict PCH serving + input mtime replay (#1952) | [artifact-store.md](architecture/artifact-store.md#strict-pch-serving-1952) — `handle_compile/pch_gate.rs`, `zccache-fingerprint/src/pch_inputs` |
| mtime snapshot/replay (`zccache snapshot`/`replay`, #1595) | `crates/zccache-fingerprint/README.md` — `mtime_replay` module; CLI in `cli/commands/mtime.rs` |
| Owned test children and per-test termination (#1971) | `crates/zccache-test-support/src/README.md`, `ci/check_nextest_termination.py` |
| Ignored test CI selection (#2117) | [ignored-tests.md](ignored-tests.md) — inventory, scheduled coverage and manual diagnostics |
| Slow Bosn lane cache restores (setup-soldr under act) | [bosn-cache-restore.md](bosn-cache-restore.md) — measured breakdown; CPU-weight root cause |

## Where to document new features

Feature documentation belongs in the **subsystem doc that owns the feature**, not in a top-level monolith. This preserves progressive disclosure — the agent only loads what's relevant.

**Rules:**
1. **Write docs in the subsystem file.** A new daemon feature goes in [runtime.md](architecture/runtime.md), a new IPC message in [ipc.md](architecture/ipc.md), etc. Use the "Which doc to read" table above to find the right home.
2. **Add a breadcrumb in the parent index.** After adding content to a subsystem doc, add a one-line entry in [ARCHITECTURE.md](ARCHITECTURE.md) or the "Quick Reference" section so the agent can discover it from the hierarchy. The breadcrumb is a pointer, not a summary — keep it under 15 words.
3. **Cross-cutting features get a row in the table above.** If a feature spans multiple crates, add a row to "Which doc to read" pointing at the relevant docs so the agent knows where to look.
4. **Never duplicate content across docs.** If two docs need the same info, one doc owns it and the other links to it with a breadcrumb.

**Goal:** An agent starting from `CLAUDE.md` → `docs/CLAUDE.md` → subsystem doc can find any feature in at most 3 hops. Each hop adds detail; no hop requires reading unrelated content.

## Other docs

- **[DESIGN_DECISIONS.md](DESIGN_DECISIONS.md)** — 25 ADR-style decisions with rationale
- **[ROADMAP.md](ROADMAP.md)** — 7 implementation phases
- **[ARCHITECTURE.md](ARCHITECTURE.md)** — Index of all architecture documents
- **[rust-python-best-practices.md](rust-python-best-practices.md)** — CI + repo-hygiene decisions for the hybrid Rust/Python layout (#835)

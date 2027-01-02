# Dylint Libraries

Custom Rust lints used by this workspace.

- `ban_std_pathbuf`: bans `std::path::PathBuf`, including inferred and aliased values, outside `zccache-core/src/path.rs`.
- `ban_unrooted_tempdir`: bans tempdir/temp-file creation under `$TMPDIR` instead of `zccache_core::config::default_cache_dir()`.
- `ban_raw_subprocess_in_daemon`: bans raw subprocess spawns in daemon code paths.
- `ban_tmp_literal`: bans hardcoded `/tmp` path string literals — they only exist on POSIX (#828).
- `ban_legacy_artifact_path`: bans ad-hoc reconstruction of the flat-v1 `<key>_<index>` artifact filename convention outside the artifact-layout owner.
- `ban_normalized_path_deref_containment`: bans `std::path::Path` containment methods (`starts_with`, `strip_prefix`) resolved through `NormalizedPath`'s `Deref` autoderef instead of its inherent normalized methods.
- `ban_dashmap_guard_across_blocking`: bans holding a `DashMap::get` guard across awaits, filesystem/process work, or a mutation of the same map.
- `ban_discarded_write_result`: bans discarding the `Result` of a write-ish call (`let _ = …` / statement-position `.ok();`) in the daemon's persistence modules (#1163 / #1177).
- `ban_client_refusal_in_scan`: bans building `PchRefusal`/`PchRefusalReason`, `Response::Error` or `CompileExecResult::Error` inside internal compiler scan modules; scans fail open (#2027).
- `enforce_platform_boundary`: confines host-platform cfg/native APIs to approved product adapters over kernal-api, pre-expansion, with a ratcheting exact-occurrence baseline (#1365 / #1366).
- `ban_registered_env_read`: confines environment access to registered, auditable call sites.

- `ban_unbounded_sync`: requires bounded lock/wait facades and rejects data guards retained across await.
- `ban_raw_env_flag`: bans hand-rolled environment boolean parsing outside `env_policy.rs` (#1969).
- `ban_swallowed_child_stdio`: bans null sinks for child stdout and stderr; stdin closure stays valid (#1970).
- `ban_raw_network_access`: confines `reqwest`, `hyper` and `ureq` to the budgeted `zccache_download::http` boundary (#1968).
- `ban_resident_artifact_publication`: confines resident entries to the provisional owner (#1965).

- `ban_sweep_under_exclusion`: confines raw tree deletion to approved cleanup owners (#1964; guard lifetime enforcement is in progress).
- `ban_db_open_in_loop`: bans opening a `fjall::Database` / `FjallMetadataStore` / `rusqlite::Connection` inside a loop or iterator closure; open once and reuse (#2443).
- `ban_stringly_types`: bans strings for closed-set struct fields, target-triple checks and `std::env::consts` comparisons (#2561).

All nineteen libraries run under the `cargo-dylint` / `dylint-link` that the
installed Soldr ships, on the pinned `nightly-2026-11-13` toolchain (with
`dylint_linting` / `dylint_testing` `=6.8.0`). Soldr downloads the
published tools and driver. Each crate uses `dylint-link` to emit the
toolchain-suffixed library Dylint expects.

Run from the repository root:

```bash
env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS SOLDR_DYLINT_TOOLCHAIN=nightly-2026-11-13 soldr dylint prepare
./lint
```

Full `./lint` runs formatting, Clippy, workspace library/binary Dylint, and docs checks.
`./lint <file.rs>` checks formatting and Clippy for that file's crate, but not
Dylint; `./lint --fix` formats and runs Clippy, but does not run Dylint.

Late lints only see cfg-selected code, so a host-only pass misses the other
operating systems' modules (#1740). `./lint` and `./lint --dylint-only` (the
CI `Dylint` job) run the host pass, then a cross-target `cargo check` pass for
each other OS in `ci/lint.py` `DYLINT_OS_TARGETS` (Linux GNU x64, Windows MSVC
x64, macOS arm64); `soldr rustup target add` installs each target's std on the
pinned nightly. One triple per OS covers all eight published triples because
`ci/check_dylint_wiring.py` rejects first-party `cfg` gates on anything but
`unix`, `windows`, `target_family`, and those three `target_os` values.
`ci/dylint-target-fixture` proves each OS leg reports a planted finding.

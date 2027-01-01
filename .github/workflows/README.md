# CI/CD Workflows

GitHub Actions workflow definitions.

For new pull-request tests, add a job to `ci.yml` or a reusable workflow
invoked by `ci.yml`. Never add a new PR-triggered workflow/category for a
test. Keep docs-only checks reachable when editing CI path filters. Existing
standalone PR workflows are legacy until the consolidation tracked in #1639;
this rule applies to all new tests now.

- **ci.yml** - Runs the unified `lint` (`soldr lint`), MSRV, Dylint library tests, Linux tests, Python tests, Reflink e2e, and Miss overhead budget jobs on main, pull requests, and merge queue. It runs no macOS or Windows job: those run nightly (`ci-macos.yml`, `ci-windows.yml`, including the MSVC cl.exe cache job in `ci-check.yml`) and as `auto-release.yml` release gates. Its `ci-mode` job runs `ci-lint local-gate verify --trust`: a validly client-attested PR head skips `lint` (`skip_lint=true`), while unattested PRs run `lint` once on warm Dell runners via `actions/pool-select`; pushes to main always run every job.
- **python-tests.yml** - Runs the fast `ci/tests/` pytest suite (CI helper modules plus the doc-link, README-coverage, crate-map, documented-command, and toolchain-consistency guards), plus a Linux-native job that builds/stages all three PyO3 extensions and runs every source Python suite against an isolated pre-started zccache daemon. Separate from `ci.yml` because that workflow ignores `**/*.md`, which would skip the Markdown guards on docs-only PRs.
- **ci-check.yml** - Reusable check/test workflow used by the OS-specific CI workflows.
- **integration.yml** - Runs the normal Linux workspace integration suite and every ignored integration/stress test daily and on manual dispatch.
- **reflink-e2e.yml** - Reusable job called by `ci.yml`: `ZCCACHE_MODE` end to end on a btrfs loop mount (parent/child worktree hits per mode, extent sharing, cross-device fallback).
- **fs-matrix.yml** - Requires real ReFS/FAT, btrfs/ext4/vfat, and macOS fixtures on PRs; scheduled/manual runs also execute >4 GiB ReFS and btrfs COW acceptance.
- **benchmark-stats.yml** - Manual/scheduled zccache vs bare compiler vs sccache benchmark publisher for the README images and rendered stats page.
- **bench-action.yml** - Compares bare, sccache and zccache builds daily and on manual dispatch.
- **perf-guard.yml** - Daily and manually dispatched Rust, C, and C++ perf-regression guard that runs language jobs in parallel, fails below the zccache vs bare compiler or pinned-sccache speed floors, and uploads Markdown/JSON run artifacts.
- **broker-stress.yml** - Exercises concurrent soldr clients against the shared broker, requires the daemon path, and rejects broker-error and uncached-fallback telemetry.

Normal build/test workflows use `forge-ci/setup-soldr` for Rust build acceleration, excluding `auto-release.yml`. These setup-soldr steps enable strict zccache seeding so missing managed zccache releases fail immediately instead of falling back to `cargo install`, and they set `linker: fast` explicitly to keep the intended fast-linker behavior without warning noise. Jobs that run zccache self-tests stop the setup-soldr builder daemon before the test phase, run tests with a fresh `SOLDR_CACHE_DIR`, and request `SOLDR_CACHE_LIFECYCLE=command` for the isolated test cache when supported by soldr. Durable cache saves follow the #1677 budget rule (only a push to `main` saves on GitHub), except under nektos/act, where local bosn runs save fully so they stay warm; `SAVE_CACHE_POLICY` in `ci/check_cache_footprint.py` is the single definition and the guard enforces it.

Exceptions:

- **test-action.yml** exercises this repository's own zccache action and must keep using that action directly.
- **bench-action.yml** and **bench-fingerprint.yml** compare bare Cargo, sccache, and zccache behavior, so setup-soldr would invalidate the control rows.
- **perf-rust-cluster.yml** builds pinned benchmark binaries and cross-repo perf fixtures with explicit cache topology; it remains on its purpose-built cache stack.

## PR queue vs deferred lanes

Pull requests (and the merge queue) run only the Linux set: `CI`
(gated by the single required `CI summary` check), `Linux`, `Python Tests`,
plus path-filtered cheap checks. The expensive lanes, `macOS`, `Windows`,
`Integration`, `Wrapper end-to-end`, `Filesystem Matrix`, `Perf Guard`,
`Broker stress` and `test-action`, run on push to `main`, a nightly
`schedule` and `workflow_dispatch`, never on `pull_request`.

They stay off the queue on purpose: the `CI` merge_group run already peaks
near the ruleset's 60-minute `check_response_timeout`, and these lanes take
a median 10-21 minutes each (often waiting for hosted macOS/Windows runners).
So that a deterministic defect they catch does not redden main unseen, each
of them (plus `Coverage` and `bench-action`) ends with a `Main red notifier`
job (`ci/main_red_notify.py`): a failed code-gate job opens or updates a
`main-red: <workflow>` issue, and the next green main run closes it. Runner
queue observers and cache pre-prune failures are ops signals and open no
issue; cancelled jobs are not defects. Release, cache cleanup/budget and
benchmark-stats workflows are ops and carry no notifier.

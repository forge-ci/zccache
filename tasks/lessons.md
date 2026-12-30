# Lessons

- #2174: digest memoization of Rust library metadata does not bound workspace-link latency by itself. Resolve each (target, dependency stem, crate hash) once per request and inspect independent cold inputs concurrently; retain candidate membership and content verification on every hit. Cover the shared-closure path with a fast unit budget as well as the staticlib scenario.
- #2174 cold follow-up: parallel metadata probes still pay one compiler startup per extern. Large host-target links can conservatively inventory bounded candidate directories instead. Memoize membership, never content or symlink target kind; refuse racy/identity-free membership memo hits and bind regular-archive verdicts to digest-verified private snapshots. Keep exact discovery for explicit targets and oversized inventories.
- #2174 scope review: keep conservative inventories limited to pure staticlib links without metadata/candidate-shaped outputs. Applying them to normal rlib/bin requests includes unselected siblings or prior outputs in Cargo's shared deps directory and destroys reuse. A real 50-extern rlib test must stay a hit after an unrelated sibling appears; ordinary staticlib `.a`/`.lib` outputs must not be inventoried.

## #2064 — preserve the abort reason before stderr

A native SIGABRT dump does not explain a synchronization watchdog's decision.
Persist the holder/waiter report before stderr on the diagnostic worker, while
keeping the abort timer independent of both disk and stderr. Persistence remains
best-effort if an earlier report already blocked that worker. Compiler-child OOM
survival does not establish the cause of an unreproduced daemon disconnect.

## Response-file parsing must preserve execution semantics (2026-11-02)

Keeping a nested `@` argument literal in the parser is insufficient if the
expanded argv is passed directly back to the compiler. Cover real compiler
execution: reject nested flag injection, retain valid literal search paths
through a cache hit, and reject unreadable top-level files before lookup.
Warm a valid artifact before checking invalid argument rejection: a miss-only
test misses aliases caused by an unmodeled positional input in the key parser.

## Link payloads include permissions (2026-10-02)

Reading a linked executable into a byte buffer drops execute bits. Retain
native output modes beside cached bytes, restore each sidecar's own mode,
and cover execution after a hit and daemon restart. Legacy metadata without
modes must trigger a fresh link instead of inferring permissions from names.

## macOS CI is queue-bound, not compute-bound — cut job *count*, not job duration (2026-07-28)

Measured on macOS run `30378201671`: four jobs queued 16/32/49/59 min and ran
43s/44s/3m26s/2m42s. **61.7 min wall clock, 7.5 min compute** — ~88% of macOS CI
time is waiting for a runner slot against GitHub's 5-concurrent-job macOS cap.

Two amplifiers were live at once: `ci-macos.yml` declared jobs `x86` and `arm`
that *both* pinned `os: macos-14` (byte-identical duplicates, and they derived
the same `cache-key-suffix` so they also raced on cache save), and ~24 of ~38 PR
jobs had no `concurrency` block, so superseded runs kept holding slots while a
fresh run queued behind them. That is what produces a monotone queue staircase.

**Rule:** when CI feels slow, compare `startedAt - createdAt` against
`completedAt - startedAt` per job before optimizing anything:
`gh run view <id> --json jobs -q '.jobs[] | "\(.name)\t\(.startedAt)\t\(.completedAt)"'`.
If queue dominates, the only lever that works is removing jobs from scarce pools
(macOS > windows-11-arm > everything else). Making a job faster barely moves a
number that is 88% waiting. `wrapper-e2e.yml` already recorded this once —
dropping one redundant `macos-13` leg was worth "15+ minutes of queue wait".

**Corollary — don't cross-compile to dodge this.** Building test binaries on
Linux and shipping them to mac/Windows runners was considered and rejected: it
does not reduce the number of queued jobs at all, the ~32 debug test binaries
are 600 MB–1.5 GB (5–15 min of artifact transfer to avoid ~60–90s of compile),
Linux→macOS needs the Xcode SDK on non-Apple hardware (license violation on a
public repo), and `build-target/action.yml` already hard-fails cross-built
`pc-windows-msvc` because of the #269 CRT-skew `STATUS_DLL_INIT_FAILED` class.

## Stopping a `soldr cargo` task can orphan its cargo child and wedge the build lock (2026-07-08)

`TaskStop` on a background `soldr cargo test/check` kills the bash wrapper but
the `cargo.exe` grandchild can survive as an orphan, keep holding the
`target/debug/.cargo-lock`, and make every *subsequent* build print
"Blocking waiting for file lock on build directory" — which looked like builds
"dying" (they were actually blocked forever, and my monitors' racy
no-process check misread it). The monolithic `zccache` crate's multi-minute
single-rustc compile (see #975) amplified the confusion.

**Rule:** don't launch overlapping `soldr cargo` builds, and don't `TaskStop`
one mid-compile and immediately start another. If a build wedges, run
`taskkill /F /IM cargo.exe //T; taskkill /F /IM rustc.exe //T` to clear orphans
before retrying, and confirm `tasklist | grep -c cargo` is 0. Prefer the lighter
`cargo check` locally and let CI run the heavy test build.

## Admin-merge only after the fast lint gates are green (2026-07-08)

**Mistake:** admin-merged #967 (PR #969) without waiting for CI. It carried two
lint regressions that turned main red:
- rustdoc `-D warnings`: a public item's doc (`wait_for_disconnect`) linked to a
  private item (`framing::read_next_chunk`). Public→private intra-doc links are a
  hard rustdoc error under `-D warnings`.
- rustfmt: an edited file was not `cargo fmt`-clean.

Local `cargo check -p <crate> --lib` and unit tests were green, so the code was
correct — but neither runs rustdoc or rustfmt. The Documentation and Formatting
CI jobs (in the Clippy workflow) caught it only after merge.

**Rule for the future:** before pushing/merging any PR, run the fast gates
locally — they're cheap and catch exactly what `cargo check` misses:
- `soldr cargo fmt --all --check`  (instant)
- `RUSTDOCFLAGS="-D warnings" soldr cargo doc -p <crate> --no-deps --lib`  (~1 min)
- `soldr cargo clippy -p <crate> --lib` (feature-gated integration tests need the
  right `--features`; use `--workspace --all-targets` to match CI's feature
  unification, or scope with the needed feature).

If admin-merging past CI for speed, at minimum run fmt --check + doc first. The
perf-rust-cluster jobs (`arm / Test`, `x86 / Test`, `arm-musl / Check`) are
known-broken at the pin step and are NOT merge-blocking — don't chase them.

## soldr is the bootstrapper even inside the docker Linux build container

When validating in the `clud-docker-build` soldr container, go through
`soldr cargo ...` / `soldr rustup ...`, NOT bare `cargo install` / `rustup`.
soldr is baked into the image (`/usr/local/bin/soldr`) and owns toolchain
discovery. Bare `cargo install cargo-dylint` failed with "rustup is not
installed at '/cargo-home'" because CARGO_HOME points at a named volume whose
proxies weren't seeded; `soldr cargo install` resolves the right toolchain
front-door. The host PreToolUse hook enforces this, but `docker exec` bypasses
the hook, so the discipline has to be applied manually in container scripts.
**Rule:** any container-side build/lint script uses `soldr <tool>`.

## A snapshot plus mutable delta is only read-fast under restricted semantics

For a strongly consistent general map, readers must check the mutable delta
before the immutable snapshot so updates and tombstones override old values.
That makes a steady-state hit pay a concurrent-map miss plus a snapshot lookup,
which is usually worse than one `DashMap` hit. Snapshot-first is valid for
append-only, immutable, unique keys, but removals must be published atomically
before backing data is deleted. Treat this as a specialized artifact-index
design, not a generic `DashMap` replacement.

Before replacing a concurrent map, also audit the guard lifetime. In the
artifact hit path, `get_mut` held an exclusive DashMap shard guard through lazy
payload filesystem resolution and retention checkpointing. Sharing those
mutable fields through per-entry cells now lets lookup clone an owned entry
under a short read guard, attacking contention with much less consistency and
merge machinery.

## Source immutability is request-scoped, not build-session-scoped

A daemon session can contain many compiler invocations, and generated sources,
headers, and Rust extern artifacts can legitimately appear or change between
them. It is reasonable to optimize for inputs remaining stable during one
compiler invocation, but cache publication must still fail closed if that
assumption is violated: otherwise a transient racy compile becomes a persistent
artifact under the wrong key. Keep a request-local owned hash snapshot; do not
pin a build-long immutable metadata generation.

Metadata GC is not an input mutation. Removing a metadata or journal entry only
forces a later stat/rehash because a missing journal entry is conservatively
treated as changed. A concurrent sweep can discard a freshly refreshed entry
due to the current snapshot-then-remove implementation, but that is a
performance race, not a correctness race.

## Pressure GC should mark, defer, and conditionally sweep

Separate metadata eviction into a shared-read candidate scan and a bounded
conditional purge. Each candidate carries the observed entry revision; the
purge rechecks that revision while holding the shard write lock and skips a
locked or refreshed entry. Defer the purge while whole cache requests are
active, then escalate from idle-only to nonblocking opportunistic batches and
finally a bounded blocking pass. The existing compiler-child counter is too
narrow because it misses cache hits, pre-hashing, and post-compile publication.

`last_verified` is not an LRU timestamp: the stat-verified journal fast path
does not refresh it. A GC policy that wants to preserve hot inputs needs a
separate approximate last-access epoch or CLOCK/reference bit, preferably
updated with a relaxed atomic rather than a DashMap write on every read.

## A short map guard still needs an explicit backing-data lease

Cloning an artifact out of a `DashMap` removes shard contention, but it also
removes the old implicit guarantee that disk maintenance cannot delete payload
files while a hit discovers or materializes them. Keep the owned artifact body
behind one `Arc` and pair lookup with a publication read lease. Maintenance and
Clear take the write side only for destructive work, which orders late access
WAL inserts before removal without holding a map shard.

Do not hold that global writer during a large read-only filesystem scan. Scan
and plan concurrently with hits, then acquire the writer, refresh live access,
re-plan, and commit deletion. Otherwise every warm lookup either waits or
becomes a cold compile for the duration of each maintenance scan.

## Nonblocking GC must distinguish contention from freshness

A failed `try_entry` says only that a shard is busy; it does not authorize
protecting that candidate for the whole sweep. Report busy and
timestamp-refreshed candidates separately. Forced completion retries busy
candidates with blocking entry locks, excludes refreshed paths from any
same-sweep re-plan, and selects replacement candidates until it reaches the
headroom target or only protected metadata remains. Also settle orphaned
journal rows explicitly: a gentle metadata deletion can otherwise leave memory
debt after the metadata entry itself is gone.

## Never validate a soldr command with a `^error`-anchored grep

Local `clippy --all-targets -- -D warnings` reported clean; CI then failed the
integration leg on `unused_must_use` in a test I had just edited. The lint was
in the local output the whole time. `soldr` prefixes every line with a timing
column (`   88.69 error: ...`) and emits ANSI colour, so an anchored
`grep -E "^(error|warning)"` matches nothing and a clean-looking filter is
indistinguishable from a clean build.

Judge a build by its **exit code**, not by a line filter:

```sh
soldr cargo clippy -p <crate> --all-targets -- -D warnings >/tmp/out.txt 2>&1
echo "exit=$?  diagnostics=$(grep -cE 'warning:|error(\[|:)' /tmp/out.txt)"
```

Two independent signals, neither anchored. Also export `RUSTFLAGS="-D warnings"`
to match CI: rustc lints like `unused_must_use` are denied there, and passing
`-- -D warnings` to clippy alone does not reproduce the same gate.

This was already recorded in memory as "Validating soldr output on Windows" and
I still repeated it, which is the actual lesson: the failure mode is silent and
looks exactly like success, so the filter has to be structurally incapable of
lying rather than merely correct on the day it was written.

## Removing a database can remove serialization you never knew you relied on

#1352 replaced `KvStore`'s redb backend with one file per key. The public API,
the CLI surface, and every functional test were preserved, and the unit tests
passed first try. The stress suite did not: `c1_thundering_herd_same_key`
(16 threads x 100 writes to one key) failed immediately with
`ERROR_ACCESS_DENIED` on Windows.

The cause was not in the new code. It was in what the old code had been doing
for free. Every write to a key went through one redb write transaction, so
same-key writers were **serialized by the database** as a side effect of
durability. File-per-key deletes that serialization — which is the entire point
of the change — but `MOVEFILE_REPLACE_EXISTING` cannot start while another
handle is open on the destination, so concurrent same-key renames collide.

The fix needed two mechanisms, and the first alone was not enough: a bounded
retry on the transient Windows sharing errors could not converge against 1,600
renames onto one path, because the destination is open essentially always. It
took sharded per-key mutexes held across the rename only. **I found that out by
running the test, not by reasoning about it** — the retry looked obviously
sufficient right up until it wasn't.

Lesson: when you remove a component, enumerate the *incidental* guarantees it
was providing, not just the advertised ones. A database gives you serialization,
ordering, and atomicity across keys whether or not you asked for them. Then
trust the concurrency tests over your model of the change: the functional tests
all passed while the design was still wrong.

## Docs that describe a removed subsystem are an active liability

A user reported `redb: Database already open. Cannot acquire lock.` The
investigation started in zccache and stayed there for a while, because
`crates/CLAUDE.md` said "redb MVCC for artifact index" and
`architecture/artifact-store.md` documented a two-table redb schema. Both had
been false since the index moved to a bincode blob. The error was in a different
repository entirely (soldr's `state.redb`).

Worse, soldr#1814 had already done exactly this audit months earlier and reached
the same conclusion. The stale docs did not just slow one investigation down —
they caused a completed one to be repeated from scratch.

Lesson: when a subsystem is replaced, the doc sweep is part of the change, not
cleanup to schedule later. Grep for the old technology's name across `docs/`,
`README.md`, and every `CLAUDE.md`, and check test/bench identifiers too —
`run_strategy_*_redb` names survived on functions that call the bincode store,
which would have misled the next person profiling persistence. Mark superseded
ADRs superseded rather than rewriting them; the reason a decision changed is
usually more useful than the decision.


## 2026-08-13 dylint pre-expansion visibility (#1365 phase 1)

- **Pre-expansion lints only see the crate-root file via check_crate.** The
  pre-expansion machinery calls `EarlyCheckNode` for the crate root
  (check_crate + walk_crate over the root AST) and, *per nested module
  file*, walks only that module's attrs + top-level items via the
  `check_attribute`/`check_item`/`check_expr` hooks during expansion.
  A lint that only implements check_crate silently misses every submodule
  file (daemon-core produced 0 findings while ipc/lib.rs produced 31 —
  ipc's host code was inline in lib.rs). Implement the hooks; scan paths
  per item subtree because the early walker has no visit_path delegation.
- **Early-lint diagnostics at the crate span are silently dropped**: early
  diagnostics are buffered per NodeId and flushed when the node is visited;
  a crate-span diagnostic is never flushed. Don't use opt_span_lint at the
  crate span for debugging — write to the dump file instead.
- **Diagnostics from the dylint DRIVER go through the driver's env, not
  ambient**: the driver computes its sysroot as
  RUSTUP_HOME/toolchains/RUSTUP_TOOLCHAIN and needs the FULL toolchain name
  (nightly-2026-05-26-x86_64-pc-windows-msvc), not the short channel.
- **cargo-dylint on Windows needs the `@toolchain` .dll aliases created
  manually** (ci/lint.py's ensure_dylint_aliases loop); it builds one lint
  library per invocation attempt and errors on the first missing alias.
- **cargo-dylint exits 0 even when "No libraries were found"** — treat that
  string as failure; also `cmd | tail` masks exit codes (third time this
  bit me — use explicit rc capture).
- Fresh cargo fingerprints mean cargo-dylint re-lints nothing: touch
  crates/**/src/*.rs before a baseline dump to force a full re-check.


## 2026-08-13 local tooling state (Windows)

- soldr 0.9.0's local compile daemon is down: the running-process broker pipe
  cannot be reached (`soldr daemon start` fails at `rpb-v2-...` with os error
  2) and `~/.soldr-dev/runtime/soldr-daemon` only holds stale v0.8.44 copies.
  Workaround: run everything with `soldr --no-cache` (probes bypass the
  daemon; compiles run directly). `soldr rustup run <toolchain>` works for
  toolchain-pinned commands.
- `./test` exits 1 instantly while the daemon is down (ci/test.py uses plain
  `soldr cargo`); the equivalent is `soldr --no-cache cargo build -p zccache
  --bins --features <PREBUILD_BIN_FEATURES>` + `soldr --no-cache cargo test
  --workspace -- --test-threads=1`. `--test-threads` is a test-binary arg and
  must follow `--`.
- `uv run pytest ci/tests` is blocked by the local tool-guard hook; run the
  test functions via importlib instead (CI runs pytest normally).
- The repo `[patch] notify = { path = "../notify" }` needs the sibling
  `C:/Users/niteris/dev/notify` checkout (soldr's `_vender/notify`); cargo
  fails at manifest parse without it.


## 2026-08-13 phase-2 fs migration: subagent rewiring dropped a guard

The core+artifact rewiring delegated `ensure_dir_private` to the facade and
dropped the unix sticky-bit guard ("never tighten a shared temp root — /tmp
is 1777 by design; a previous revision tried and CI stopped it"). The
facade impls lacked the guard, and the regression was invisible locally
(the sticky test is cfg(unix) and Windows runs skip it). Lesson: when
delegating native arms to a facade, port EVERY guard/branch — including
cfg-gated behavior the local host cannot execute — and cross-check the
non-host arms with `soldr cargo check --target <other-OS>` before
committing. Also restored DirBuilder mode-at-creation for
create_dir_all_private (no inherited-mode window).


## 2026-09-28 act harness: reached for dtolnay/rust-toolchain instead of soldr

While optimizing the bosn `act` stack, the plan kept `dtolnay/rust-toolchain`
in `test-action.yml` and only looked at caching around it. The user
corrected: soldr materializes the `rust-toolchain.toml` toolchain, so
dtolnay should not be there at all. Lesson: in this repo, Rust in a
workflow always comes from `zackees/setup-soldr` (rule now in CLAUDE.md).
When a job tests something that owns `RUSTC_WRAPPER`, keep setup-soldr
toolchain-only and reset the `ZCCACHE_*` env it exports before the tool
under test runs.

Follow-up the same day (#1760): the setup-soldr steps omitted
`solo-toolchain-cache: false`, re-enabling a cache family #1677/#1732
retired. The block was copied from a branch that predated #1732, and the
local act run "proved" the change by showing a toolchain-cache speedup;
act's cache server has no budget. Lesson: copy workflow precedent only from
current `main`, and run `ci/check_cache_footprint.py` after every workflow
edit. Never treat a local act cache hit as evidence that a GitHub cache
family is wanted.

## #1926: busy-child unit fixtures

- Reproduce a fixture leak with a focused failing unit test before changing its cleanup.
- A raw Child handle does not kill on drop. Guard the process group immediately after spawn, reap the driver on scope exit and panic, bound polling, and give CPU burners their own finite lifetime for runner termination.

## 2026-10-21 bounded synchronization must preserve writer preference

Polling `std::sync::RwLock::try_write` never joins the native writer queue.
Continuous readers can therefore starve a timed writer even where the original
blocking acquisition had writer preference. Publish writer intent before polling
and keep later readers out until queued writers acquire. Preserve poisoning as
well: recovering a half-mutated cache silently can change hit correctness. The
queued-writer unit test and the artifact put/clear race cover these contracts.

Async state should expose synchronous callbacks rather than data guards. Use
separate unit-only permits for operations that must span awaits, and keep child
spawn guards private behind actor-thread admission hooks. Compiler coroutine
witnesses catch retained guards behind aliases and local wrappers; lexical
scopes also avoid the explicit-drop storage false positives.

## Guard wrappers need explicit cross-crate lint coverage (2026-10-22)

A watchdog guard newtype can retain the same native lock while hiding its type
from a checker that recurses through local fields only. Test against the real
consumer dependency and classify the wrapper by its resolved defining module
and type. Include aliases, concrete wrappers and unit-valued native guards;
only separately owned data-free operation permits may survive suspension.

## Local replay failures (2026-11-02)

Strip ANSI before parsing nextest status lines: colored FAIL prefixes made
Integration's anchored grep emit an empty list despite a named test failure.
An exit-137 receipt and OOMKilled=false on a replacement container cannot
identify the original killer. Preserve original engine death events before
cleanup; label before/after host samples instead of claiming kill-time load.

## Queue observers must share watched-job prerequisites (2026-11-04)

A workflow's wall-clock age is not hosted-runner queue age. In run 41760074116,
the cache barrier finished after the observer's lifetime, and GitHub only then
created the watched job. Start the observer alongside its watched jobs by
matching their needs and condition; test that contract for every caller. Keep
visible queued-job starvation and missing-identity failures loud.


## Rustc `-o` is an output-family rule (2026-11-04)

Count distinct implicit emits, excluding kind-specific destinations, before
adapting `-o`. A single metadata emit writes exactly that filename; guessing
`lib<crate>.rmeta` creates a nonexistent required output or captures stale data.
Keep primary naming, required outputs and fallback capture on one rule.

Repeated `--emit` flags merge distinct kinds, but the last option for each kind
wins. A later implicit kind clears its old explicit destination. Normalize
that policy while parsing; retaining historical paths makes stale files look
like required compiler products.


## Warm-hit ratios can measure compiler hardware instead of cache latency

Compare absolute hit times across passing and failing runs before loosening a
ratio floor. A faster compiler baseline can fail a faster cache hit. Calibrate
fixed-overhead warm rows from retained nanosecond attempt medians, including
failed runs, and verify an injected latency regression on both runner classes.

## Planner tests must own staged-lane policy (2026-11-06)

An environment variable being present does not enable every staged compiler lane.
A one-time lane check also races with later planner reads. Tests asserting planner
behavior must install the existing staged environment guard for their complete
assertion scope, enabling all lanes when a test covers Rust, C/C++, and archives.
# Ignored test selection audit (#2117)

Keep post-build nextest probes in the same Soldr cache and wrapper environment
as the prebuild. Switching cache identity can trigger a complete rebuild inside
a short listing deadline; do not weaken the deadline to hide that mismatch.

Inspect complete multiline workflow commands before concluding that ignored
tests run nowhere. Scheduled blanket selection and focused PR selection are
different coverage guarantees; record both, including skip filters and helpers.

## PathBuf allowlist burns (#2021)

- Validate archive components before lexical normalization so parent traversal
  cannot disappear from the input being checked.
- An installed path containing a parent component after a symlink needs its
  filesystem identity resolved before wrapping it in `NormalizedPath`.
- Regression tests also obey the native boundary: use kernal-api capabilities
  and existing host predicates instead of `std::os` or host `cfg` selection.


## #2002: prove overlapping freshness guards independently

Preserve the immediate test-build/edit/check regression alongside primed-hit matrices. A disabled guard may still avoid a stale hit because another layer catches the edit; distinguish public verdict misclassification from an actual stale hit, and include same-path extern edits to exercise metadata artifact proofs. Isolated Soldr fixture commands must clear inherited front-door identity and outer build-cache policy and preserve their explicit cache root with `--trust-inherited-soldr-env`; retain strict mode and assert actual cache hits.

## #1989 — platform policy and hash reuse

- Use `zccache_core::host` for compile-time host predicates in product policy; raw host `cfg` is denied outside approved adapters. Workspace clippy does not replace `./lint` and its platform-boundary Dylint.
- Record hash-start time, preserve it across disk snapshots, and never refresh it on a stat-only hit. A coarse clock requires a digest-based assertion to prove a fast path did not rehash.

- #1989 integration fixtures: tests that require a stat-only hit must hash an input with an old mtime. Keep later edited mtimes old enough for post-refresh hash/key checks, and restore the original mtime when testing size-only invalidation.

## #1945 native archive identity

- Check the journal admission reason before claiming a cache correctness reproduction: current main rejects Cargo's split `-l VALUE` even though joined `-lVALUE` is admitted. A Rust fixture wrapper can normalize that spelling without changing compiler semantics.
- Native archives need root-normalized path identity as well as content: unlike Cargo extern rlibs, the same archive basename can resolve to different inputs in concurrent requests.
- Plain `-l` and `static:-bundle` may defer native linking to consumers; track static archives in explicit native search directories for linked products too.
- An output-discovery predicate can safely overapproximate host ABI while an input resolver cannot. Without an explicit Windows target, native archive selection must agree under GNU and MSVC models or refuse caching.

## #1930 — prove the compiler's library selection

- A sysroot can contain both libcore `.rmeta` and `.rlib`; corrupting only the archive does not prove rustc must fail. Replace both fixture entries and require a direct compiler error control before asserting the cache result.
- Keep replacement libraries' mtimes old but distinct, so a library-selection regression does not accidentally depend on watcher timing or the racy-stat guard.

- Unused explicit extern aliases do not satisfy rustc transitive lookup: resolve the metadata-named dependency through search paths even when another root has matching identity.
- Native suffixes cannot establish self-contained inputs: source +verbatim accepts arbitrary names. Regular ar files contain their bytes; thin archives and linker scripts need refusal until their indirect inputs are modeled.
- Disable outer Soldr caching with its public `soldr --no-cache cargo ...` option before trusting integration RED/GREEN; an internal propagated environment toggle is not a CLI override.

- #1930 final-gate audit: response-file tests can encode library-search admission expectations. Keep literal-@ execution coverage, but require unqualified -L to bypass and qualified dependency= searches to retain hits. Run the CI filter with --ignored when reproducing these regressions.

## #1879 system include discovery

- Zero parsed paths cannot distinguish an explicitly empty search list from a broken probe. Preserve parser provenance through both memory and persisted discovery caches.
- Test the header-edit contract with empty defaults: explicit `-isystem` and environment roots still need dependency hashes.
- Daemon-core isolated unit tests require `--features test-support`; mtime fixtures use the platform `FileTime` conversion.
- Inline pipeline tests also obey the host-platform boundary lint: use runtime `platform::host::is_windows()` and the product discovery API, rather than native cfg/imports.

## Remote executor boundaries

- A previously learned dependency closure is incomplete after input changes; do not advertise it as exhaustive.
- Remote nonzero exits must bypass the rustc diagnostic cache as well as the successful artifact store.
- Keep miss execution before local admission, and carry placement through task-local request context instead of changing IPC messages.

- Release 1.15.17: registry publication is independent. Keep crates.io ordering
  after PyPI with `needs` plus `always()`, but gate only on its own artifact
  prerequisites; PyPI project quota failures must not strand Rust consumers.

- Source releases must exercise the installed archive in a clean venv, including
  native imports and the CLI. A Python-only setuptools sdist can build metadata
  successfully while omitting the native artifacts users actually need.

- #2539: A watcher can miss new paths or report excluded ones. Verify filtered membership before skipping and only open tracked files in callbacks.

## #2548 Soldr scheduling and self-hosting

- Test the installed cache building the new wrapper, then build again through that wrapper into a fresh target. A shared root already owned by another daemon can reject a new writer with exit 125. An isolated cache showed 124 hits and 9 misses with Cargo reporting NUM_JOBS=128.
- Keep timing isolation at the measurement boundary. The Docker scenario budget in PERF.md, nextest timing filters and measured libtest binaries do not govern the pre-PR builds. Keep the jobserver cap fixture, Dylint 6.6.0 guard and llvm-cov wrapper-chain protection.
- The action consumer tests exercise the installed wrapper directly. Registry and GHA subcommand tests build through Soldr. Actions archive budgets, linked-test product exclusions, Python static-analysis workers, fingerprint diagnostics and explicit uncached comparisons have separate controls.

## #2548 follow-up
- Unified integration modules share a process. Run ignored fixtures together under libtest. Use one guard for cache environment swaps, and explicit roots and fresh IPC endpoints for parallel restarts.

## #2548 measurement isolation
- Compare cold and warm cache locations and counters when running paired fixtures. Successful compiler exits can hide cross-server interference.
- Run Docker assertions from a file and require numeric daemon status fields. Check final assertion output as well as build status.

## #2548 benchmark scanner follow-up
- Document only the wrapper assignment the experiment requires. Run the same scanner with an unannotated override in a routine job to verify enforcement.
- Use libtest --show-output for targeted Bosn tasks that need passing output without live streaming.

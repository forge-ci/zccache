# Concurrency, Correctness & Crash Recovery

Runtime behavior of the daemon: task topology, synchronization, correctness guarantees, failure modes, and crash recovery.

For component details see [overview.md](overview.md). For platform differences see [portability.md](portability.md).

---

## Concurrency Model

### Task Topology

```
Main thread:       daemon startup, signal handling
Tokio runtime:     multi-threaded (default thread count)
  Task per IPC connection:
    - reads request
    - computes cache key (may stat/hash files)
    - looks up artifact store
    - on miss: spawns compiler, stores result
    - sends response
  Background disk maintenance task (startup + 5-minute pressure checks)
    - every pass: reaps sessions whose client died and `ended_sessions`
      tombstones past their TTL (`sessions_reaped` when it reclaims anything)
    - full passes only: sweeps `tmp/depfiles/<pid>-<instance>/` belonging to
      dead daemon instances (`stale_depfile_dirs_swept`). Standalone mode also
      sweeps once at startup; the periodic pass is what bounds growth *within*
      one daemon lifetime and is the only sweep an embedded host ever gets.
  Watcher event processing task

Dedicated OS thread:  file watcher (notify)
Dedicated OS thread:  event log writer (daemon.log)
Dedicated OS thread:  compile journal writer (compile_journal.jsonl + per-session journals)
```

For the on-disk record shape and the closed `miss_reason` enum, see
[journal-schema.md](../journal-schema.md).

### Synchronization Points

| Resource | Mechanism | Contention |
|---|---|---|
| Metadata cache | DashMap (sharded concurrent map) | Low — per-shard locks, short critical sections |
| Artifact store on disk | Atomic rename, no locks | None — each artifact has unique path |
| Artifact index | DashMap (sharded concurrent map); disk I/O only in the background WAL writer's `flush()` | Low — per-shard locks, no fsync on the mutation path |
| File watcher event channel | tokio mpsc (bounded, 4096) | Low — single producer, single consumer |
| Event log channel | tokio mpsc (unbounded) | None — lock-free send, single consumer thread |
| Compile journal channel | tokio mpsc (unbounded) | None — lock-free send, single consumer thread (writes global + per-session files) |

### Lock Ordering

Data access and operation admission have separate synchronization boundaries:
- DashMap lookups are point operations. The shard lock is released before any I/O.
- The index writer's `flush()` does not hold DashMap shard locks across disk I/O.
- The watcher thread never acquires DashMap locks directly; it sends events through a channel.

Data guards must leave scope before asynchronous work. Publication, maintenance,
and compile-admission permits can intentionally span awaits; their acquisition
order still requires review.

---

## Bounded synchronization and async state

`zccache_core::sync::State<T>` owns mutable data shared by async tasks. Its
`with_for(Duration, callback)` and `try_with_for(Duration, callback)` methods
invoke a synchronous callback after bounded acquisition. The callback cannot
await, return a borrowed guard, or return a future borrowing the state. Runtime
doctor warnings, watcher registration, include caches, task slots, and download
status use this boundary. Blocking loaders use `with_blocking_for`.

`sync::Gate` serializes complete operations; its opaque permit retains the
`Arc<Gate>` identity so weak per-key pools cannot replace a gate in use.
A separate data-free gate coalesces initial staged-store lease acquisition
without holding the weak-slot state mutex over filesystem waits.

`sync::Barrier` supplies shared and exclusive publication/admission permits.
These types contain no caller data.
Their acquisition APIs require a `Duration`. Single-flight compiler/include
probes, linker output exclusion, and disk maintenance use gates. Publication and
resource admission use barriers. Cancellation of an acquisition drops its queue
position. Shutdown rejects new publication before and after acquiring a permit.

`blocking_sync::{Mutex, RwLock}` supplies synchronous locks with mandatory
acquisition budgets. Poisoning remains visible to existing callers. The timed
reader/writer adapter preserves writer preference: polling `try_write` alone
would allow an arriving stream of readers to starve a writer. Default budgets
are 15 seconds for state and 30 minutes for queued operations. Recoverable state
and gate APIs return `LockTimeout`; essential acquisition expiry logs the caller
and aborts the service so its supervisor can restart it. This is a deliberate
failure mode, replacing a silent, unbounded stall.

The private `sync_watchdog` owner registers waiters and short critical-section
holders with RAII tickets. `State` callbacks and native guards have a 15-second
hold budget, independent of their acquisition argument. A dedicated OS thread
checks every 100 milliseconds, so a blocked async executor cannot suppress the
check. An overdue holder or waiter queues every registered holder/waiter site,
owner identity, thread and nanosecond timing once, and the process keeps
running. A hold overrun is a diagnostic, never a termination: the observed
overruns are holders blocked in kernel filesystem waits (a btrfs log commit
during a host I/O stall), which an abort cannot interrupt, and the resulting
core dump only adds I/O to the stalled disk and discards warm daemon state.
A queue behind legitimate work is likewise not a broken holder.
Acquisition expiry retains its existing recoverable or essential failure
contract. Essential expiry also dumps the registry. Direct stderr writes bypass
libtest print capture. A separate process-lifetime writer and a one-entry queue
keep blocked stderr or logging locks off the monitor/termination path. Reports
are best effort when that bounded sink is unavailable; termination still runs.
No tracing callback runs before an essential-acquisition abort. Formatting runs outside the registry lock.
Cancellation, normal guard release, recovered poison and panic unwinding remove
their tickets. Failure to start the watchdog aborts rather than silently disabling it.

Spawn admission uses the same native owner: shared holds cover spawn only and
have the 15-second limit; exclusive materialization includes copying and
publication and gets 120 seconds. Both admission entrypoints use the operation
acquisition budget so legitimate copies and queues can outlive 15 seconds.
Native owners can select explicit justified
hold budgets at construction; changing an acquisition budget never changes a
hold budget. `Gate`/`Barrier` operation permits have no protected data and are
excluded from the short-holder watchdog. In particular, depgraph disk persistence
uses a gate with the operation acquisition budget rather than a short unit mutex.
Operation liveness and cancellation remain responsibilities of their owners.

`zccache_core::wait` owns bounded channel sends/receives, thread joins, child waits,
captured probes, file locks, and synchronous runtime bridges. Budgets are required
arguments. Child/probe containment and captured-output readers stay with
kernal-api. File-lock contention during eviction defers maintenance after two
seconds; Clear and ordinary store-lock operations have a 30-second budget.

CI runs `ci/lint.py --dylint-only --pass combined`: Clippy and every Dylint
library in one compiler run per OS, where any warning fails. The older
`--pass product` still lints the shipped features alone. Findings from that pass are capped to warnings so no crate hides its dependents, then
ratcheted against `ci/dylint_feature_baseline.txt`, a shrinking allowlist (#1967).
`ci/check_dylint_wiring.py` rejects a feature that is neither linted nor excluded.

`dylints/ban_unbounded_sync` registers two deny lints:

- `ban_unbounded_sync` resolves APIs by DefId, rejecting raw std, Tokio,
  kernal-api, and parking_lot lock access, raw blocking waits, and direct
  blocking-lock acquisition in async bodies outside the adapter owners.
- `ban_guard_across_await` inspects compiler coroutine witnesses for data guards,
  including aliases, function-returned guards, and guards in generic containers.
  It covers DashMap guards, native watchdog guard wrappers, and mutex/reader-writer guards. Lexical scopes
  release guards before suspension; explicit `drop` alone can leave storage in
  the coroutine witness and is therefore insufficient for this rule.

Only core's synchronization/wait adapters and its private watchdog bookkeeping
may use raw primitives. Test harnesses
are exempt; each production crate is also linted without the test harness.
Existing Dylint wiring runs the library on Linux, Windows and macOS selections.
The facade compile-fail doctests and the lint's UI fixtures prove rejected shapes.
Run the runtime regressions with `bosn run --task bounded-sync-test`.
Watchdog regressions use `bosn run --task lock-watchdog-test` and
`bosn run --task spawn-watchdog-test`; the latter exercises the actual
120-second materialization hold limit in an isolated child process.

These boundaries prevent data guards from spanning awaits and require budgets
for the covered lock/wait APIs. The holder watchdog reports observed overruns; it does not terminate the process, cancel arbitrary callbacks in place, guarantee a
hard real-time deadline, interrupt an uninterruptible kernel syscall, or establish
a global order between operation permits.

Materialization payloads borrow an owned cached-record clone, never a DashMap
shard. Rust requires that record to outlive both payload access and native lease
destruction; private staging cleanup therefore belongs to the record owner.
Compile hits separate publication ownership from that record, release publication
before output copying, and retain the record through delivery. Durable generation
paths additionally keep their shared native store lease until delivery finishes.
Compiler contract fixtures exercise early owner drops and correct release order;
isolated runtime regressions cover retained readers, replacement, Clear and eviction.

Direct-exec persistence transfers publication to its owned task before scheduling
displaced-record destruction on the blocking lane. Persistence admission has a
mandatory duration budget. Expiry releases publication while capacity remains
unavailable; private cleanup proceeds independently of the async caller.
Each of these jobs retains a `CacheRootWriterLease`. Server release closes new
root leases, and outstanding jobs retain the native writer claim through actual
completion. The lease carries filesystem ownership across waits and cleanup;
its destruction releases the claim without recursively dropping cache state.
The wait budget does not interrupt an individual filesystem syscall.

Clear and disk-maintenance sweep workers also retain their own root lease,
independent of the request future and `Arc<SharedState>`. Explicit daemon release
cannot admit another native writer while these workers are paused in cleanup.
Maintenance separately retains a completion lease through its full-pass marker.
Clear submits its lease through `SharedState::launch_blocking_with_root`. The
wrapper retains ownership through its tracked activity's final state destruction,
including private-plan cleanup after the callback returns or unwinds. Keeping the
lease only inside the callback is insufficient. Regressions drop the server,
pause that actual last-owner cleanup, probe native exclusion, and prove root reuse
after the tracked task finishes. The draft now removes the root-free tracked launch entrypoint and requires a
concrete lease at its callers. The latest focused released-root check passes;
validation of the complete caller migration remains unfinished.
The WAL actor receives a service root lease before it is spawned. All of its
index writes (periodic/batch flush, removal, Clear and final drain) use a private
nonblocking job constructor requiring shared root ownership. Each blocking job
retains its own strong reference through store teardown. An acknowledgement timeout
or actor cancellation releases the waiter while the actual write retains native
exclusion. A paused-write regression exercises both conditions and proves native
root reuse after completion. The actor is an owned service with an explicit
shutdown signal and bounded drain/join; its FIFO writes remain sequential.

### Soldr fixes audited (2026-09-01 through 2026-10-21)

| PR | Status | Relevance here |
|---|---|---|
| [#3836](https://github.com/zackees/soldr/pull/3836) | Merged October 16 | Compiler `-vV` held spawn admission while waiting, creating a writer-preference cycle. Both probe paths here had the bug. |
| [#3842](https://github.com/zackees/soldr/pull/3842) | Superseded by #3845 | Bounded lock facade, raw-lock Dylint and hold watchdog proposal. |
| [#3843](https://github.com/zackees/soldr/pull/3843) | Superseded by #3845 | Vendored zccache audit, including maintenance holding publication exclusion while waiting on a foreign file lock. |
| [#3844](https://github.com/zackees/soldr/pull/3844) | Superseded by #3845 | Mandatory timeout APIs for blocking waits and raw-wait enforcement. |
| [#3845](https://github.com/zackees/soldr/pull/3845) | Merged October 17 | Combined the three prevention proposals and vendored fixes. The guard-free state API here additionally prevents data guards escaping to async callers. |
| [#3849](https://github.com/zackees/soldr/pull/3849) | Merged October 17 | Updated vendored zccache to 1.15.5 while retaining bounded-wait fixes; routed its new PCH mutex through the guarded primitive. |
| [#3825](https://github.com/zackees/soldr/pull/3825) | Merged October 16 | Related depgraph reentry deadlock; resolved OUT_DIR identity before acquiring the depgraph guard. That OUT_DIR work is already on this branch's base. |
| [#3602](https://github.com/zackees/soldr/pull/3602) | Merged October 7 | Related executor starvation: moved blocking cook database work off Tokio workers and derived reply budgets from database busy timeouts. |
| [#3199](https://github.com/zackees/soldr/pull/3199) | Merged September 13 | Related pipe deadlocks: drain output before waiting; new probes here retain kernal-api's bounded capture owner. |

The existing inherited-writer publication check is the prerequisite from
[soldr #3368](https://github.com/zackees/soldr/pull/3368): wait at publication
for foreign fork-to-exec descriptor inheritance, rather than retain a spawn
guard through the child's lifetime.

The probe's shared spawn guard is private to `spawn_exclusion`; production
callers receive only an opaque `SpawnAdmission` hook, acquired on the actor
thread around native spawn. They cannot obtain the guard to retain around a
child wait. Sync and async regression tests wait for child readiness, then prove
an exclusive materializer can acquire while the probe is still running.

## Fingerprint watch-map lock discipline

`FingerprintManager` keeps its per-root watch state in a `DashMap`
(`crates/zccache-daemon-core/src/daemon/fingerprint/`). **No function in
that module may hold a DashMap read or write guard across filesystem I/O** —
not a `stat`, a file read, a `canonicalize`, and not a blake3 `hash_file`.

The sanctioned shape is three phases:

1. Snapshot the tracked entries you need under a short-lived guard.
2. Do all filesystem work with **no guard held**. `on_batch` computes
   canonicalize/stat/hash for the whole batch up front, once per file rather
   than once per watch (#724); `check` runs the same split via
   `fingerprint/verify.rs`'s guard-free `collect_verifications` pass followed
   by an in-memory `apply_verifications` (#1908).
3. Re-acquire the guard only to write results back into the map.

**Why:** layer-2 rehash of a single root is unbounded work — a `git checkout`
or branch switch invalidates every file under a 300-file root, and each
`hash_file` is a full read. Held under the shard, that single rehash stalls
every other `check`, `mark_success`, `mark_failure`, and watcher `on_batch`
that maps to the same shard, stalling daemon-wide metadata invalidation.

The rationale and the failure history live in the code comments on `on_batch`
and in `fingerprint/verify.rs`; this section is the breadcrumb.

---

## Async / process bridge (watchdogs, cancellation & timeouts)

The daemon is async internally, but compiler/linker/tool execution, some IPC,
and cache persistence are fundamentally **blocking or OS-handle driven**. Rather
than let each call site decide whether to block, spawn, or await unbounded, all
such work goes through one narrow, watchdogged bridge. The governing invariant:

> **No daemon code path may block a Tokio worker on an unbounded external wait.**
> Every process/pipe/IPC/disk wait that can hang indefinitely is either bounded
> or made cancellable, and every bound that fires is logged loudly and durably.

This is the async-bridge design tracked under meta #889. Its pieces:

### 1. The one spawn API

`daemon::process::async_builder_output_with_priority_stdin` and its capture,
streaming and probe wrappers require a concrete `ProcessLiveness` policy.
Compiler, linker, archive, deploy-hook, passthrough and generic exec requests all
use the same `process_session.rs` owner. It applies spawn admission, priority,
piped stdio, native containment and `kill_on_drop` to kernal-api sessions.
Daemon death is covered by Linux parent-death signaling, the macOS transactional
supervisor and the Windows kill-on-close job object.

### 2. Finite process liveness (#1963)

The shared owner drains both output streams concurrently and observes output,
identity-bound session CPU and live-tree CPU-tick progress. CPU/output advances refresh the stall
clock; a quiet child with no CPU progress expires. Configured defaults are:

| Budget | Default | Behavior |
|---|---|---|
| Stall | 300 s | Terminate a live child with no CPU/output progress |
| Total | 6 h | Bound spawn, admission, execution and drain even with ongoing progress |
| Post-exit drain | 2 s | Abandon descendant-held pipes after direct-child exit |
| Cleanup | 5 s | Bound kill/reap confirmation after failure or expiry |
| Streaming send | Stall budget | Fail if a live output consumer stops receiving |

The six-hour total is a finite backstop for progressing or CPU-unobservable
children. Callers may construct another finite policy explicitly. Stall, total
and cleanup must be positive and representable; a zero explicit drain budget
means immediate bounded abandonment. Legacy zero environment settings select
finite defaults rather than disabling process liveness.

Read failures and stalled/disconnected consumers return I/O errors through the
same cleanup owner. A timeout reports whether termination was confirmed or
cleanup remained unconfirmed. Spawn timeout requests cancellation; it does not
claim reaping confirmation before a session exists. Cancellation drops the owned
session and requests native tree cleanup; isolated regressions verify child
disappearance and operation-permit release.

`ban_raw_subprocess_in_daemon` resolves native and kernal-api process symbols,
including aliases, UFCS and stored function items. Semantic session operations
belong in the canonical owner, whose helper signatures require a direct policy
or Duration. Raw std/Tokio creation is forbidden throughout daemon production
code. The lint establishes placement and budget signatures; runtime tests prove
progress and cleanup behavior.

### 3. Request cancellation (#967)

The IPC dispatch loop races each compile/link/exec handler against **client
disconnect** (`IpcConnection::wait_for_disconnect`). If the client vanishes, the
handler future is dropped while awaiting the process facade; `kill_on_drop`
reaps the child and the compile-concurrency permit is released. The embedded
service does the same via `ZccacheConfig::cancellation` (#923).

### 4. Other bounded waits

| Path | Bound | Env knob | Issue |
|---|---|---|---|
| Post-exit pipe drain (Mode A) | 2 s after exit | `ZCCACHE_POST_EXIT_DRAIN_MS` (`0`=finite default) | #962 |
| Alive-hung stall (Mode B) | 300 s no-progress | `ZCCACHE_STALL_WINDOW_MS` (`0`=finite default) | #891 |
| `<compiler> -vV` identity probe | 30 s | `ZCCACHE_RUSTC_PROBE_TIMEOUT_MS` | #972 |
| Embedded flush disk-save steps | 30 s each | — | #973 |
| `zccache exec` coalesce wait | 60 s, then run own copy | `ZCCACHE_EXEC_COALESCE_WAIT_MS` | #971 |
| Client recv (server) | 600 s | — | — |
| Windows named-pipe connect | 5 s + `ERROR_PIPE_BUSY` backoff | `ZCCACHE_PIPE_POOL_SIZE` | #666/#774 |
| Watcher consumer loop | wakes on shutdown `Notify` | — | #974 |

### 5. Sync work off the worker threads (#955)

CPU/IO-heavy synchronous sections (rayon hashing of large extern sets, big
`.rlib` persists) run under `run_cpu_blocking` — `tokio::task::block_in_place`
on the multi-thread daemon runtime (spins up a replacement worker), inline on a
current-thread runtime. Disk saves that must not stall a worker use
`spawn_blocking`.

### 6. Diagnostics (forensics)

Every watchdog/timeout/cancellation fire emits **both** a `tracing::warn!`
(`event = "child_wait_watchdog_fired"`, `"client_cancelled"`,
`"embedded_flush_step_timeout"`, `"rustc_identity_probe_timeout"`,
`"in_flight_exec_wait_timeout"`, …) **and** a durable
`core::lifecycle::write_event` record — with the stage, command, elapsed time,
and captured byte counts — so a wedge is investigable after a detached run where
daemon stderr is redirected. A silent timeout is forbidden.

---

## Standalone daemon identity, deployment & lifecycle

This section is the single source of truth for how a **standalone** zccache
daemon is named, deployed, discovered, and torn down. It is the end state of
the #1007 burn-down (#997–#1005). **Embedded mode is out of scope**: soldr and
fbuild run the daemon in-process via `ZccacheService` on synthetic `embedded:`
endpoints, never bind IPC, and are fenced off from standalone spawning by
`ZCCACHE_NO_SPAWN` (#982/#987). Everything below applies only when the `zccache`
CLI lazily spawns a real per-user daemon.

### One binary, dispatched by `argv[0]` (#998)

Only `zccache` (plus the independent `zccache-fp` utility) is shipped. It is a
**multi-call binary**: it reads its own `argv[0]` file stem and dispatches
`zccache-daemon` to the compile daemon (`daemon::entry::run`) and
`zccache-download-daemon` to the download daemon. Any other or empty name falls
through to the CLI. Both daemon entry points live in library code so the CLI
and transitional, non-shipped daemon bin targets can host them. A hidden
`zccache daemon-run <flags…>` subcommand is the `argv[0]`-independent escape
hatch (debugging, `noexec` cache dirs, unreliable `argv[0]`). The name check is
`cli::multicall::stem_matches`: Windows is case-insensitive and drops `.exe`;
Unix is exact; a teardown orphan `zccache-daemon.old.<rand>.exe` does **not**
dispatch as the daemon (`file_stem` strips only the final extension).

### Version-rooted self-materialization (#999, fixes #760)

When the daemon is needed, the CLI **copies itself** (`current_exe()`) to a
stable, version-rooted path using the daemon's own name:

```
~/.zccache/v<VERSION>/zccache-daemon[.exe]
~/.zccache/v<VERSION>/zccache-download-daemon[.exe]
```

A process that hosts the library without being the multicall binary (the Python
module) never copies itself. `runtime/daemon_source.rs` looks for `zccache` in
the interpreter's script directories, beside the running executable, then on
`PATH`. It accepts only a binary of the same version and otherwise returns an
error, which does not open the recovery breaker (#2577).

`materialize_daemon_exe` is **idempotent** (an existing dest whose size matches
the source is reused — N concurrent same-version CLIs converge on one file, no
repeated multi-MB copies) and **atomic** (temp-in-same-dir + `rename`; a
concurrent winner is tolerated). Because each installed version owns its own
`v<VERSION>/` directory, a stale copy can never masquerade as a newer one — the
structural fix for the #760 "soft-shadow" downgrade the old random-name
`runtime-binaries/` copies allowed. Each own-name copy satisfies its exact
`verify_pid_exe_stem` identity check.

**Windows locked-exe teardown.** Windows locks a running executable's file, so
`rm -rf` of a version dir (during `zccache clear`, a stale-sibling prune, or an
upgrade) cannot delete a live daemon's `zccache-daemon.exe` — but it *can*
rename it. `trampoline::unlock_exe` renames the locked exe to
`zccache-daemon.old.<rand>.exe` to free the path; the orphan is swept once the
daemon exits. The hash/random suffix is a **teardown displacement device only**,
never the daemon's deployed identity.

### Version-aware endpoint, lock & identity (#1004, #1003)

Every front-door name carries the version tag (`v<VERSION>`), folded into the
leaf helpers `socket_name` / `daemon_socket_name` / `pipe_name` /
`lock_file_name_for`. Two installed versions therefore get **distinct** endpoints,
locks, and backend-identity files and never contend — kill-and-replace becomes a
same-version-only rare path (previously the #755 lifecycle-log herds). There is
**no** unversioned compat alias: binding a shared alias would reintroduce the
collision; the one-time transient extra daemon on the first upgrade (old daemon
idles out) is the accepted trade-off.

When a cache dir is pinned (`ZCCACHE_CACHE_DIR` / `--cache-dir`), the override is
normalized through `effective_cache_root_from_top_level` (`normalized_override_root`,
#1003) before the endpoint/lock/backend-identity are derived, so `--cache-dir
/foo` and `--cache-dir /foo/v<version>` resolve to the **same** daemon — the
endpoint, lock, backend identity, and daemon state all live coherently under
`/foo/v<version>`.

Unstamped development binaries add a content-derived identity to
`ZCCACHE_DAEMON_NAMESPACE` before resolving any of those names. The value is
`<version>-<first-16-hex-of-blake3(current-exe)>`, so two local builds sharing
one home root cannot displace each other's daemon. An inherited non-empty
namespace always wins: managed hosts such as soldr compute it once above a
build and every wrapper plus the spawned daemon reuse that value. Official
binaries carry the release footer and retain the bare, version-only identity
so normal upgrade semantics are unchanged.

### Endpoint-scoped ownership record (#1904)

The lock file and the backend-identity sidecar fold a `stable_path_id` scope
segment for **any endpoint other than** `default_endpoint()` — the same
primitive `pipe_name` and `compact_cache_dir_endpoint` already use. So a daemon
started with `ZCCACHE_ENDPOINT=/tmp/custom.sock` owns
`daemon-<v>-<scope>.lock` / `daemon-<scope>.running-process.json` and never
contends with the default-endpoint daemon over one global record. The default
endpoint keeps its historical byte-for-byte name (empty scope segment) so
already-installed builds and existing tests are unaffected. Because the endpoint
is in the name, two endpoints cannot collide at all, so the write path needs no
`create_new` and no ownership check. A client must pass its **resolved** endpoint
to every lifecycle helper; the no-argument forms are default-endpoint-only
wrappers over `default_endpoint()`.

Both records — not just the lock — are endpoint-scoped, because a kill is
authorised by pairing a PID from one with an identity from the other:

| Record | Scoped helpers (`crates/zccache-ipc/src/ownership.rs` + `lib.rs`) |
|---|---|
| Lock file | `lock_file_path_for`, `write_lock_file_for`, `read_lock_file_pid_for`, `remove_lock_file_for`, `check_running_daemon_for` |
| Backend identity | `backend_identity_path_for`, `write_backend_identity_for`, `read_backend_identity_for`, `verify_daemon_pid_for`, `daemon_identity_matches_for`, `force_kill_verified_daemon_for` |

The daemon writes both records for the endpoint it actually bound
(`daemon/entry.rs`), and every client read is scoped to the endpoint it
resolved — including `probe_existing_daemon`, which validates the PID recorded
for the endpoint being probed. `probe_backend_handle` reads the sidecar for the
endpoint it probes. `current_daemon_instance` (the #1161 "which instance am I
talking to" capture that gates every wedge/replace kill) takes the endpoint too.

Reading the identity unscoped is what made Failure A destructive: `zccache stop`
on the default endpoint picked up the custom daemon's PID from the shared lock,
verified it against the custom daemon's identity, and terminated it.

### Conflict prevention & the retired broker (#1002)

Standalone conflict prevention is the version-aware endpoint scheme above, not a
control-plane broker. The opt-in `ZCCACHE_BROKER_CONNECT` broker-negotiation
connect lane was **retired** (#1002) — it was never enabled in production. The
daemon still **publishes** its manifest + BackendHandle identity for discovery
tooling; only the client-side broker *connect* path is gone. Clients use the
direct connect.

### Version-namespace hygiene (#1005)

The daemon writes an advisory `<top-level>/last-version.txt` on bind
(diagnostics / warm-start hint, never authoritative). `zccache clear` prunes
stale sibling `v<MAJOR.MINOR.PATCH>` dirs, **skipping** the current version and
any version in use (#2509): a held `.writer.lock` in the store or a scope, or a
`fetch/` or `rust-artifacts/` cache whose `.last-used` marker is under 72 hours
old. A `fetch/` tree **without** a marker (written by an older release) is
removed by `clear`. The daemon's retired-store sweep instead keeps such a tree
until 30 days after it first saw it (`.fetch-first-seen`).

### Spawn single-flight & takeover

Discovery + spawn preserve the existing thundering-herd protections: the #952
`.spawn` slot (materialization runs inside it — one arbiter copies + spawns,
losers park on the ready-wait), the #640/#641 pre-bind probe, the #639 bind-race
loser-defer, the #132 recycled-PID `verify_pid_exe_stem` defense, and the
#666/#726 wedge single-payer. `ensure_daemon` kills+replaces only a
same-version *stale* daemon (`DaemonOlder`). All spawn/park/takeover decisions
land as JSONL lifecycle events (#755) for post-mortem correlation.

---

## Correctness Model

### Layered Invalidation

zccache uses a layered approach where each layer is progressively more expensive but more authoritative:

```
Layer 0: File Watcher (free, async, best-effort)
    |
    v
Layer 1: Metadata Cache lookup (in-memory, O(1))
    |
    v
Layer 2: Stat Verification (syscall, ~1us)
    |
    v
Layer 3: Content Hash (read + hash, ~1ms per file)
```

The watcher provides early warning. The metadata cache avoids redundant stats. Stat verification catches changes the watcher missed. Content hashing is the ground truth but is only invoked when cheaper layers indicate a possible change.

### Conservative Bias

When in doubt, zccache assumes the file has changed and re-verifies. Specific policies:

- **No cached hash at any confidence level:** always hash.
- **Watcher overflow:** downgrade everything to Low, stat-verify all.
- **stat race detected (mtime changed during hashing):** retry, then treat as uncacheable.
- **Unknown file ID:** fall back to path + mtime + size (less reliable, but safe because mtime changes on write in all supported filesystems).
- **Compiler binary changed:** re-hash compiler identity on every daemon start and whenever its metadata cache entry is not High.

### Failure Modes and Mitigations

| Failure | Impact | Mitigation |
|---|---|---|
| Watcher misses an event | Stale metadata at Medium | Stat verification on every cache key computation (stat guard in `lookup_since()` catches changes even without watcher) |
| Watcher overflows | Many stale entries | Downgrade all to Low; stat-verify everything |
| File replaced with same mtime/size | Incorrect cache hit | file_id (inode) detection; extremely rare in practice |
| Compiler updated in-place | Incorrect cache hit | Compiler binary is in metadata cache; stat-verified on use |
| Clock skew / mtime unreliable | Incorrect cache hit | file_id provides second signal; Low confidence triggers re-hash |
| Disk full during artifact write | Orphaned temp dir | Temp dir cleaned on startup; write failure returns error, CLI falls back |
| `index.bin` corrupt or truncated | Index lost | `ArtifactStore` reports `started_corrupt`; the daemon rebuilds by scanning artifact directories |

### What zccache Does NOT Cache

- Failed compilations (non-zero exit code).
- Compilations reading from stdin.
- Compilations involving response files that cannot be fully resolved.
- Compilations where the preprocessor output is non-deterministic (detected heuristically: `__TIME__`, `__DATE__` in source — future enhancement).

---

## Generic tool exec (`zccache exec`)

Issue #272: the `Request::GenericToolExec` handler lets arbitrary tools — linters, codegen, formatters, ad-hoc analyzers — use the daemon's artifact cache without zccache having to know their CLI. The caller declares every input (`input_files`, `input_env`, `input_extra`) and every captured output (`output_files`, `output_streams`); on a hit the tool process is NOT spawned and the cached stdout/stderr/exit-code/output-files are replayed.

Source: `crates/zccache/src/daemon/server/handle_exec.rs` + `crates/zccache/src/cli/commands/exec.rs`.

Cache-key composition has two layers, both domain-separated:

**Primary key** (domain tag `zccache-exec-key-v2`) — everything known before the tool runs:
- tool identity hash (caller `--tool-hash` override or daemon blake3 of the binary cached by `(path, mtime, size)`)
- args in argv order, after `--key-args-filter` regex drops (filtered args still reach the tool's argv)
- sorted (name=value) env subset declared via `--input-env`
- cwd (when `cwd_in_key=true`; suppressible via `--no-cwd-in-key`)
- sorted (path, content-hash) input file pairs (content via the two-layer fingerprint), declared via repeated `--input-file` and/or the bulk forms below
- sorted (path, content-hash) **Path A** transitive headers — every file reached from `--include-scan` seeds resolved against `--include-dir` / `--system-include` / `--iquote-dir` using the existing `depgraph::scanner`
- declared output_file names (so changing the capture set invalidates)
- `input_extra` opaque bytes

**Full key** (domain tag `zccache-exec-full-key-v2`) — extends the primary with Path B depfile-derived deps:
- **First invocation**: full = primary; tool runs, the emitted `--depfile` is parsed, each listed file's content-hash is recorded in a `<primary>.deps` sidecar alongside the artifact.
- **Subsequent invocations**: the sidecar is read before lookup, dep contents are re-hashed (via two-layer), and the full key is composed; lookup happens under the full key. Stale sidecars (referencing vanished files) force a fresh miss; a non-zero tool exit skips writing the sidecar so the next call cleanly bootstraps.

**Bulk input declaration** (issue #837) — for high-fanout callers (e.g. every file under `src/**`, ~1500–2000 paths) that would blow the OS argv limit spelling out `--input-file` per path:
- `--input-file-list <PATH>` — read newline-delimited paths from a file.
- `--input-file-stdin` — read newline-delimited paths from this process's stdin. Safe alongside the wrapped tool, which exec runs with a null stdin.

Both are pure delivery mechanisms: `cli/commands/exec.rs::parse_input_path_lines` trims trailing whitespace/`\r` and drops blank lines (no comment syntax — a literal `#path` is preserved), then the entries join the `--input-file` set before absolutization. The cache key is byte-identical to spelling every path on the command line. `--input-glob` (daemon-side walking) was deferred as a design question; see #837.

Cache policies (`ExecCachePolicy`):
- `Normal` (default) — look up + store
- `ReadOnly` — look up, never store
- `Bypass` (`--no-cache`) — never consult, never store
- `--non-deterministic` forces a passthrough regardless of policy

The daemon runs the tool with `env_clear()` and only the declared env subset, so the cache key is the exact functional input of the run. Concurrent callers with the same full key coalesce on `state.in_flight_exec` — the first inserter spawns the tool; the rest wait on a shared `tokio::sync::Notify` and re-attempt the cache lookup once it fires, guaranteeing exactly one tool spawn per herd.

### Python caller-owned `exec_cached`

`zccache.exec_cached(name, input_files, input_env, extra_key, runner) -> bytes`
uses the related `ExecProbe` / `ExecStore` request pair when the work is an
in-process Python callback rather than a daemon-spawned command. The probe key
keeps its original `zccache-exec-probe-v1` domain and hashes the name, sorted
path/content pairs, sorted environment pairs, and opaque `extra_key`. Values
are stored verbatim in the crash-safe `exec-probe-v1` KV namespace, so a
successful store survives daemon restart without changing key compatibility.

Both IPC/storage waits release the GIL. A hit returns the stored bytes without
calling `runner`; a miss reacquires the GIL for exactly one callback invocation,
requires a `bytes` result, persists it, and returns it. Callback exceptions are
propagated unchanged and are never stored. Daemon/protocol/storage failures
raise `RuntimeError` and do not trigger an implicit uncached fallback. The API
expects the normal zccache daemon to be running; callers may start it with
`zccache start` according to their own lifecycle policy.

**Measured warm-hit latency**: ~190 µs / request on Windows NTFS (criterion `benches/exec.rs::exec_warm_hit`), versus ~15 ms / cold-miss request (dominated by tool spawn cost). The IPC roundtrip + cache-key compose + artifact-replay path lands well under the issue's "sub-millisecond" warm-hit target.

The integration suite covering this handler spans two files:
- `tests/cache_native/daemon_generic_exec_test.rs` (12 tests): baseline shape — warm hit, input change, mtime touch, env, cwd, no-cache, output-file capture/restore, daemon-restart persistence, output-stream toggles.
- `tests/cache_native/daemon_generic_exec_advanced_test.rs` (15 tests): Path A (3), Path B (4), hybrid A+B, non-determinism, key-args filter, concurrent coalescing, tool-binary hash override, tool-touch with content unchanged, tar-restore with normalized mtimes, missing-input diagnostic.

The test fixture is the `exec_test_tool` binary (built under `--features test-support`); the criterion benchmark is `benches/exec.rs` (`exec_warm_hit`, `exec_cold_miss`, `exec_one_input_changed`).

---

## External tool fetch (`zccache fetch`, issue #1469)

`zccache fetch <url>` acquires an external tool through a global,
content-addressed cache and prints a path. It is independent of the compile
cache: no daemon, no IPC. `cli/commands/fetch.rs` owns it.

### Three layers, deliberately not conflated

| Layer | Mechanism | What it buys |
|---|---|---|
| Freshness | conditional GET (`If-None-Match` / `If-Modified-Since`) | a 304 skips the transfer entirely |
| Identity | blake3 of the payload bytes | the CAS key; dedups across mirrors and re-uploads |
| Pinning | `--expect <digest>` | the only layer that defends against a compromised origin |

**The validator is never the cache key.** ETag is server-chosen and opaque:
GitHub Releases serves an Azure blob timestamp, so re-uploading identical
content changes it (a false miss), while nginx's default `mtime-size` can stay
identical across a content swap (a false *hit*, which is worse). Hashing the
bytes ourselves is the only thing that resolves both directions.

`--expect` is enforced on **every** route into the cache, including a
revalidated warm hit. A pin checked only on cold fetches is bypassed exactly
when the artifact is most likely to be reused.

### Layout under the cache root

```
<root>/fetch/cas/<aa>/<bb>/<digest>      immutable blobs, keyed by content
<root>/fetch/trees/<aa>/<bb>/<tree-key>  extracted trees
<root>/fetch/kv/                         per-URL validators (never a key)
<root>/fetch/tmp/                        staging; never observed as complete
```

### Extraction cache (`--extract`)

Extraction and AV scanning dominate the transfer for large toolchains — the
issue measured 3.1 s to unpack 2,134 files against 14.2 s to download them, and
the download is the half that segmented transfer already fixes. So extracted
trees are CAS entries in their own right.

The tree key is domain-separated blake3 over **archive digest + format tag**,
not the URL. Two consequences, both verified against a live origin:

- Two URLs serving identical bytes share one extraction. A refetch forced by a
  changed validator still reports `extraction: cached` — you lose the transfer
  but keep everything derived from it.
- The format tag is a written-out string, not a `Debug` derive, so renaming an
  `ArchiveFormat` variant cannot silently invalidate every cached tree on disk.
  A future flag that changes extraction output (strip-components, filters)
  extends this key rather than reusing a tree built under different options.

**Publication is a single directory rename.** That is what makes "the tree
directory exists" mean "the extraction finished". Checking for the directory
and then extracting *into* it would leave a half-populated tree at the final
path when interrupted, and the next run would hand it out as a hit; debris can
only ever sit in `tmp/`. A concurrent process that publishes the same key first
wins, and the loser discards its own staging — the keys are equal, so the bytes
are too.

**Staging is private (zccache#2508).** Every fetch and extraction works in its
own `.zccache-staging-*` folder and holds an OS lock on a file in it. The folder
is removed when the run finishes; one whose lock can be taken was abandoned and
is removed by the next run that stages beside it. Age is never consulted. The
download engine does the same beside its destination and under its caller's
scratch folder, which it removes only once empty.

Extraction reuses the traversal-checked extractor in
`download_client/artifact/archive.rs` (`extract_archive_at`) rather than
growing a second one, so the guards against absolute entries, `..`, symlink and
hard-link entries apply to both callers by construction. A URL whose extension
is not a recognized archive is refused rather than guessed — treating an
unknown payload as a single-file copy would produce a "tree" that is really one
file at a directory path.

---

## Daemon unavailable is a hard error (issue #1170)

When the daemon/cache pipeline fails **before request dispatch** (daemon spawn failure, connect timeout, `ZCCACHE_NO_SPAWN` refusal), the wrapper **refuses to run the tool**. There is no uncached fallback.

The removed fallback mirrored the tool's exit code, so a daemon outage that happened to compile fine exited `0` — the build stayed green and the outage was invisible. #1039's read-only hardlinked artifacts made it worse than a lost cache: a direct compiler run cannot overwrite them, so the fallback frequently failed or corrupted the build. `ZCCACHE_FALLBACK` (the #1211 policy gate, which had already defaulted to `Error`) is gone with it.

The refusal is loud on three surfaces (`wrap/unavailable.rs`):

- **exit 125** — wrapper-infrastructure failure, the git/env/docker convention, deliberately outside the 1/2 a compiler uses for diagnostics so CI classifies an infra failure from the code alone. This is part of the stable `zccache cc` / `zccache c++` contract.
- **stderr** — `zccache[err][D]: daemon unavailable at <endpoint> (<reason>); refusing to run <tool> uncached.`
- **a durable event** — `wrapper-daemon-unavailable`, and the `no-daemon-unavailable` audit rule forbids it in perf and integration runs (a run that hit it did not use the cache, so it measured something else).

The message names a diagnosis command and never a bypass. `ZCCACHE_PROBE_BYPASS` is the one sanctioned direct route (meson-probe TUs exec directly; fully silent because probe callers parse the tool's stderr). `ZCCACHE_DISABLE=1` (full passthrough; warns, never silent) is deprecated: it is honoured only until its last consumer moves, and then it is refused (#2586). Post-dispatch transport failures (`FailurePhase::DeliveryUnknown`) were already fail-fast and are unchanged — the hazard there is a double compile.

### The bounded recovery ladder

Because unavailability is now fatal, recovery has to be robust *and* bounded (`cli/recovery.rs`):

- **Total deadline** — `ZCCACHE_RECOVERY_BUDGET_MS`, default 30 s; zero retains that finite default. Previously the ladder had no overall cap and the worst case was minutes inside one compile.
- **Wedge classification on every arm** — a wedge is probed before any kill (#753). A busy daemon under a `-j16` burst is indistinguishable from a hung one from one client's timeout; the wrapper retries once without killing and kills only when the follow-up probe also fails.
- **Identity-scoped cleanup** — the kill names the instance that failed (#1161), and clears the lock file, `<lock>.spawn`, and the backend identity file together.
- **Stale records from another PID namespace (#2035)** — on a persistent `ZCCACHE_CACHE_DIR` a record can outlive its container: `boot_id` still matches and the PID may be reused. `check_running_daemon_for` treats a live PID as stale when the sidecar `<identity>.pid-namespace` names another PID namespace, or `verify_live` proves another program holds it, then retires the record so a new daemon spawns. A missing record, a changed digest and a deleted executable stay conservative: a live daemon whose binary was replaced still serves clients.
- **Cross-invocation breaker** — the wrapper is a fresh process per TU, so ladder exhaustion writes `<daemon-lock>.spawn-failed`. Invocations inside its cool-down (60 s, doubling, capped at 10 min) fail immediately with the *original* reason, so a 1000-TU build fails in seconds rather than paying the ladder 1000 times. Any successful acquisition clears it; `daemon_spawn_breaker_open` fires once per opening, not per TU.
- **Live PID, endpoint gone (#1976)** — the daemon binds before it writes its lock and holds its pipes until after it removes it, so this state is neither a slow start nor a drain. After a bounded poll (which ends early if the PID exits), the spawn-slot holder replaces the instance: it kills only an instance `verified_daemon_instance_for` proves, leaves an unproven PID running and tries a successor beside it, and records `daemon_unreachable_recovery`.
- **One failure is not an outage (#1976)** — a client that fails while the endpoint has since come up succeeds; one that fails while another client holds the spawn slot exits 125 alone without opening the breaker; re-opening inside a cool-down neither doubles it nor replaces the reason. An open breaker refuses only after a bounded connect (no request, so no roundtrip) also fails.

## Daemon log output (issue #1165)

The daemon's `tracing` output goes to **stderr**, and that is the operational contract: whoever supervises the process (systemd, launchd, a Windows service, a CI runner) owns that stream and is **expected to rotate it**. zccache does not rotate a stream it does not own.

For operators with no such supervisor, `ZCCACHE_LOG_FILE=<path>` adds a **size-capped** file sink alongside stderr — additive, never a redirect, so a supervisor already collecting stderr keeps getting everything. It retains one live file plus one archive, so the footprint is bounded at `2 ×` the cap (`ZCCACHE_LOG_FILE_MAX_BYTES`, default 16 MiB), matching the lifecycle log's retention shape. Writes are best-effort: a failing sink degrades to no file output and never blocks or crashes the daemon.


---

## Crash Recovery

### Daemon Crash Recovery

**Stale socket:** The CLI detects a stale socket by attempting to connect. If the connection fails (connection refused or broken pipe), the CLI removes the socket file and lock file, then starts a fresh daemon.

**Lock file:** Contains the daemon PID. The CLI checks whether the PID is alive (`kill(pid, 0)` on Unix, `OpenProcess` on Windows). If the process is dead, the lock file is stale and is removed.

**Stop result (#1984):** The existing Shutdown response is a durability barrier. The daemon closes publication, drains detached compiles, links and execs, flushes the incremental index journal, and saves dependency contexts (including input fingerprints), metadata, compiler hashes and system includes before replying. The complete drain has a 120-second `Duration` budget. Budget expiry returns `Response::Error` with `shutdown_budget_exceeded`; disk/save failure returns `shutdown_persistence_failed`. The CLI exits nonzero for either. The wire format and roundtrip count are unchanged. Endpoint disappearance is used only to await teardown after a successful acknowledgment. A diagnostic `daemon-state/<ns>/shutdown-incomplete.txt` also records failures; the next daemon clears it.

**Lock-file ownership (#1905):** A daemon removes the lock file only if it wrote it. Startup binds the endpoint first and writes `daemon-<ns>-<v>.lock` only after the bind wins, so every failure path in `daemon::entry` (cache-root writer-lock contention reported as `WouldBlock`, a bind-worker join failure, a server error) runs before this daemon owns the file. `daemon::lock_file_guard::LockFileGuard` records ownership, so those paths leave a lock file belonging to the daemon that won alone — the wedge where a live daemon became undiscoverable to `check_running_daemon` and `zccache stop`.

### Metadata Cache Recovery

The in-memory metadata cache is **not persisted**. After a daemon restart, the cache is empty. Entries are rebuilt lazily: the first compilation after restart will stat and hash all referenced files, populating the cache. Subsequent compilations benefit from cached metadata.

This is a deliberate design choice. Persisting the metadata cache would add complexity (serialization, staleness on restart) for marginal benefit — the cache warms up within one full build.

### Dep Graph Recovery

The dep graph **is** persisted across daemon restarts (issue #262). At graceful shutdown, and again every 5 minutes while running, the daemon flushes the current `DepGraph` to `<cache_dir>/depgraph/depgraph.bin`. Since #1661 the snapshot is **bincode 1 via serde** (rkyv was removed from the workspace): a `ZCDG` magic plus `DEPGRAPH_VERSION` (currently 9) header, followed by a body streamed with `bincode::serialize_into` / `deserialize_from`, so neither save nor load materializes the whole snapshot as one buffer. The write goes to a sibling tmp file that is atomically renamed over `depgraph.bin`, so a crash mid-save leaves the previous snapshot intact. Snapshots written by an incompatible build are rejected rather than misread.

Snapshot growth is bounded two ways (#1660, #1661):

- **TTL:** every context carries a persisted wall-clock `last_accessed` timestamp, so trimming survives daemon restarts. Contexts not accessed for **7 days** (default) are dropped.
- **Size budget:** the snapshot is capped at **256 MiB** (default). Above it, least-recently-accessed contexts are evicted (LRU) until the graph fits.

A failed save never panics the daemon: the error is logged and the previous snapshot stays in place. If a save task panics anyway, the save supervisor logs the panic payload.

On startup, the daemon attempts to load the snapshot:

- **Success:** the in-memory graph is populated from the file and `DaemonStatus.dep_graph_persisted` reports `true`. CI runs that restore `<cache_dir>` from a cache store skip the cold-seed compile entirely.
- **Missing file:** a plain cold start, no warning and no event.
- **`VersionMismatch` / corrupt bytes:** a warning is logged, a durable lifecycle event is written (`version_mismatch` or `state_corrupt`, with `subsystem=depgraph`, `path`, `bytes`, `quarantined_to`, `recovered_from`, `consequence`), and the rejected snapshot is **quarantined** rather than left for the next graceful shutdown to overwrite. See [Depgraph snapshot quarantine](#depgraph-snapshot-quarantine) below.

#### Depgraph snapshot quarantine

Issue #1157 finding 2. An artifact key is `H(logical_context_key, sorted(path → content_hash))` over the source *plus every resolved include*, and that include set exists **only** in the depgraph — `zccache_artifact::ArtifactIndex` records outputs/stdout/stderr/exit-code and nothing about inputs. So an empty graph really does force one recompile per translation unit. What survives is the artifact *store*: the recompile recomputes the identical key and re-adopts the artifact on disk, so a reset costs one recompile, not a cache wipe.

Reinterpreting a foreign-schema snapshot to "keep artifact-key resolution usable" is deliberately **not** done: reading it needs the old type definitions (a versioned migration), and doing it without one is unsafe — a schema bump can be precisely because a new input class started feeding the key (`rustc_env_deps`, #1021), and a resurrected context missing that field could satisfy `check()` and serve an artifact built under different inputs.

What the daemon does instead (`zccache_depgraph::quarantine`, driven by `daemon::depgraph_load::load_for_startup`):

- A version-skewed `depgraph.bin` is **moved** to `depgraph.v<file_version>.bin`; bytes that failed validation go to the single-slot `depgraph.corrupt.bin` (forensics only, never read back).
- A sidecar named for **this build's own** `DEPGRAPH_VERSION` is loaded back through the ordinary `classify_load` path — same magic/version/bincode validation as the primary — so a cache root shared by two binaries with different schema versions keeps each side warm instead of destroying the other's snapshot on every switch.
- Sidecars are capped (`MAX_QUARANTINED_SNAPSHOTS`, oldest pruned first); the current build's sidecar is never a pruning candidate.

The snapshot load runs in a background blocking task after the IPC endpoint and readiness lockfile are available, so daemon startup stays fast. Compile handlers gate their first depgraph registration/check on that background task completing; otherwise a warm daemon can race the empty default graph and classify the first lookup as `cold_skip` before the persisted graph is installed.

The `dep_graph_persisted` flag is also flipped to `true` when a periodic or shutdown save completes successfully, so a daemon that started cold but has since flushed reports itself as persisted. `zccache status` surfaces this as either `vN, persisted, X.YZ MB on disk` or `vN, not persisted`.

The daemon writes its readiness lock file before the potentially expensive disk
load completes, but compile requests do not register or classify contexts until
startup depgraph classification has finished. This keeps daemon startup
observable quickly while preventing the first warm compile from racing against
the empty default graph and reporting `cold_skip` when a valid persisted graph
is about to be installed (issue #798).

Once the daemon has won the endpoint bind it MUST record its PID in the
readiness lock file: the lock file is the ownership record, not a diagnostic.
If that write fails — full disk, read-only mount, unwritable lock parent — the
daemon emits the durable `daemon-lockfile-unrecorded` lifecycle event (exactly
once per refused start), retires the endpoint it just bound, and exits non-zero
without ever serving. It deliberately does not remove the lock file, because it
never wrote one. The reason is discoverability: a daemon that serves without an
ownership record cannot be found by a later `zccache start` nor stopped by
`zccache stop`, so `stop` reports success while the process keeps holding the
cache-root writer lock and every subsequent start fails (issue #1903).

### Crash Dumper (shared with CLI)

Fatal synchronization watchdog reports also persist as `crash-*-watchdog.txt`
before the diagnostic worker writes stderr (#2064). They retain holder/waiter
sites and budgets when that stderr write blocks. Persistence is best-effort:
an earlier report may already have blocked the worker. The independent watchdog
still waits at most 250 ms for diagnostics before aborting; a blocked disk can
prevent a report, but cannot prevent termination. Panic/native capture remains
separate. Wrapper no-verdict errors point to `zccache crashes` and `zccache status`.
SIGKILL/OOM cannot run an in-process crash handler; retain host/cgroup evidence
when no dump exists. The OBS/CEF shared disconnect cause is still unconfirmed.

Both `zccache-cli` and `zccache-daemon` call `zccache_core::crash::install(<bin-stem>)` at the top of `main`. That call wires up:

1. A Rust panic hook that writes `<cache>/crashes/crash-<ts>-<bin>-panic.txt` (full backtrace; runs in normal context so `Backtrace::force_capture()` is safe).
2. A native signal / SEH handler (via kernal-api) that catches SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT on Unix and structured exceptions on Windows. It writes a bounded binary spool record with fault metadata and the latest all-thread, module-attributed pre-crash snapshot. On the next start, zccache converts the record to `crash-<ts>-<bin>-<sig>.txt`. No stack walking or formatting runs in the fatal handler.

Auto-surfacing: every successful `install()` refreshes `<cache>/last_run_<bin>.txt`. The CLI then calls `zccache_core::crash::note_previous_crashes()` which emits one stderr line per CLI invocation if any dump in `<cache>/crashes/` is newer than that marker. The daemon uses `check_previous_crashes()` instead, which logs via `tracing::warn` and writes `.reported` sentinels to suppress duplicates across daemon restarts.

The dumper is intentionally text-only for v1 — minidumps via `MiniDumpWriteDump` / `minidump-writer` are out of scope (see issue #313).

**Compiler-wrapper processes still skip native capture (#1649, #1720).** A
wrapper process lives for the whole compile, so the old 50 ms sampler put a
large steady cost on every concurrent compile. The `zccache` binary calls
`install_without_native_capture` when argv is a compiler invocation
(`zccache <compiler> ...`, `zccache cc|c++ ...`; see
`is_compiler_wrapper_invocation`). It keeps the panic hook, spool drain and
last-run marker. Short-lived subcommands keep full native capture. Re-enabling
wrapper capture requires a measured median passthrough of at most 250 ms;
`cli_wrapper_startup_budget` guards that ceiling.

**The daemon arms native capture by default (#1720).** kernal-api 0.1.23
reuses its module inventory and resolved frames, backs off unchanged samples,
and limits per-tick unwind and CPU cost. `ZCCACHE_NATIVE_CRASH_CAPTURE=0`
temporarily opts out for one release; unset or any other value leaves capture
on. `daemon_idle_cpu_budget_test` measures the daemon with capture forced on
against a 15%-of-one-core budget and also checks that a native fault on the
default path produces a dump. The crash-trigger fixtures retain direct
signal coverage.

**Development namespaces are memoized (#1649).** An unstamped build derives
its daemon namespace from a blake3 hash of its own executable (#1394). Cargo
starts `RUSTC_WRAPPER` without a namespace in its environment, so every probe
and compile re-hashed the binary (41 ms for the 76 MB release build). The
digest is now cached in `<cache>/dev-identity/`, keyed by the executable's
path and identity (size, mtime and, on Unix, device, inode and ctime).
`development_namespace_is_not_rehashed_per_invocation` guards it.

### Artifact Store Recovery

**Orphaned temp directories:** On startup, `{cache_root}/tmp/` is deleted recursively. This removes any incomplete artifact writes from a previous crash.

**Artifact directories:** Intact. Atomic rename ensures an artifact directory is either fully present or absent. If the daemon crashed after creating the temp dir but before renaming, the temp dir is cleaned up and the artifact is simply absent (cache miss; the compilation will re-run).

### Index Recovery

**`index.bin`** is rewritten whole by each `flush()`, so it is never half-updated. A crash *between* flushes loses that delta — the artifact files remain on disk, so the effect is a re-miss on the unflushed keys, not incorrect behavior. A blob that is present but unparseable sets `started_corrupt`, and the daemon rebuilds the index by scanning the artifact directories. Graceful shutdown flushes synchronously.

**Index-artifact divergence:** If the daemon crashed after writing the artifact directory but before the next index flush, the artifact exists on disk but is not in the index. This is a harmless orphan; it wastes disk space but does not cause incorrect behavior. A periodic (or on-demand) maintenance task can scan the artifact directories and reconcile with the index:
- Artifact on disk but not in index: add to index.
- Entry in index but no artifact on disk: remove from index.

---

## Cache root invariants

The "cache root" is the directory resolved by
[`zccache_core::config::resolve_cache_root`][resolve]. Wrappers (notably
[soldr](https://github.com/zackees/soldr)) excludable this single directory
from Windows Defender / on-access scanners and trust that **no zccache
persistent write escapes it**. Issue #275 closes that contract.

[resolve]: ../../crates/zccache-core/src/config.rs

### Maintenance ownership

Each daemon maintains only its resolved effective root. Embedded soldr/fbuild
instances therefore cannot inspect or delete standalone `~/.zccache` state or
another product's root. The daemon is the primary scheduler; persisted daily
catch-up removes the need for an OS scheduler. Budget, pressure, age, and
accounting semantics are defined in
[artifact-store.md](artifact-store.md#daemon-owned-retention-policy).

### Resolution rules

| Source | When it fires | `cache-root --json` value |
|---|---|---|
| `ZCCACHE_CACHE_DIR` | Env var set and non-empty | `env:ZCCACHE_CACHE_DIR` |
| Same-volume colocation | `ZCCACHE_COLOCATE` is truthy *and* CWD is on a different volume from `$HOME` (issue #296) | `colocate:cross_volume` |
| Default | Otherwise | `default:platform_dirs` (`~/.zccache`) |

`zccache cache-root` (default) prints the resolved absolute path; `--json`
adds the `source`, `daemon_namespace`, and derived `daemon_endpoint` fields so
wrappers can verify at runtime that their redirect and daemon identity were
honored.

### Daemon namespace rules

`ZCCACHE_DAEMON_NAMESPACE` selects a daemon/socket namespace without changing
the cache root. This is the soldr development isolation knob: soldr can set
`ZCCACHE_DAEMON_NAMESPACE=soldr-dev` before invoking zccache so zccache
development builds do not attach to, replace, or stop the daemon used by normal
app builds on the same machine.

The namespace may partition daemon-owned mutable state, but it does not move
CLI-owned shared payloads. In particular, downloaded symbols remain under
`<cache-root>/symbols/` and Cargo registry archives remain under
`<cache-root>/cargo-registry/`, matching the paths reported by `cache-root`.

Unset or empty means the default namespace and keeps all historical names. A
non-empty value is trimmed, sanitized to an ASCII path component, and folded
into:

- Unix sockets: `sock-<namespace>` for runtime-dir sockets, or
  `<cache>/daemon-<namespace>.sock` when `ZCCACHE_CACHE_DIR` is set.
- Windows named pipes: `\\.\pipe\zccache-<base>-<namespace>`.
- Lock files: `daemon-<namespace>.lock`.
- Lifecycle logs: `logs/daemon-lifecycle-<namespace>.log`.

The conventional development namespace is `dev`. The old
`zccache-daemon-dev` idea is codified as namespace mode rather than a separate
shipped binary; callers should set `ZCCACHE_DAEMON_NAMESPACE=dev` (or a more
specific soldr namespace) and then use the normal `zccache` / `zccache-daemon`
entrypoints.

### Host no-spawn guard (`ZCCACHE_NO_SPAWN`)

Embedding hosts that serve compiles through the in-process embedded service
(see [embedded-service.md](embedded-service.md)) set `ZCCACHE_NO_SPAWN=1`
(or case-insensitive `true`) to forbid the CLI from ever spawning a
standalone `zccache-daemon` or `zccache-download-daemon` process
(issue #982). soldr's compiled-in `zccache` trampoline is the canonical
setter.

Semantics:

- Connecting to an **already-running, version-compatible** daemon is still
  allowed — the guard forbids spawning, not talking.
- Any path that would spawn — including the stale-daemon **replace** paths,
  which would otherwise stop the old daemon first — fails *before* any
  daemon is stopped, killed, or copied, with an error that names
  `ZCCACHE_NO_SPAWN`.
- Enforced at the `ensure_daemon` / `spawn_and_wait` chokepoints in
  `cli/runtime.rs` and `cli/commands/daemon.rs`, as a backstop inside
  `runtime::spawn_daemon` (before `prepare_daemon_exe` materializes a
  runtime-binaries copy), and on the `download_client` spawn path.
- This is different from `ZCCACHE_DISABLE=1`, which puts the compiler
  wrapper into passthrough (run the compiler, skip the cache): the no-spawn
  guard keeps every subcommand's cache semantics but turns lazy daemon
  spawns into hard errors.

### Download daemon ownership and recovery (#2090)

The download daemon keeps its lock (`download-daemon[-<endpoint id>].lock`) and
identity record per endpoint, written after the bind with the identity first.
`download_client::check_running_daemon_for` reads and retires only its own
endpoint, and applies the #2035 record rules when a record names the PID.

A live PID whose endpoint stays unreachable for 2 s is force-killed and replaced
only if `verified_daemon_instance_for` proves it, and never under
`ZCCACHE_NO_SPAWN`. An unproven PID is left running and the call fails with a
message naming it: a successor's Unix bind would unlink any socket at that path,
and two daemons could write one destination.

### Persistent writes — exhaustive table

Every persistent write the daemon and CLI perform lands under the resolved
cache root via one of the helpers in `zccache::core::config`:

| Subpath | Owner | Resolver |
|---|---|---|
| `artifacts/` | daemon — content-addressed artifact store + sibling tmp files for atomic rename | `artifacts_dir_from_cache_dir` |
| `.disk-maintenance-last-full-v1` | daemon — timestamp of the last successful full-age retention pass | exact effective cache root |
| `tmp/` | daemon — recursively wiped on startup (orphaned in-progress writes) | `tmp_dir_from_cache_dir` |
| `tmp/depfiles/<pid>-<instance>/` | daemon — compiler-injected depfiles and Windows response files (`*.rsp`) | `depfile_dir_from_cache_dir` |
| `depgraph/depgraph.bin` | daemon — bincode 1 snapshot of the dep graph (#1661) | `depgraph_file_path` |
| `logs/daemon.log[.<ts>]` | daemon — rolling event log | `log_dir_from_cache_dir` |
| `logs/daemon-lifecycle[--namespace].log[.1]` | daemon + CLI — JSONL lifecycle events (spawn / shutdown / version mismatch) | `lifecycle::log_file_path` |
| `logs/compile_journal.jsonl` + per-session `*.jsonl` | daemon — compile decisions | derives from `log_dir_from_cache_dir` |
| `crashes/crash-*.{txt,dmp}` + `.reported` | daemon — panic & signal dumps | `crash_dump_dir_from_cache_dir` |
| `symbols/<version>-<triple>/` + `.symref` sidecars next to dumps | CLI — `zccache symbols install` + `symbolicate` | `symbols_cache_dir_from_cache_dir` |
| `cargo-registry/<key>.tar.gz` | CLI + composite action - compressed cargo registry archive cache used by `zccache cargo-registry` and native GHA cache upload/download | `cargo_registry_cache_dir_from_cache_dir` |
| `index.bin` (+ sibling tmp) | daemon — bincode artifact index, atomic-rename writes | `index_path_from_cache_dir` |
| `metadata.bin` (+ sibling tmp) | daemon - persisted metadata cache snapshot | `metadata_path_from_cache_dir` |
| `ino/<key>.ino.cpp` | CLI — Arduino preprocessor cache | `default_cache_dir().join("ino")` |
| `kv/<namespace>/<hex>.bin` | CLI — namespaced key/value store | derives from `default_cache_dir` |
| `daemon[--namespace]-v<VERSION>[-<endpoint-scope>].lock` | CLI + daemon — PID lock (scope segment only for a non-default endpoint) | `lock_file_path` / `lock_file_path_for` |
| `daemon[--namespace].sock` (Unix, only when env override is set) | daemon — IPC socket co-located with the cache root | `default_endpoint` |

The cache-root-rooted invariant for the well-known subpaths is asserted in
the unit test `cache_root_invariant_all_subpaths_rooted` in
`crates/zccache/src/core/config.rs`.

### Legitimate exceptions (documented and stable)

A small set of writes is intentionally *outside* the cache root. soldr
excludes these separately if Defender scanning ever becomes an issue:

- **Composite-action target snapshot metadata:** `$HOME/.zccache-target-meta`
  stores `target-meta.tar` for the optional target snapshot cache layer. This
  is action-owned rather than daemon/CLI-owned zccache cache state, and the
  path is kept stable so existing action/cache entries remain compatible. This
  is legacy action-only behavior, not the soldr target artifact interface; see
  [target-cache.md](target-cache.md).
- **Composite-action cleanup handoff state:** `$HOME/.zccache-action-state`
  stores the setup action's cache keys and options until
  `action/cleanup/action.yml` runs. It is ephemeral action state, removed by
  cleanup, and not part of the cache root contract.
- **IPC socket (Unix, no env override):** `$XDG_RUNTIME_DIR/zccache/sock`
  or `/tmp/zccache-$USER/sock`. The socket inode lives in `tmpfs` on Linux
  so it is not a real on-disk write. When `ZCCACHE_CACHE_DIR` is set, the
  socket moves into `<cache>/daemon.sock` (or
  `<cache>/daemon-<namespace>.sock`) automatically — see
  `zccache_ipc::endpoint_for_cache_dir`.
- **Named pipe (Windows):** `\\.\pipe\zccache-<username>` (default) or
  `\\.\pipe\zccache-<stable-id>` (when `ZCCACHE_CACHE_DIR` is set), with
  `-<namespace>` appended when `ZCCACHE_DAEMON_NAMESPACE` is set. Named pipes
  have no filesystem footprint — nothing for Defender to scan.
- **OS-managed working directory (`std::env::set_current_dir(temp_dir())`):**
  the daemon's `trampoline::release_cwd()` chdirs the process to `$TMPDIR`
  *only* to release the inherited CWD handle. No file is written there.
- **`.claude/`, `target/`, scratch tempdirs in dev-mode tests:** test code
  paths and dev tooling. Production runtime never writes here. The
  `ban_unrooted_tempdir` dylint blocks new ad-hoc `tempfile::tempdir()`
  call sites in production code; legacy call sites are listed explicitly
  in `dylints/ban_unrooted_tempdir/src/allowlist.txt`.

Any new persistent write must either pick a helper from the table above or
get its own row plus a one-line justification here. The dylint catches
unrooted `$TMPDIR` writes at compile time, but it cannot catch writes that
hardcode an absolute path outside the cache root — those have to be caught
in review against this section.

### Follow-up audit of soldr timeout rules

Soldr's `soldr-platform/src/platform/wait.rs` requires a timeout for channel
send/receive, join, child wait/output/status, file locks, rendezvous barriers,
and runtime bridges. Its sync facade additionally watches critical-section
hold times; zccache's callback boundary currently bounds acquisition only.
Raw blocking waits are denied here, including the kernal-api command runner
whose optional timeout otherwise bypasses our mandatory `Duration` facade.
Use bounded command capture for status as well; raw child output collection
and untimed rendezvous barriers have no supported product entry point.

Issue #1967 removes optional budgets from IPC roundtrips and download handles.
Message receives always have a finite default (300 seconds), while each
roundtrip caller passes its selected `Duration`. Download waits require a
`Duration`, transmit mandatory milliseconds, and bound the request/response by
that budget plus `wait::PROBE` for transport. Download framing version 2 carries
its version in each frame; legacy frames fail before decoding the new wait field.
An in-flight exchange owns its connection: timeout, cancellation or protocol
failure closes the handle, preventing a late reply from satisfying another command.
Persistence admission preserves its configured parallel capacity through
`sync::Gate::with_capacity`; all five persistence waits use `OPERATION_TIMEOUT`
and the existing essential-admission expiry diagnostics.

The remaining optional durations have distinct, bounded roles:

| Surface | Policy |
| --- | --- |
| HTTP `HttpPolicy::total` | Optional tightening of mandatory connect/read and stall budgets; see the download HTTP owner (#1968). |
| Process-session `post_exit_grace`, elapsed/CPU observations | Diagnostic observations, not wait inputs; `ProcessLiveness` owns finite execution, output and post-exit budgets (#1963). |
| Compile progress interval | Optional heartbeat emission, not an optional receive deadline. |
| Wedge detection/probing | `CompileReceivePolicy` retains a finite receive budget when wedge recovery is disabled; `WedgeProbePolicy::Skip` performs no probe. |

Service listeners retain an explicit service shutdown owner; the disconnect
listener is borrowed by the active handler's cancellation race (#967). Neither
is a generic optional-budget message receive. The lints prove selected static
API constraints, not arbitrary callback termination or lock ordering.

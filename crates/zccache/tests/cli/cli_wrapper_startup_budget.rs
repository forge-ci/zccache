//! Perf unit test (#1649): a compiler-wrapper process carries no steady CPU
//! cost of its own.
//!
//! kernal-api's native crash capture runs an all-thread pre-crash sampler that
//! takes a full resolved snapshot every 50 ms (about 300 ms of CPU each) and
//! joins an in-flight capture on exit. With it armed in the wrapper, every
//! concurrent compile carried a sampler burning most of a core: a passthrough
//! `zccache <tool>` cost 358 ms instead of 41 ms (release build), cargo's
//! `rustc -vV` probes made the benchmark's warm-target build 240 ms against a
//! 173 ms bare baseline, and a cold `cargo build -p zccache -j4` took
//! 131-146 s instead of 41 s.
//!
//! The wrapped tool is the `zccache` binary's own `--version`, so the test
//! needs no compiler, and `ZCCACHE_DISABLE=1` keeps the daemon out of it: the
//! measurement is the wrapper process alone.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// About 3x the unoptimized post-fix wrapper cost on a quiet host, and well
/// under the ~350 ms a single joined sampler capture adds.
const WRAPPER_PASSTHROUGH_BUDGET: Duration = Duration::from_millis(250);
const RUNS: usize = 7;

/// Namespace handling for one passthrough run.
#[derive(Clone, Copy)]
enum Namespace {
    /// A pinned `ZCCACHE_DAEMON_NAMESPACE`, as soldr and the daemon's own
    /// children inherit it: the wrapper derives nothing.
    Inherited,
    /// No namespace in the environment, as under a plain `RUSTC_WRAPPER`:
    /// a development build derives it from its executable (#1394).
    Derived,
}

/// CPU time (user + system) consumed by this process's reaped children.
///
/// Budget choice (flaky-gate fix): the #1649 regression was a sampler that
/// *burned CPU* in every wrapper, so CPU is the property. Wall time also
/// counts the time a runnable wrapper waits for a core, which on the shared
/// gate host (load 60-200 on 16 cores) dwarfs the wrapper's own cost and
/// failed this test with unchanged code. CPU time does not include that wait.
#[cfg(unix)]
fn children_cpu() -> Option<Duration> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes a full rusage into the provided buffer.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: getrusage returned 0, so the buffer is initialized.
    let usage = unsafe { usage.assume_init() };
    let tv = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    Some(tv(usage.ru_utime) + tv(usage.ru_stime))
}

#[cfg(not(unix))]
fn children_cpu() -> Option<Duration> {
    None
}

fn run_passthrough(
    zccache: &str,
    cache_dir: &std::path::Path,
    namespace: Namespace,
    hash_log: &std::path::Path,
) -> Duration {
    let mut cmd = Command::new(zccache);
    cmd.arg(zccache)
        .arg("--version")
        .env("ZCCACHE_DISABLE", "1")
        .env("ZCCACHE_CACHE_DIR", cache_dir)
        .env("ZCCACHE_DEV_IDENTITY_HASH_LOG", hash_log)
        .env_remove("ZCCACHE_SESSION_ID")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match namespace {
        Namespace::Inherited => cmd.env("ZCCACHE_DAEMON_NAMESPACE", "startup-budget"),
        Namespace::Derived => cmd.env_remove("ZCCACHE_DAEMON_NAMESPACE"),
    };
    let cpu_before = children_cpu();
    let started = Instant::now();
    let status = cmd.status().expect("spawn zccache wrapper");
    let elapsed = started.elapsed();
    assert!(status.success(), "wrapper passthrough failed: {status:?}");
    // CPU where the platform reports it (see `children_cpu`), wall otherwise.
    match (cpu_before, children_cpu()) {
        (Some(before), Some(after)) => after.saturating_sub(before),
        _ => elapsed,
    }
}

/// Number of full executable hashes recorded in `hash_log`.
fn full_hashes(hash_log: &std::path::Path) -> usize {
    std::fs::read_to_string(hash_log)
        .map(|log| log.lines().count())
        .unwrap_or(0)
}

/// Development builds name their daemon after a hash of the executable so two
/// builds never share one (#1394). Cargo starts the wrapper with its own
/// environment, so no namespace is inherited and every `rustc -vV` probe and
/// every compile re-hashed the whole binary: 41 ms per invocation for the
/// 76 MB release binary, which alone made the benchmark's warm-target build
/// miss its 1.3x-of-bare limit (280 ms against 193 ms). The hash is now
/// memoized per executable identity, so only the first invocation pays it.
///
/// Signal choice (flaky-gate fix): this used to compare median wall times of
/// derived and inherited runs against a 30 ms margin, which host load alone
/// exceeded. It now *counts* full hashes through the
/// `ZCCACHE_DEV_IDENTITY_HASH_LOG` probe: the first derived run of a fresh
/// cache root hashes once and every later one must reuse the memo. The count
/// is exact and independent of host load.
#[test]
fn development_namespace_is_not_rehashed_per_invocation() {
    let zccache = env!("CARGO_BIN_EXE_zccache");
    let cache_dir = tempfile::tempdir().unwrap();
    let hash_log = cache_dir.path().join("hash.log");

    run_passthrough(zccache, cache_dir.path(), Namespace::Inherited, &hash_log);
    assert_eq!(
        full_hashes(&hash_log),
        0,
        "an inherited namespace must not hash the executable"
    );

    run_passthrough(zccache, cache_dir.path(), Namespace::Derived, &hash_log);
    assert_eq!(
        full_hashes(&hash_log),
        1,
        "the first derived run on a fresh cache root hashes the executable once"
    );

    for _ in 0..RUNS {
        run_passthrough(zccache, cache_dir.path(), Namespace::Derived, &hash_log);
    }
    let hashes = full_hashes(&hash_log);
    assert_eq!(
        hashes,
        1,
        "{RUNS} further derived wrapper invocations hashed the executable {} more \
         time(s); the development namespace is being re-hashed on the compile hot \
         path (#1649)",
        hashes - 1
    );
}

/// Budget choice: median *CPU* time per passthrough on Unix (see
/// `children_cpu`), so a sampler burning CPU in every wrapper still fails
/// while scheduler wait on a loaded host does not. The test also sits in the
/// serialized `timing-budget` nextest group.
#[test]
fn compiler_wrapper_passthrough_stays_within_budget() {
    let zccache = env!("CARGO_BIN_EXE_zccache");
    let cache_dir = tempfile::tempdir().unwrap();
    let hash_log = cache_dir.path().join("hash.log");
    run_passthrough(zccache, cache_dir.path(), Namespace::Inherited, &hash_log);
    let mut samples: Vec<Duration> = (0..RUNS)
        .map(|_| run_passthrough(zccache, cache_dir.path(), Namespace::Inherited, &hash_log))
        .collect();
    samples.sort();
    let median = samples[RUNS / 2];
    eprintln!("wrapper passthrough samples: {samples:?}");
    assert!(
        median <= WRAPPER_PASSTHROUGH_BUDGET,
        "median wrapper passthrough {median:?} exceeds {WRAPPER_PASSTHROUGH_BUDGET:?}; \
         a steady per-process cost is back on the compile hot path (#1649): {samples:?}"
    );
}

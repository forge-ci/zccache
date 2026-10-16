//! Perf unit test (#1649): an idle daemon costs (almost) no CPU.
//!
//! Regression for #1649/#1720: the old native pre-crash sampler burned
//! 85-90% of one core while the daemon was idle. Native capture is now on by
//! default, and this test keeps its steady-state cost within budget.
//!
//! Linux only: the measurement sums `/proc/<pid>/task/*/schedstat`, which
//! reports on-CPU time in nanoseconds for every thread of the daemon.

#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Let start-up work (index load, first maintenance tick) finish first.
const SETTLE: Duration = Duration::from_millis(1500);
const WINDOW: Duration = Duration::from_secs(3);
/// An idle daemon should be asleep in epoll. 15% of the CPU a busy thread can
/// get leaves room for periodic maintenance on a slow runner; the sampler
/// alone used 85-90%.
const IDLE_CPU_BUDGET: f64 = 0.15;

struct Daemon {
    child: Child,
    reaped: bool,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Total on-CPU nanoseconds across every thread of `pid`.
fn cpu_ns(pid: u32) -> u64 {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).expect("read daemon tasks");
    tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("schedstat")).ok())
        .filter_map(|stat| stat.split_whitespace().next()?.parse::<u64>().ok())
        .sum()
}

/// On-CPU nanoseconds of the calling thread.
fn thread_cpu_ns() -> u64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|stat| stat.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

/// Spin one thread for `window` and report the fraction of a core it got:
/// what a CPU-bound thread can get on this host right now.
fn reference_share(window: Duration) -> std::thread::JoinHandle<f64> {
    std::thread::spawn(move || {
        let started = Instant::now();
        let before = thread_cpu_ns();
        let mut spin = 0u64;
        while started.elapsed() < window {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
        let used = thread_cpu_ns().saturating_sub(before);
        used as f64 / started.elapsed().as_nanos() as f64
    })
}

fn wait_for_listening(log_file: &Path) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        let log = std::fs::read_to_string(log_file).unwrap_or_default();
        if log.contains("listening for connections") {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "daemon never reached listening state; log: {}",
        std::fs::read_to_string(log_file).unwrap_or_default()
    );
}

#[test]
fn idle_daemon_stays_within_cpu_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let log_file = tmp.path().join("daemon.log");
    let endpoint = tmp.path().join("idle-cpu.sock");

    let child = Command::new(env!("CARGO_BIN_EXE_zccache-daemon"))
        .args(["--foreground", "--endpoint"])
        .arg(&endpoint)
        .arg("--log-file")
        .arg(&log_file)
        .args(["--idle-timeout", "60"])
        .env("ZCCACHE_CACHE_DIR", &cache_dir)
        .env("ZCCACHE_DAEMON_NAMESPACE", "idle-cpu-budget")
        .env("ZCCACHE_QUIET", "1")
        .env("ZCCACHE_NO_UNLOCK", "1")
        .env("ZCCACHE_NATIVE_CRASH_CAPTURE", "1")
        .env_remove("KERNAL_API_NO_CRASH_HANDLER")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn zccache-daemon");
    let daemon = Daemon {
        child,
        reaped: false,
    };
    let pid = daemon.child.id();

    wait_for_listening(&log_file);
    std::thread::sleep(SETTLE);

    // Startup work (worker-pool spin-up, journal scan, first maintenance
    // tick) is spread across the first seconds after `listening`; under the
    // shared gate host's contention (load 60-200 on 16 cores) it stretches
    // over tens of seconds of wall time, and measuring it reported 27-56% of
    // a core for a daemon whose steady state is a few percent (5 of 6 local
    // gate runs failed on 2026-10-05 with unchanged code).
    //
    // Budget choice (flaky-gate fix): each window is judged *relative to a
    // reference spin loop* measured over the same window in this process.
    // The loop's share is what a CPU-bound thread can get on this host right
    // now (about 1.0 on a quiet host, 0.1-0.3 measured under the gate's
    // load). Contention scales a busy daemon's share by the same factor, so
    // `daemon share / reference share` is the load-independent number: a
    // #1649-style sampler stays near 0.85 of what it could get, while an idle
    // daemon asleep in epoll stays near 0 however loaded the host is. A plain
    // CPU-fraction budget cannot tell the two apart under load, because a
    // starved busy thread drops below 15% of a core. (Runqueue wait does not
    // work either: cgroup CPU-quota throttling shows up as wait even for an
    // idle daemon.)
    //
    // Windows repeat until one is idle, up to STEADY_STATE_DEADLINE, so the
    // stretched startup drain is absorbed. A genuine steady-state regression
    // fails every window until the deadline, which reports the last one.
    const STEADY_STATE_DEADLINE: Duration = Duration::from_secs(120);
    /// Floor for the reference share, so a momentarily starved reference
    /// thread cannot inflate the relative figure without bound.
    const MIN_REFERENCE_SHARE: f64 = 0.02;
    let deadline = Instant::now() + STEADY_STATE_DEADLINE;
    let mut window = 0u32;
    loop {
        let reference = reference_share(WINDOW);
        let started = Instant::now();
        let before = cpu_ns(pid);
        std::thread::sleep(WINDOW);
        let used = cpu_ns(pid).saturating_sub(before);
        let wall = started.elapsed();
        let reference = reference.join().expect("reference spin thread");
        let fraction = used as f64 / wall.as_nanos() as f64;
        let relative = fraction / reference.max(MIN_REFERENCE_SHARE);
        eprintln!(
            "idle daemon window {window}: used {used} ns over {wall:?} ({fraction:.3} of a \
             core; reference spin got {reference:.3}, relative {relative:.3})"
        );
        if relative <= IDLE_CPU_BUDGET {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "idle daemon never reached an idle window within {STEADY_STATE_DEADLINE:?}: \
             last window used {:.0}% of a core while a spin loop got {:.0}%, i.e. {:.0}% \
             of the CPU available (budget {:.0}%): a steady background cost is back in \
             the daemon (#1649)",
            fraction * 100.0,
            reference * 100.0,
            relative * 100.0,
            IDLE_CPU_BUDGET * 100.0
        );
        window += 1;
    }
}

#[test]
fn native_fault_writes_dump_by_default() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = tmp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let log_file = tmp.path().join("daemon.log");
    let endpoint = tmp.path().join("native-fault.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_zccache-daemon"))
        .args(["--foreground", "--endpoint"])
        .arg(&endpoint)
        .arg("--log-file")
        .arg(&log_file)
        .args(["--idle-timeout", "60"])
        .env("ZCCACHE_CACHE_DIR", &cache_dir)
        .env("ZCCACHE_DAEMON_NAMESPACE", "native-fault-default")
        .env("ZCCACHE_QUIET", "1")
        .current_dir(tmp.path())
        .env_remove("ZCCACHE_NATIVE_CRASH_CAPTURE")
        .env_remove("KERNAL_API_NO_CRASH_HANDLER")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn zccache-daemon");
    let mut daemon = Daemon {
        child,
        reaped: false,
    };
    wait_for_listening(&log_file);
    let pid = i32::try_from(daemon.child.id()).expect("pid fits i32");
    // SAFETY: pid belongs to this test's live child process.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGABRT) }, 0);
    let status = daemon.child.wait().expect("reap daemon");
    daemon.reaped = true;
    assert!(!status.success());

    let drain = Command::new(env!("CARGO_BIN_EXE_crash-trigger"))
        .arg("drain")
        .env("ZCCACHE_CACHE_DIR", &cache_dir)
        .env("ZCCACHE_DAEMON_NAMESPACE", "native-fault-default")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("drain native spool");
    assert!(drain.success(), "native spool drain failed: {drain}");
    let crash_dir = cache_dir
        .join(zccache::core::config::versioned_subdir())
        .join("daemon-state")
        .join("native-fault-default")
        .join("crashes");
    let found = std::fs::read_dir(&crash_dir)
        .expect("daemon crash dump directory")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().contains("zccache-daemon-SIGABRT"))
        });
    let dump = found.expect("default-on daemon native fault must write a dump");
    assert!(std::fs::metadata(dump).expect("dump metadata").len() > 200);
}

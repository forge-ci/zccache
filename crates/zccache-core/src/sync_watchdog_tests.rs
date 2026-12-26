//! Real subprocess regressions: a wedged callback cannot drive its own timer.
use super::*;
use crate::config::{CommandEnvExt as _, EnvKey, SpawnSpecEnvExt as _};

#[test]
fn essential_wait_survives_slow_holder() {
    assert_essential_watchdog("slow-acquisition", "on");
}

#[test]
fn essential_wait_respects_soldr_kill_switch() {
    assert_essential_watchdog("slow-acquisition", "off");
}

#[test]
fn essential_wait_reports_a_real_deadlock() {
    assert_essential_watchdog("deadlocked-acquisition", "on");
}

fn assert_essential_watchdog(case: &str, setting: &str) {
    let cache = tempfile::tempdir().unwrap();
    let output = crate::wait::output_for(
        kernal_api::SpawnSpec::new(std::env::current_exe().unwrap())
            .args(["--exact", "sync::watchdog_tests::watchdog_child"])
            .env_key(EnvKey::ZccacheCacheDir, cache.path())
            .env_key(EnvKey::ZccacheDaemonStateDir, cache.path())
            .env_key(EnvKey::ZccacheLockWatchdog, "on")
            .env_key(EnvKey::SoldrLockWatchdog, setting)
            .env_key(EnvKey::ZccacheWatchdogTestCase, case),
        Duration::from_secs(10),
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.exit.raw_code(), 0, "{case}: {stderr}");
    if setting == "on" {
        for expected in ["lock wait exceeded", "Holding", "Waiting", "age_ns="] {
            assert!(stderr.contains(expected), "missing {expected}: {stderr}");
        }
    } else {
        assert!(stderr.is_empty(), "{stderr}");
    }
}

/// A holder that overruns its hold budget (as one blocked in a stalled fsync
/// does) is reported, then allowed to finish. The watchdog must not abort the
/// process: aborting cannot interrupt the kernel wait and adds a core dump to
/// the already stalled disk.
fn assert_slow_holder_survives(case: &str) {
    fn overrun<T: ?Sized>(owner: &T) {
        // Twice: the monitor is still running after its first report.
        for _ in 0..2 {
            let report = crate::sync_watchdog::report_of_overdue_holder(owner);
            assert!(report.contains("Holding"), "{report}");
            assert!(report.contains("sync_watchdog_tests.rs"), "{report}");
        }
    }
    if case == "native" {
        let lock = crate::blocking_sync::Mutex::new(0);
        let holder = lock.lock_for(Duration::from_secs(1)).unwrap();
        overrun(&lock);
        assert_eq!(*holder, 0);
        return;
    }
    let state = State::new(0);
    let operation = |value: &mut i32| {
        overrun(&state);
        *value = 1;
    };
    match case {
        "blocking-state" => state.with_blocking_for(Duration::from_secs(1), operation),
        "async-state" => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(state.with_for(Duration::from_secs(1), operation)),
        _ => panic!("unexpected slow holder case"),
    }
    assert_eq!(
        state.with_blocking_for(Duration::from_secs(1), |value| *value),
        1,
        "the slow holder must finish"
    );
}

#[test]
fn watchdog_reports_slow_state_callback_without_abort() {
    assert_slow_holder_survives("blocking-state");
}

#[test]
fn watchdog_reports_slow_async_callback_without_abort() {
    assert_slow_holder_survives("async-state");
}

#[test]
fn watchdog_reports_slow_native_guard_holder_without_abort() {
    assert_slow_holder_survives("native");
}

#[test]
fn blocked_stderr_cannot_prevent_essential_acquisition_recovery() {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sync::watchdog_tests::watchdog_child"])
        .env_key(
            EnvKey::ZccacheWatchdogTestCase,
            "blocked-acquisition-stderr",
        )
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let _unread_stderr = child.stderr.take().unwrap();
    let status = crate::wait::child_for(&mut child, Duration::from_secs(10))
        .expect("a blocked diagnostic sink must not prevent recovery");
    assert!(status.success());
}

fn block_stderr() {
    use std::io::Write;
    let (ready, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stderr = std::io::stderr().lock();
        ready.send(()).unwrap();
        stderr.write_all(&vec![b'x'; 16 * 1024 * 1024]).unwrap();
        park_forever();
    });
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn long_operation_permit_is_not_a_short_data_hold() {
    let output = crate::wait::output_for(
        kernal_api::SpawnSpec::new(std::env::current_exe().unwrap())
            .args(["--exact", "sync::watchdog_tests::watchdog_child"])
            .env_key(EnvKey::ZccacheWatchdogTestCase, "operation"),
        STATE_TIMEOUT + Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        output.exit.raw_code(),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn park_forever() -> ! {
    loop {
        std::thread::park();
    }
}

#[test]
fn watchdog_child() {
    let Ok(case) = crate::config::EnvKey::ZccacheWatchdogTestCase.var() else {
        return;
    };
    if matches!(
        case.as_str(),
        "slow-acquisition" | "deadlocked-acquisition" | "blocked-acquisition-stderr"
    ) {
        let lock = Arc::new(crate::blocking_sync::Mutex::new(0));
        let (ready, receiver) = std::sync::mpsc::channel();
        let worker_lock = Arc::clone(&lock);
        let deadlocked = case == "deadlocked-acquisition";
        let worker = std::thread::spawn(move || {
            let mut holder = worker_lock.lock_for(Duration::from_secs(1)).unwrap();
            ready.send(()).unwrap();
            if deadlocked {
                let _waiter = worker_lock.lock_for(Duration::from_millis(10)).unwrap();
                unreachable!("a thread cannot acquire its own held mutex");
            }
            std::thread::sleep(Duration::from_millis(300));
            *holder = 1;
        });
        receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        if case == "blocked-acquisition-stderr" {
            block_stderr();
        }
        if deadlocked {
            std::thread::sleep(Duration::from_secs(1));
            assert!(!worker.is_finished());
        } else {
            assert_eq!(*lock.lock_for(Duration::from_millis(10)).unwrap(), 1);
            worker.join().unwrap();
        }
        return;
    }
    if case == "operation" {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let gate = Arc::new(Gate::new());
        let _permit = runtime.block_on(gate.acquire_for(Duration::from_secs(1)));
        std::thread::sleep(STATE_TIMEOUT + Duration::from_millis(250));
        return;
    }
    panic!("unexpected watchdog child case");
}

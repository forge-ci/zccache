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

fn assert_holder_report(case: &str) {
    let cache = tempfile::tempdir().unwrap();
    let spec = kernal_api::SpawnSpec::new(std::env::current_exe().unwrap())
        .args(["--exact", "sync_watchdog::tests::holder_report_child"])
        .env_key(EnvKey::ZccacheCacheDir, cache.path())
        .env_key(EnvKey::ZccacheDaemonStateDir, cache.path())
        .env_key(EnvKey::ZccacheWatchdogTestCase, case);
    // Keep libtest capture enabled in the child: diagnostics must bypass it.
    let output = crate::wait::output_for(spec, Duration::from_secs(10))
        .expect("holder diagnostics must be acknowledged before the parent deadline");
    assert_eq!(
        output.exit.raw_code(),
        0,
        "holder diagnostic child failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "lock hold exceeded",
        "Holding",
        "Waiting",
        "sync_watchdog_registry_tests.rs",
    ] {
        assert!(stderr.contains(expected), "missing {expected:?}: {stderr}");
    }
    let crashes = cache.path().join("crashes");
    let dump = std::fs::read_dir(crashes)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .ends_with("watchdog.txt")
        })
        .expect("watchdog reason must survive process termination on disk");
    let report = std::fs::read_to_string(dump.path()).unwrap();
    for expected in [
        "lock hold exceeded",
        "Holding",
        "Waiting",
        "sync_watchdog_registry_tests.rs",
    ] {
        assert!(report.contains(expected), "missing {expected:?}: {report}");
    }
}

fn assert_slow_holder_survives(case: &str) {
    // Diagnostic delivery is still acknowledged independently.
    assert_holder_report(case);
    // A holder that overruns its hold budget (as one blocked in a stalled
    // fsync does) is reported, then allowed to finish. The watchdog must not
    // abort the process: aborting cannot interrupt the kernel wait and adds a
    // core dump to the already stalled disk.
    let cache = tempfile::tempdir().unwrap();
    let output = crate::wait::output_for(
        kernal_api::SpawnSpec::new(std::env::current_exe().unwrap())
            .args(["--exact", "sync::watchdog_tests::watchdog_child"])
            .env_key(EnvKey::ZccacheCacheDir, cache.path())
            .env_key(EnvKey::ZccacheDaemonStateDir, cache.path())
            .env_key(EnvKey::ZccacheWatchdogTestCase, case),
        STATE_TIMEOUT + Duration::from_secs(20),
    )
    .expect("a slow holder must finish before the parent deadline");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.exit.raw_code(),
        0,
        "slow holder must not be terminated: {stderr}"
    );
    assert!(stderr.contains("lock hold exceeded"), "{stderr}");
    assert!(stderr.contains("Holding"), "{stderr}");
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
    // Outlive the hold budget, plus the monitor period and report delivery.
    let overrun = STATE_TIMEOUT + Duration::from_secs(2);
    if case == "native" {
        let lock = crate::blocking_sync::Mutex::new(0);
        let _holder = lock.lock_for(Duration::from_secs(60)).unwrap();
        std::thread::sleep(overrun);
        return;
    }
    let state = State::new(0);
    let operation = move |_: &mut i32| std::thread::sleep(overrun);
    match case.as_str() {
        "blocking-state" => state.with_blocking_for(Duration::from_secs(60), operation),
        "async-state" => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(state.with_for(Duration::from_secs(60), operation)),
        _ => panic!("unexpected watchdog child case"),
    }
}

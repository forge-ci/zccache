#![allow(
    clippy::disallowed_methods,
    reason = "#2027: test fixtures spawn helper processes, not compilers"
)]
use super::*;
use std::time::Duration;

fn assert_terminates(case: &str, budget: Duration, kind: &str) {
    let output = zccache_core::wait::output_for(
        kernal_api::SpawnSpec::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::spawn_exclusion::watchdog_tests::watchdog_child",
            ])
            .env("ZCCACHE_SPAWN_WATCHDOG_TEST_CASE", case),
        // Proportional, not `budget + 5 s`: on a loaded host the child's own
        // startup and the monitor's wake-up both stretch with the budget.
        budget * 2,
    )
    .expect("spawn/materialization holder must terminate within its hold budget");
    assert_ne!(output.exit.raw_code(), 0);
    #[cfg(unix)]
    assert_eq!(output.exit.raw_code(), -6, "wedged holder must abort");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // zccache-core's contract: the fatal report is best effort within the
    // 250 ms abort grace (its tests acknowledge delivery separately). Under
    // load the writer thread can miss that window and stderr is empty -- the
    // abort above is still proven. Whenever the report arrives, it must name
    // this site.
    if stderr.trim().is_empty() {
        eprintln!("note: fatal report missed the 250 ms abort grace; termination still proven");
        return;
    }
    assert!(stderr.contains("lock hold exceeded"), "{stderr}");
    let holding = stderr
        .lines()
        .find(|line| line.contains(&format!("Holding {kind}")))
        .unwrap_or_else(|| panic!("missing holder: {stderr}"));
    assert!(
        holding.contains("spawn_exclusion_watchdog_tests.rs"),
        "{holding}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("Waiting")
                && line.contains("spawn_exclusion_watchdog_tests.rs")),
        "{stderr}"
    );
}

#[test]
fn watchdog_terminates_wedged_spawn_holder() {
    assert_terminates("spawn", zccache_core::sync::STATE_TIMEOUT, "RwLock(read)");
}

#[test]
fn watchdog_terminates_wedged_materialization_holder() {
    // Exercise the actual production copy budget, without a test-only override.
    assert_terminates(
        "materialize",
        zccache_core::sync::STATE_TIMEOUT * 8,
        "RwLock(write)",
    );
}

#[test]
fn legitimate_copy_can_outlive_short_budget_with_real_admission_waiters() {
    let output = zccache_core::wait::output_for(
        kernal_api::SpawnSpec::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::spawn_exclusion::watchdog_tests::watchdog_child",
            ])
            .env("ZCCACHE_SPAWN_WATCHDOG_TEST_CASE", "legitimate-copy"),
        zccache_core::sync::STATE_TIMEOUT + Duration::from_secs(5),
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
    let Ok(case) = std::env::var("ZCCACHE_SPAWN_WATCHDOG_TEST_CASE") else {
        return;
    };
    match case.as_str() {
        "legitimate-copy" => {
            let holder = materialize_exclusive();
            let spawn = std::thread::spawn(|| {
                let _permit = spawn_shared();
            });
            let copy = std::thread::spawn(|| {
                let _permit = materialize_exclusive();
            });
            std::thread::sleep(zccache_core::sync::STATE_TIMEOUT + Duration::from_millis(500));
            drop(holder);
            zccache_core::wait::join_for(spawn, Duration::from_secs(2))
                .unwrap()
                .unwrap();
            zccache_core::wait::join_for(copy, Duration::from_secs(2))
                .unwrap()
                .unwrap();
        }
        "spawn" => {
            let _holder = spawn_shared();
            std::thread::spawn(|| {
                let _waiter = SPAWN_MATERIALIZE_LOCK
                    .write_for(zccache_core::sync::OPERATION_TIMEOUT)
                    .unwrap();
                park_forever();
            });
            park_forever();
        }
        "materialize" => {
            let _holder = materialize_exclusive();
            std::thread::spawn(|| {
                let _waiter = SPAWN_MATERIALIZE_LOCK
                    .read_for(zccache_core::sync::OPERATION_TIMEOUT)
                    .unwrap();
                park_forever();
            });
            park_forever();
        }
        _ => panic!("unknown spawn watchdog case"),
    }
}

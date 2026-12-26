use super::*;

#[test]
fn long_wait_reports_once_without_terminating_legitimate_holder() {
    let now = Instant::now();
    let entry = Entry {
        id: 1,
        owner: 1,
        kind: "test",
        phase: Phase::Waiting,
        site: Location::caller(),
        thread: "test".into(),
        since: now - Duration::from_secs(30),
        limit: Duration::from_secs(15),
        reported: false,
    };
    let mut entries = vec![
        entry.clone(),
        Entry {
            id: 2,
            phase: Phase::Holding,
            limit: Duration::from_secs(120),
            ..entry
        },
    ];
    let (holding, snapshot) = decision(&mut entries, now).unwrap();
    assert!(!holding);
    let text = report(&snapshot, now, holding);
    assert!(text.contains("Waiting") && text.contains("Holding"));
    assert!(decision(&mut entries, now).is_none(), "wait reported twice");
    let later = now + Duration::from_secs(91);
    let (holding, snapshot) = decision(&mut entries, later).unwrap();
    assert!(
        holding,
        "an overdue exclusive copy must be reported as a hold"
    );
    assert!(report(&snapshot, later, holding).contains("lock hold exceeded"));
    assert!(
        decision(&mut entries, later + Duration::from_secs(600)).is_none(),
        "an overdue holder is reported once, never escalated to termination"
    );
}

#[test]
fn native_guards_and_recovered_poison_unregister_on_drop() {
    let lock = crate::blocking_sync::Mutex::new(0);
    {
        let _held = lock.try_lock().unwrap();
        assert_eq!(registered(&lock), 1);
        assert!(lock.try_lock().is_err());
        assert_eq!(registered(&lock), 1, "failed try-lock leaked a waiter");
    }
    assert_eq!(registered(&lock), 0);
    let _ = std::panic::catch_unwind(|| {
        let _held = lock.lock_for(Duration::from_secs(1)).unwrap();
        panic!("poison the protected data");
    });
    assert_eq!(registered(&lock), 0);
    let poison = lock.lock_for(Duration::from_secs(1)).unwrap_err();
    assert_eq!(registered(&lock), 1, "poison still owns a native guard");
    drop(poison.into_inner());
    assert_eq!(registered(&lock), 0);
}

#[test]
fn poisoned_reader_and_writer_guards_remain_registered_until_release() {
    let lock = crate::blocking_sync::RwLock::new(0);
    let _ = std::panic::catch_unwind(|| {
        let _held = lock.write_for(Duration::from_secs(1)).unwrap();
        panic!("poison writer state");
    });
    assert_eq!(registered(&lock), 0);
    let reader = lock
        .read_for(Duration::from_secs(1))
        .unwrap_err()
        .into_inner();
    assert_eq!(registered(&lock), 1);
    drop(reader);
    assert_eq!(registered(&lock), 0);
    let writer = lock.try_write().unwrap_err();
    let std::sync::TryLockError::Poisoned(poison) = writer else {
        panic!("poison was hidden");
    };
    assert_eq!(registered(&lock), 1);
    drop(poison.into_inner());
    assert_eq!(registered(&lock), 0);
}

#[test]
fn an_acknowledged_report_is_persisted_written_and_confirmed() {
    let (complete, confirmed) = mpsc::sync_channel(1);
    let mut written = Vec::new();
    let mut persisted = None;
    deliver(
        Diagnostic {
            text: "lock hold exceeded".into(),
            complete: Some(complete),
        },
        &mut written,
        |text| persisted = Some(text.to_owned()),
    );
    assert_eq!(persisted.as_deref(), Some("lock hold exceeded"));
    assert_eq!(written, b"lock hold exceeded");
    assert!(confirmed.try_recv().is_ok(), "delivery was not confirmed");
}

/// zccache#2513: the monitor and `warn_acquisition` send no acknowledgement,
/// and a daemon's stderr is discarded, so their reports must reach the disk.
#[test]
fn a_production_report_is_persisted_too() {
    let mut written = Vec::new();
    let mut persisted = None;
    deliver(
        Diagnostic {
            text: "lock wait exceeded".into(),
            complete: None,
        },
        &mut written,
        |text| persisted = Some(text.to_owned()),
    );
    assert_eq!(persisted.as_deref(), Some("lock wait exceeded"));
    assert_eq!(written, b"lock wait exceeded");
}

#[test]
fn watchdog_dumps_are_bounded_in_size_and_count() {
    let dir = tempfile::tempdir().unwrap();
    let crashes = dir.path();
    let panic_dump = crashes.join("crash-1-zccache-panic.txt");
    std::fs::write(&panic_dump, "a real crash").unwrap();

    // Two bytes each, so a cut inside a character would show.
    let huge = "\u{e9}".repeat(200_000);
    for _ in 0..12 {
        crate::crash::write_watchdog_dump_in(crashes, &huge).unwrap();
    }

    let kept: Vec<_> = std::fs::read_dir(crashes.join("watchdog"))
        .expect("lock reports have their own folder")
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(kept.len(), 5, "{kept:?}");
    for path in kept {
        let text = std::fs::read_to_string(&path).expect("valid UTF-8");
        assert!(text.len() <= 65 * 1024, "{} bytes", text.len());
    }
    assert!(panic_dump.is_file(), "a lock report must not evict a crash");
}

#[test]
fn a_watchdog_dump_holds_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let path = crate::crash::write_watchdog_dump_in(dir.path(), "lock hold exceeded").unwrap();
    let report = std::fs::read_to_string(&path).unwrap();
    // Exactly a header and the report: no environment or arguments are added.
    let header = format!(
        "Version: {}\nPID: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    );
    assert!(report.starts_with("zccache "), "{report}");
    assert!(
        report.ends_with(&format!("{header}Reason: lock hold exceeded\n")),
        "{report}"
    );
    assert_eq!(report.lines().count(), 4, "{report}");
    assert!(path.to_string_lossy().ends_with("watchdog.txt"));
}

#[test]
fn lock_watchdog_kill_switch_values() {
    for off in ["off", "OFF", "0", "false", "no", " off "] {
        assert!(crate::config::lock_watchdog_disabled_by(Some(off)), "{off}");
    }
    for on in [None, Some("on"), Some("1"), Some("")] {
        assert!(!crate::config::lock_watchdog_disabled_by(on), "{on:?}");
    }
}

#[test]
fn wait_facades_register_and_unregister_in_watchdog() {
    // The registry is process-wide, so count only the entries owned by this
    // test's receiver. The bystander is a second `recv_for` waiter, as the
    // durability flush thread is when other tests run beside this one.
    let (bystander_tx, bystander_rx) = std::sync::mpsc::channel::<()>();
    let (tx, rx) = std::sync::mpsc::sync_channel::<u8>(1);
    // Boxed: a receiver keeps its address when its box moves into a thread.
    let (bystander_rx, rx) = (Box::new(bystander_rx), Box::new(rx));
    let bystander_owner = std::ptr::from_ref(&*bystander_rx) as usize;
    let owner = std::ptr::from_ref(&*rx) as usize;
    let waiting = |owner: usize| {
        with_entries(|entries| {
            entries
                .iter()
                .filter(|e| e.kind == "wait::recv_for" && e.owner == owner)
                .count()
        })
    };
    let bystander = std::thread::spawn(move || {
        let _ = crate::wait::recv_for(&bystander_rx, Duration::from_secs(30));
    });
    let waiter = std::thread::spawn(move || {
        let _ = crate::wait::recv_for(&rx, Duration::from_secs(10));
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while (waiting(owner) == 0 || waiting(bystander_owner) == 0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let observed = waiting(owner);
    tx.send(1).unwrap();
    waiter.join().unwrap();
    let left = waiting(owner);
    let beside = waiting(bystander_owner);
    bystander_tx.send(()).unwrap();
    bystander.join().unwrap();
    assert_eq!(observed, 1, "wait::recv_for must register an active waiter");
    assert_eq!(left, 0, "wait::recv_for must unregister once the wait ends");
    assert_eq!(beside, 1, "the second waiter must still be waiting");
}

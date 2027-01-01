//! Key-composition and exact-exec staging planner tests.
use super::*;
use std::time::Duration;
use tempfile::tempdir;

/// How long a task is given to *stay blocked* while a guard is held.
///
/// A real assertion: the point is that `clear` has not finished yet. Load only
/// makes it more true, so this stays tight.
const MUST_REMAIN_BLOCKED: Duration = Duration::from_millis(25);

/// How long a task is given to finish once its guard is released.
///
/// Purely a hang detector. Once the blocking guard is gone the work either
/// completes promptly or the handoff is broken and it never completes at all;
/// nothing interesting lives in between, so this is deliberately generous.
/// The 5s values this replaces expired on a loaded runner where this suite
/// took 523s (#1452), while sibling assertions in the same file had already
/// drifted to 30s -- one name instead of three magic numbers.
const HANDOFF_HANG_DETECTOR: Duration = Duration::from_secs(60);

fn h(byte: u8) -> ContentHash {
    ContentHash::from_bytes([byte; 32])
}

fn empty_extra() -> Arc<Vec<u8>> {
    Arc::new(Vec::new())
}

#[tokio::test]
async fn old_exec_persist_completion_preserves_new_same_key_instance() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let permit_count = server.state.persist_semaphore.available_permits();
    let mut blocked = Vec::with_capacity(permit_count);
    for _ in 0..permit_count {
        blocked.push(
            server
                .state
                .persist_semaphore
                .acquire_for(crate::core::wait::PROBE)
                .await,
        );
    }
    let artifact = |value: &[u8]| ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(value.to_vec())),
        }],
        stdout: empty_extra(),
        stderr: empty_extra(),
        exit_code: 0,
    };
    let key = "e".repeat(64);
    let gate = PublicationHandoffGate::new();
    let task_state = Arc::clone(&server.state);
    let task_gate = Arc::clone(&gate);
    let task_key = key.clone();
    let old = artifact(b"old");
    let publisher = tokio::spawn(async move {
        store_exec_artifact_with_handoff_gate(
            &task_state,
            task_key,
            old,
            task_gate,
            crate::core::wait::PROBE,
        )
        .await
    });
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_acquired())
        .await
        .unwrap();
    gate.resume();
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, publisher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let newer = CachedArtifact::from_artifact_data(&artifact(b"new"));
    server.state.artifacts.insert(key.clone(), newer.clone());
    drop(blocked);
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_persisted())
        .await
        .unwrap();
    let current = server.state.artifacts.get(&key).unwrap().clone();
    assert!(
        current.same_instance(&newer),
        "stale completion replaced the newer instance"
    );
    let payloads =
        ensure_payloads_for_materialization(&current, &server.state.artifact_dir, &key).unwrap();
    assert!(matches!(&payloads[0], CachedPayload::Bytes(bytes) if bytes.as_slice() == b"new"));
}

#[tokio::test]
async fn failed_exec_persistence_retains_a_correct_resident_hit() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    // A regular file at the artifact-directory path forces a real I/O failure.
    let artifact_dir = server.state.artifact_dir.as_path();
    std::fs::rename(artifact_dir, temp.path().join("saved-artifacts")).unwrap();
    std::fs::write(artifact_dir, b"not a directory").unwrap();
    let bytes = Arc::new(b"survives failed persistence".to_vec());
    let weak = Arc::downgrade(&bytes);
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(bytes),
        }],
        stdout: empty_extra(),
        stderr: empty_extra(),
        exit_code: 0,
    };
    let key = "d".repeat(64);
    let gate = PublicationHandoffGate::new();
    let task_state = Arc::clone(&server.state);
    let task_gate = Arc::clone(&gate);
    let task_key = key.clone();
    let publisher = tokio::spawn(async move {
        store_exec_artifact_with_handoff_gate(
            &task_state,
            task_key,
            artifact,
            task_gate,
            crate::core::wait::PROBE,
        )
        .await
    });
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_acquired())
        .await
        .unwrap();
    gate.resume();
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, publisher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_persisted())
        .await
        .unwrap();
    assert!(weak.upgrade().is_some());
    let cached = server.state.artifacts.get(&key).unwrap().clone();
    let payloads = ensure_payloads_for_materialization(&cached, artifact_dir, &key).unwrap();
    let destination: NormalizedPath = temp.path().join("restored.bin").into();
    write_payloads_par_observed(
        std::slice::from_ref(&destination),
        &payloads,
        MaterializationMode::Auto,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(destination).unwrap(),
        b"survives failed persistence"
    );
}

/// #1965: disk publication must release the live map's payload ownership.
#[tokio::test]
async fn persisted_exec_releases_resident_bytes_and_serves_disk_hit() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let permit_count = server.state.persist_semaphore.available_permits();
    let mut blocked_persist = Vec::with_capacity(permit_count);
    for _ in 0..permit_count {
        blocked_persist.push(
            server
                .state
                .persist_semaphore
                .acquire_for(crate::core::wait::PROBE)
                .await,
        );
    }
    let bytes = Arc::new(b"durable exec payload".to_vec());
    let weak = Arc::downgrade(&bytes);
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(bytes),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    let key = "c".repeat(64);
    let gate = PublicationHandoffGate::new();
    let publisher_state = Arc::clone(&server.state);
    let publisher_gate = Arc::clone(&gate);
    let publisher_key = key.clone();
    let publisher = tokio::spawn(async move {
        store_exec_artifact_with_handoff_gate(
            &publisher_state,
            publisher_key,
            artifact,
            publisher_gate,
            crate::core::wait::PROBE,
        )
        .await
    });
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_acquired())
        .await
        .unwrap();
    gate.resume();
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, publisher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    {
        let cached = server.state.artifacts.get(&key).unwrap().clone();
        let payloads =
            ensure_payloads_for_materialization(&cached, &server.state.artifact_dir, &key).unwrap();
        assert!(
            matches!(&payloads[0], CachedPayload::Bytes(bytes) if bytes.as_slice() == b"durable exec payload")
        );
        assert!(weak.upgrade().is_some());
    }
    drop(blocked_persist);
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_persisted())
        .await
        .unwrap();
    assert!(
        weak.upgrade().is_none(),
        "published payload bytes remain resident"
    );
    let cached = server.state.artifacts.get(&key).unwrap().clone();
    let payloads =
        ensure_payloads_for_materialization(&cached, &server.state.artifact_dir, &key).unwrap();
    assert!(matches!(payloads[0], CachedPayload::File(_)));
    let destination: NormalizedPath = temp.path().join("restored.bin").into();
    write_payloads_par_observed(
        std::slice::from_ref(&destination),
        &payloads,
        MaterializationMode::Auto,
    )
    .unwrap();
    assert_eq!(std::fs::read(destination).unwrap(), b"durable exec payload");
}

#[tokio::test]
async fn detached_exec_publisher_cannot_resurrect_artifact_after_clear() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let mut server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let index_writer = tokio::spawn(run_index_writer(
        server.index_writer_rx.take().unwrap(),
        Arc::clone(&server.state.artifact_store),
        Arc::clone(&server.state.index_writer_shutdown),
        server
            .state
            .cache_root_lock
            .lease_for(STATE_TIMEOUT)
            .unwrap(),
    ));

    let permit_count = server.state.persist_semaphore.available_permits();
    let mut blocked_persist = Vec::with_capacity(permit_count);
    for _ in 0..permit_count {
        blocked_persist.push(
            server
                .state
                .persist_semaphore
                .acquire_for(crate::core::wait::PROBE)
                .await,
        );
    }
    let key = "9".repeat(64);
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(b"pre-clear artifact".to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    store_exec_artifact(&server.state, key.clone(), artifact, None)
        .await
        .unwrap();

    let clear_state = Arc::clone(&server.state);
    let mut clear =
        tokio::spawn(async move { super::super::handle_clear::handle_clear(&clear_state).await });
    assert!(
        tokio::time::timeout(MUST_REMAIN_BLOCKED, &mut clear)
            .await
            .is_err(),
        "Clear must wait for the detached publisher's pre-spawn guard handoff"
    );

    drop(blocked_persist);
    let response = tokio::time::timeout(HANDOFF_HANG_DETECTOR, clear)
        .await
        .expect("clear never finished after the persist guard was released")
        .unwrap();
    assert!(matches!(response, Response::Cleared { .. }));
    assert!(!server.state.artifacts.contains_key(&key));
    assert!(server.state.artifact_store.get(&key).is_none());
    assert!(!server.state.artifact_dir.join(format!("{key}_0")).exists());

    server.state.index_writer_shutdown.notify_waiters();
    index_writer.await.unwrap();
}

#[tokio::test]
async fn detached_exec_handoff_does_not_reacquire_behind_queued_clear() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let mut server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let index_writer = tokio::spawn(run_index_writer(
        server.index_writer_rx.take().unwrap(),
        Arc::clone(&server.state.artifact_store),
        Arc::clone(&server.state.index_writer_shutdown),
        server
            .state
            .cache_root_lock
            .lease_for(STATE_TIMEOUT)
            .unwrap(),
    ));
    let permit_count = server.state.persist_semaphore.available_permits();
    let mut blocked_persist = Vec::with_capacity(permit_count);
    for _ in 0..permit_count {
        blocked_persist.push(
            server
                .state
                .persist_semaphore
                .acquire_for(crate::core::wait::PROBE)
                .await,
        );
    }
    let key = "a".repeat(64);
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(b"single-guard handoff".to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    let gate = PublicationHandoffGate::new();
    let publisher_state = Arc::clone(&server.state);
    let publisher_gate = Arc::clone(&gate);
    let mut publisher = tokio::spawn(async move {
        store_exec_artifact_with_handoff_gate(
            &publisher_state,
            key,
            artifact,
            publisher_gate,
            crate::core::sync::OPERATION_TIMEOUT,
        )
        .await
    });
    gate.wait_until_acquired().await;

    let clear_state = Arc::clone(&server.state);
    let mut clear =
        tokio::spawn(async move { super::super::handle_clear::handle_clear(&clear_state).await });
    assert!(
        tokio::time::timeout(MUST_REMAIN_BLOCKED, &mut clear)
            .await
            .is_err(),
        "Clear must queue behind the publisher's first read guard"
    );

    gate.resume();
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, &mut publisher)
        .await
        .expect("publisher must transfer its guard instead of reacquiring")
        .unwrap()
        .unwrap();
    drop(blocked_persist);
    tokio::time::timeout(HANDOFF_HANG_DETECTOR, gate.wait_until_persisted())
        .await
        .expect("transferred publication guard must reach persistence completion");
    let response = tokio::time::timeout(HANDOFF_HANG_DETECTOR, clear)
        .await
        .expect("Clear must finish after the transferred publication guard drops")
        .unwrap();
    assert!(matches!(response, Response::Cleared { .. }));

    server.state.index_writer_shutdown.notify_waiters();
    index_writer.await.unwrap();
}

#[tokio::test]
async fn staged_exec_publication_failure_never_inserts_cache_entry() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let first: NormalizedPath = temp.path().join("first.out").into();
    let second: NormalizedPath = temp.path().join("second.out").into();
    std::fs::write(&first, b"first exact output").unwrap();
    std::fs::write(&second, b"second exact output").unwrap();
    let artifact = ArtifactData {
        outputs: vec![
            ArtifactOutput {
                name: "first.out".to_string(),
                payload: ArtifactPayload::Bytes(Arc::new(b"first exact output".to_vec())),
            },
            ArtifactOutput {
                name: "second.out".to_string(),
                payload: ArtifactPayload::Bytes(Arc::new(b"second exact output".to_vec())),
            },
        ],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    let key = "e".repeat(64);
    let fault = StagedFaultGuard::arm(
        &server.state.artifact_dir,
        [StagedFaultPoint::PointerCommit],
    );

    let reason = match store_exec_artifact(
        &server.state,
        key.clone(),
        artifact,
        Some(vec![first, second]),
    )
    .await
    {
        Err(reason) => reason,
        Ok(_) => panic!("publication fault must fail the staged store"),
    };
    assert_eq!(reason, StagedPublishFailure::PointerCommit);
    assert!(!server.state.artifacts.contains_key(&key));
    let staged = server.state.profiler.staged.snapshot();
    assert_eq!(staged.counters["publication_failure"], 1);
    assert_eq!(staged.failures["pointer_commit"], 1);
    fault.assert_all_consumed();
}

#[tokio::test]
async fn staged_exec_publication_failure_salvages_requested_output() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let root = temp.path().join("private-exec");
    std::fs::create_dir_all(&root).unwrap();
    let requested: NormalizedPath = temp.path().join("result.bin").into();
    let staged: NormalizedPath = root.join("result.bin").into();
    std::fs::write(&staged, b"complete exact output").unwrap();
    let plan = ExecStagedPlan {
        root: root.into(),
        rewritten_args: Vec::new(),
        outputs: vec![(requested.clone(), staged.clone())],
    };
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(b"complete exact output".to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    let key = "f".repeat(64);
    let fault = StagedFaultGuard::arm(
        &server.state.artifact_dir,
        [StagedFaultPoint::PointerCommit],
    );
    let reason =
        match store_exec_artifact(&server.state, key.clone(), artifact, Some(vec![staged])).await {
            Err(reason) => reason,
            Ok(_) => panic!("publication fault must fail the staged store"),
        };

    materialize_exec_plan_observed(
        &server.state,
        &plan,
        Some(reason),
        MaterializationMode::Auto,
    )
    .unwrap();
    assert_eq!(std::fs::read(&requested).unwrap(), b"complete exact output");
    assert!(!server.state.artifacts.contains_key(&key));
    let staged = server.state.profiler.staged.snapshot();
    assert_eq!(staged.counters["publication_failure"], 1);
    assert_eq!(staged.counters["salvage_attempt"], 1);
    assert_eq!(staged.counters["salvage_success"], 1);
    assert_eq!(staged.failures["pointer_commit"], 1);
    fault.assert_all_consumed();
}

#[tokio::test]
async fn staged_exec_disk_hit_reports_physical_materialization_tier() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let source: NormalizedPath = temp.path().join("private-result.bin").into();
    std::fs::write(&source, b"persisted exact output").unwrap();
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(b"persisted exact output".to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    let metadata = CachedArtifact::from_artifact_data(&artifact).meta.clone();
    let key = "d".repeat(64);
    let cached = store_exec_artifact(&server.state, key.clone(), artifact, Some(vec![source]))
        .await
        .unwrap()
        .expect("staged stores defer memory visibility until materialization");
    server.state.artifacts.insert(key.clone(), cached);
    server.state.artifacts.remove(&key);
    server.state.artifact_store.insert(&key, &metadata);

    let response = try_exec_cache_hit(
        &server.state,
        &key,
        temp.path(),
        &[NormalizedPath::from("result.bin")],
        ExecOutputStreams::default(),
        MaterializationMode::Auto,
    )
    .await;
    assert!(matches!(
        response,
        Some(Response::GenericToolExecResult { cached: true, .. })
    ));
    assert_eq!(
        std::fs::read(temp.path().join("result.bin")).unwrap(),
        b"persisted exact output"
    );
    let staged = server.state.profiler.staged.snapshot();
    assert_eq!(staged.counters["publication_success"], 1);
    assert_eq!(
        staged.counters["materialize_reflink"]
            + staged.counters["materialize_hardlink_shared"]
            + staged.counters["materialize_copy"],
        1
    );
    assert!(staged.timings_ns.contains_key("hit_materialization"));
}

/// #1215: the exec hit's response bytes must come from the destination we just
/// materialized, not from the cache path.
///
/// The old code read `CachedPayload::File(p)` — a staged generation path —
/// *after* dropping the staged materialization lease. That is the exact
/// resolve-to-materialize race the lease exists to close, and exec was the one
/// delivery path that still had it. Worse, a failed read substituted an empty
/// payload, so a client asking for a cached artifact received **zero bytes
/// reported as a hit**.
///
/// This pins the response against the destination: the bytes the client is
/// handed must equal what actually landed on disk.
#[tokio::test]
async fn exec_hit_response_bytes_come_from_the_materialized_destination() {
    let temp = tempdir().unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let cache_dir: NormalizedPath = temp.path().join("cache").into();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
    let source: NormalizedPath = temp.path().join("private-result.bin").into();
    let expected = b"staged exec payload bytes";
    std::fs::write(&source, expected).unwrap();
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(expected.to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    let metadata = CachedArtifact::from_artifact_data(&artifact).meta.clone();
    let key = "e".repeat(64);
    let cached = store_exec_artifact(&server.state, key.clone(), artifact, Some(vec![source]))
        .await
        .unwrap()
        .expect("staged stores defer memory visibility until materialization");
    server.state.artifacts.insert(key.clone(), cached);
    server.state.artifacts.remove(&key);
    server.state.artifact_store.insert(&key, &metadata);

    let response = try_exec_cache_hit(
        &server.state,
        &key,
        temp.path(),
        &[NormalizedPath::from("result.bin")],
        ExecOutputStreams::default(),
        MaterializationMode::Auto,
    )
    .await;

    let Some(Response::GenericToolExecResult { output_files, .. }) = response else {
        panic!("expected a staged exec hit");
    };
    assert_eq!(output_files.len(), 1);
    let ArtifactPayload::Bytes(bytes) = &output_files[0].payload else {
        panic!("exec replays outputs inline as bytes");
    };
    assert!(
        !bytes.is_empty(),
        "an empty payload reported as a hit is the failure mode this pins: the \
         client would silently receive a zero-byte artifact"
    );
    assert_eq!(
        bytes.as_slice(),
        expected,
        "response bytes must match what was materialized to the destination"
    );
    assert_eq!(
        std::fs::read(temp.path().join("result.bin")).unwrap(),
        expected,
        "and the destination on disk must agree with what the client was told"
    );
}

#[test]
fn primary_key_changes_when_input_hash_changes() {
    let k1 = compose_primary_key(
        &h(1),
        &["--json".into()],
        &[("PATH".into(), "/bin".into())],
        Path::new("/p"),
        true,
        &[("src/a.cpp".into(), h(2))],
        &[],
        &[NormalizedPath::from("out.json")],
        &empty_extra(),
    );
    let k2 = compose_primary_key(
        &h(1),
        &["--json".into()],
        &[("PATH".into(), "/bin".into())],
        Path::new("/p"),
        true,
        &[("src/a.cpp".into(), h(3))],
        &[],
        &[NormalizedPath::from("out.json")],
        &empty_extra(),
    );
    assert_ne!(k1, k2);
}

#[test]
fn primary_key_stable_for_env_order() {
    let k1 = compose_primary_key(
        &h(1),
        &[],
        &[
            ("PATH".into(), "/bin".into()),
            ("LINT_VER".into(), "1".into()),
        ],
        Path::new("/p"),
        true,
        &[],
        &[],
        &[],
        &empty_extra(),
    );
    let k2 = compose_primary_key(
        &h(1),
        &[],
        &[
            ("LINT_VER".into(), "1".into()),
            ("PATH".into(), "/bin".into()),
        ],
        Path::new("/p"),
        true,
        &[],
        &[],
        &[],
        &empty_extra(),
    );
    assert_eq!(k1, k2);
}

#[test]
fn full_key_extends_primary_with_depfile_deps() {
    let primary = compose_primary_key(
        &h(1),
        &[],
        &[],
        Path::new("/p"),
        true,
        &[],
        &[],
        &[],
        &empty_extra(),
    );
    let k_no_deps = compose_full_key(&primary, &[]);
    let k_with = compose_full_key(&primary, &[("h.h".into(), h(9))]);
    // Without deps, full key is *not* equal to primary because of the
    // domain tag — but it must differ from a key with deps.
    assert_ne!(k_no_deps, k_with);
}

#[test]
fn full_key_order_independent_for_dep_pairs() {
    let primary = compose_primary_key(
        &h(1),
        &[],
        &[],
        Path::new("/p"),
        true,
        &[],
        &[],
        &[],
        &empty_extra(),
    );
    let a = vec![("a.h".into(), h(2)), ("b.h".into(), h(3))];
    let b = vec![("b.h".into(), h(3)), ("a.h".into(), h(2))];
    assert_eq!(
        compose_full_key(&primary, &a),
        compose_full_key(&primary, &b)
    );
}

#[test]
fn key_args_filter_drops_matching_args() {
    let filtered = apply_key_args_filter(
        &[
            "compile".into(),
            "--verbose".into(),
            "--no-color".into(),
            "src.cpp".into(),
        ],
        &["^--verbose$".into(), "^--no-color$".into()],
    )
    .unwrap();
    assert_eq!(filtered, vec!["compile".to_string(), "src.cpp".to_string()]);
}

#[test]
fn key_args_filter_invalid_regex_errors() {
    let err = apply_key_args_filter(&["a".into()], &["(".into()]).unwrap_err();
    assert!(err.contains('('));
}

#[test]
fn primary_key_differs_when_scan_changes() {
    let k1 = compose_primary_key(
        &h(1),
        &[],
        &[],
        Path::new("/p"),
        true,
        &[],
        &[("hdr.h".into(), h(7))],
        &[],
        &empty_extra(),
    );
    let k2 = compose_primary_key(
        &h(1),
        &[],
        &[],
        Path::new("/p"),
        true,
        &[],
        &[("hdr.h".into(), h(8))],
        &[],
        &empty_extra(),
    );
    assert_ne!(k1, k2);
}

#[test]
fn exact_exec_planner_rejections_have_stable_reasons() {
    let _staged = crate::daemon::server::tests::staged_env::StagedArtifactsEnvGuard::set("all");
    let temp = tempdir().unwrap();
    assert!(matches!(
        ExecStagedPlan::build(temp.path(), &[], &[], temp.path()),
        StagedPlanOutcome::Unsupported(StagedPlanReason::NoDeclaredOutputs)
    ));

    let first: NormalizedPath = temp.path().join("one/result.bin").into();
    let second: NormalizedPath = temp.path().join("two/result.bin").into();
    assert!(matches!(
        ExecStagedPlan::build(
            temp.path(),
            &[
                first.to_string_lossy().into_owned(),
                second.to_string_lossy().into_owned(),
            ],
            &[first, second],
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::OutputNameCollision)
    ));

    let output: NormalizedPath = temp.path().join("result.bin").into();
    assert!(matches!(
        ExecStagedPlan::build(
            temp.path(),
            &["--output=result.bin".into()],
            &[output],
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::OutputNotInArguments)
    ));
}

#[test]
fn exact_exec_disabled_lane_has_stable_reason() {
    let _staged = crate::daemon::server::tests::staged_env::StagedArtifactsEnvGuard::set("rust");
    let temp = tempdir().unwrap();
    let output: NormalizedPath = temp.path().join("result.bin").into();
    assert!(matches!(
        ExecStagedPlan::build(
            temp.path(),
            &[output.to_string_lossy().into_owned()],
            &[output],
            temp.path(),
        ),
        StagedPlanOutcome::Unsupported(StagedPlanReason::LaneDisabled)
    ));
}

#[tokio::test]
async fn direct_exec_persistence_admission_deadline_releases_publication() {
    crate::test_support::test_timeout(async {
        let directory = tempfile::tempdir().unwrap();
        let server = crate::daemon::server::tests::bind_isolated_server(directory.path());
        let permit_count = server.state.persist_semaphore.available_permits();
        let mut permits = Vec::with_capacity(permit_count);
        for _ in 0..permit_count {
            permits.push(server.state.persist_semaphore.acquire_for(crate::core::wait::PROBE).await);
        }
        let gate = PublicationHandoffGate::new();
        let publisher_state = Arc::clone(&server.state);
        let publisher_gate = Arc::clone(&gate);
        let publisher = tokio::spawn(async move {
            store_exec_artifact_with_handoff_gate(
                &publisher_state, "d".repeat(64),
                ArtifactData {
                    outputs: vec![ArtifactOutput {
                        name: "deadline.bin".into(),
                        payload: ArtifactPayload::Bytes(Arc::new(b"deadline".to_vec())),
                    }],
                    stdout: Arc::new(Vec::new()), stderr: Arc::new(Vec::new()), exit_code: 0,
                },
                publisher_gate, Duration::from_millis(5),
            ).await.unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), gate.wait_until_acquired()).await.unwrap();
        gate.resume();
        tokio::time::timeout(Duration::from_secs(5), publisher).await.unwrap().unwrap();
        let writer = tokio::time::timeout(Duration::from_secs(1),
            server.state.artifact_publication.drain_for(Duration::from_secs(5)),
        ).await;
        let deadline_released_publication = writer.is_ok();
        drop(writer);
        // Drain the baseline too: a failed assertion must leave no queued writer.
        drop(permits);
        tokio::time::timeout(Duration::from_secs(5), gate.wait_until_persisted()).await.unwrap();
        assert!(deadline_released_publication,
            "expired direct exec admission retained publication while capacity remained unavailable");
    }).await;
}

#[tokio::test]
async fn released_root_declines_exec_hit_without_materializing_or_falling_back() {
    crate::test_support::test_timeout(async {
        let temp = tempdir().unwrap();
        let endpoint = crate::ipc::unique_test_endpoint();
        let cache_dir = NormalizedPath::new(temp.path().join("cache"));
        let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
        let key = "9".repeat(64);
        let artifact = ArtifactData {
            outputs: vec![ArtifactOutput {
                name: "result.bin".into(),
                payload: ArtifactPayload::Bytes(Arc::new(b"cached output".to_vec())),
            }],
            stdout: Arc::new(Vec::new()),
            stderr: Arc::new(Vec::new()),
            exit_code: 0,
        };
        server.state.artifacts.insert(key.clone(), CachedArtifact::from_artifact_data(&artifact));
        server.state.cache_root_lock.release();
        let response = try_exec_cache_hit(
            &server.state,
            &key,
            temp.path(),
            &[NormalizedPath::from("result.bin")],
            ExecOutputStreams::default(),
            MaterializationMode::Auto,
        )
        .await;
        assert!(matches!(response, Some(Response::Error { ref message }) if message.contains("cache-root ownership")),
            "released ownership must be a terminal response, not a hit or a soft miss");
        assert!(!temp.path().join("result.bin").exists(), "closed-root work wrote the output");
        assert_eq!(server.state.active_cache_requests(), 0);
    })
    .await;
}

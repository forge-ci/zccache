//! Regression tests for embedded-service flush durability.

use super::super::*;

async fn schedule_blocked_exec_publisher(
    state: &Arc<SharedState>,
    key: &str,
) -> Vec<crate::core::sync::GatePermit> {
    let permit_count = state.persist_semaphore.available_permits();
    let mut blocked = Vec::with_capacity(permit_count);
    for _ in 0..permit_count {
        blocked.push(
            state
                .persist_semaphore
                .acquire_for(crate::core::wait::PROBE)
                .await,
        );
    }
    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "result.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(b"durable before lifecycle return".to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    super::super::handle_exec::store_exec_artifact(state, key.to_string(), artifact, None)
        .await
        .unwrap();
    blocked
}

#[tokio::test(start_paused = true)]
async fn embedded_flush_persists_queued_index_rows_before_returning() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let endpoint = crate::ipc::unique_test_endpoint();
    let daemon = EmbeddedDaemon::start(
        endpoint,
        cache_dir.clone(),
        None,
        MaintenancePolicy::default(),
    )
    .await
    .unwrap();
    let state = Arc::clone(&daemon.state);

    let expected = 37usize;
    for i in 0..expected {
        let key = format!("{i:064x}");
        let meta = synthetic_index_entry(i as u64 + 1);
        assert!(state
            .index_writer_tx
            .send(IndexWriterCommand::Insert(key, meta))
            .is_ok());
    }

    let report = daemon.flush().await;

    assert!(report.pending_writes_drained);
    assert!(report.index_writer_drained);
    assert!(
        report.is_complete(),
        "every durable flush step must complete in the healthy path: {report:?}"
    );
    assert!(report
        .steps
        .iter()
        .all(|step| matches!(step.outcome, FlushStepOutcome::Completed)));
    assert_eq!(
        report.steps.last().map(|step| step.step.as_str()),
        Some("durability_flush")
    );
    assert_eq!(report.artifact_entries, expected as u64);
    assert_eq!(state.artifact_store.len(), expected);

    {
        let kv = state.kv_store().expect("kv open");
        assert_eq!(
            kv.list_artifact_index_entries("default").unwrap().len(),
            expected
        );
    }

    let _ = daemon.shutdown().await;
    let reopened_kv =
        crate::core::kv_store::FjallMetadataStore::open_default(&cache_dir.as_path().join("kv"))
            .unwrap();
    let reopened = crate::artifact::ArtifactStore::load_from_fjall(
        &reopened_kv,
        "default",
        crate::core::config::index_path_from_cache_dir(&cache_dir).as_path(),
    )
    .unwrap();
    assert_eq!(reopened.len(), expected);
}

#[tokio::test]
async fn embedded_flush_waits_for_detached_publisher_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let daemon = Arc::new(
        EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir.clone(),
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap(),
    );
    let key = "7".repeat(64);
    let blocked = schedule_blocked_exec_publisher(&daemon.state, &key).await;

    let flush_daemon = Arc::clone(&daemon);
    let mut flush = tokio::spawn(async move { flush_daemon.flush().await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut flush)
            .await
            .is_err(),
        "flush must wait for a detached publisher scheduled before it"
    );
    drop(blocked);
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), flush)
        .await
        .unwrap()
        .unwrap();
    assert!(report.pending_writes_drained);
    assert!(daemon.state.artifact_store.get(&key).is_some());
    let kv = daemon.state.kv_store().expect("kv open");
    assert!(kv
        .get_artifact_index("default", key.as_bytes())
        .unwrap()
        .is_some());
    let _ = daemon.shutdown().await;
}

#[tokio::test]
async fn embedded_shutdown_waits_for_detached_publisher_before_stopping_writer() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let daemon = Arc::new(
        EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir.clone(),
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap(),
    );
    let key = "8".repeat(64);
    let blocked = schedule_blocked_exec_publisher(&daemon.state, &key).await;

    let shutdown_daemon = Arc::clone(&daemon);
    let mut shutdown = tokio::spawn(async move { shutdown_daemon.shutdown().await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut shutdown)
            .await
            .is_err(),
        "shutdown must wait before stopping the index writer"
    );
    drop(blocked);
    let report = tokio::time::timeout(std::time::Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();
    assert!(report.pending_writes_drained);
    let reopened_kv =
        crate::core::kv_store::FjallMetadataStore::open_default(&cache_dir.as_path().join("kv"))
            .unwrap();
    assert!(reopened_kv
        .get_artifact_index("default", key.as_bytes())
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn publisher_arriving_after_embedded_shutdown_cannot_reopen_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let daemon = Arc::new(
        EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir,
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap(),
    );
    let key = "6".repeat(64);
    let report = daemon.shutdown().await;
    assert!(report.pending_writes_drained);

    let artifact = ArtifactData {
        outputs: vec![ArtifactOutput {
            name: "late.bin".to_string(),
            payload: ArtifactPayload::Bytes(Arc::new(b"must not publish".to_vec())),
        }],
        stdout: Arc::new(Vec::new()),
        stderr: Arc::new(Vec::new()),
        exit_code: 0,
    };
    super::super::handle_exec::store_exec_artifact(&daemon.state, key.clone(), artifact, None)
        .await
        .unwrap();

    assert!(!daemon.state.artifacts.contains_key(&key));
    assert!(daemon.state.artifact_store.get(&key).is_none());
    assert!(!daemon.state.artifact_dir.join(format!("{key}_0")).exists());
}

#[tokio::test]
async fn publisher_queued_behind_shutdown_writer_rechecks_latched_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let daemon = Arc::new(
        EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir,
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap(),
    );
    let shutdown_writer = Arc::clone(&daemon.state.artifact_publication)
        .drain_for(crate::core::sync::OPERATION_TIMEOUT)
        .await;
    let publisher_state = Arc::clone(&daemon.state);
    let mut publisher =
        tokio::spawn(async move { begin_artifact_publication(&publisher_state).await });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut publisher)
            .await
            .is_err(),
        "publisher must queue behind the shutdown writer"
    );

    daemon
        .state
        .shutdown_requested
        .store(true, Ordering::Release);
    drop(shutdown_writer);
    let guard = tokio::time::timeout(std::time::Duration::from_secs(5), publisher)
        .await
        .unwrap()
        .unwrap();
    assert!(guard.is_none(), "queued publisher must re-check shutdown");
    let _ = daemon.shutdown().await;
}

/// #1162 finding 3: persistence used to live only in the explicit
/// `flush()`/`shutdown()` paths, so a host error, early return, or
/// panic-unwind that dropped the handle discarded the index outright — the
/// same end state as SIGKILL, on the primary embedded compile path.
///
/// Dropping without `shutdown()` must still leave a checkpoint on disk.
#[tokio::test]
async fn dropping_without_shutdown_still_checkpoints_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let index_path = crate::core::config::index_path_from_cache_dir(&cache_dir);
    let expected = 12usize;

    {
        let daemon = EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir.clone(),
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap();

        for i in 0..expected {
            daemon
                .state
                .artifact_store
                .insert(&format!("{i:064x}"), &synthetic_index_entry(i as u64 + 1));
        }
        assert_eq!(daemon.state.artifact_store.len(), expected);

        // The whole point: no `shutdown()`, no `flush()` — just drop it, the
        // way a `?` on an error path in the host would.
    }

    let reopened_kv =
        crate::core::kv_store::FjallMetadataStore::open_default(&cache_dir.as_path().join("kv"))
            .expect("drop must leave a readable Fjall KV store behind");
    let reopened = crate::artifact::ArtifactStore::load_from_fjall(
        &reopened_kv,
        "default",
        index_path.as_path(),
    )
    .expect("load index from Fjall");
    assert_eq!(
        reopened.len(),
        expected,
        "dropping the service without shutdown() must still checkpoint the index"
    );
}

/// The drop-time checkpoint must never publish a snapshot it has not finished
/// loading.
///
/// `ArtifactStore::flush` serializes the *entire* in-memory map over
/// `index.bin`. If the on-disk entries have not been merged in yet, flushing
/// replaces a populated index with an empty one — total cache loss, strictly
/// worse than the unshut drop the checkpoint exists to survive.
///
/// `start()` currently awaits every load, so the production path cannot reach
/// this state and no other test can either; that is exactly why the guard
/// needs its own test. The invariant it protects is non-local — the standalone
/// path already opens the index empty and merges it in the background (#784
/// phase 2d), so the day that reaches the embedded service, an ungated flush
/// here would silently destroy the accumulated index.
#[tokio::test]
async fn an_unloaded_checkpoint_leaves_on_disk_state_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let index_path = crate::core::config::index_path_from_cache_dir(&cache_dir);
    let survivors = 7usize;

    // A populated index from a previous, healthy run.
    {
        let daemon = EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir.clone(),
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap();
        for i in 0..survivors {
            daemon
                .state
                .artifact_store
                .insert(&format!("{i:064x}"), &synthetic_index_entry(i as u64 + 1));
        }
        let _ = daemon.shutdown().await;
    }
    {
        let seeded_kv = crate::core::kv_store::FjallMetadataStore::open_default(
            &cache_dir.as_path().join("kv"),
        )
        .expect("seeded kv");
        assert_eq!(
            crate::artifact::ArtifactStore::load_from_fjall(
                &seeded_kv,
                "default",
                index_path.as_path(),
            )
            .expect("seeded index")
            .len(),
            survivors
        );
    }

    // A service whose loads have not landed: its in-memory store is empty and
    // must not be published over the good on-disk one.
    {
        let daemon = EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir.clone(),
            None,
            MaintenancePolicy::default(),
        )
        .await
        .unwrap();
        daemon
            .state
            .artifact_store_loaded
            .store(false, Ordering::Release);
        daemon
            .state
            .dep_graph_load_complete
            .store(false, Ordering::Release);
        daemon
            .state
            .metadata_cache_loaded
            .store(false, Ordering::Release);
        daemon.state.artifact_store.clear();
        assert_eq!(daemon.state.artifact_store.len(), 0);
        // Dropped unshut, so the checkpoint runs — and must decline every write.
    }

    let surviving_kv =
        crate::core::kv_store::FjallMetadataStore::open_default(&cache_dir.as_path().join("kv"))
            .expect("kv must survive an unloaded checkpoint");
    assert_eq!(
        crate::artifact::ArtifactStore::load_from_fjall(
            &surviving_kv,
            "default",
            index_path.as_path(),
        )
        .expect("index must survive an unloaded checkpoint")
        .len(),
        survivors,
        "an unloaded checkpoint must not publish an empty index over a populated one"
    );
}

/// The graceful path must not pay for the backstop: `shutdown()` latches
/// `shutdown_requested` before its final flush, so the drop-time checkpoint
/// skips rather than writing everything a second time.
#[tokio::test]
async fn shutdown_suppresses_the_drop_time_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path());
    let daemon = EmbeddedDaemon::start(
        crate::ipc::unique_test_endpoint(),
        cache_dir.clone(),
        None,
        MaintenancePolicy::default(),
    )
    .await
    .unwrap();
    daemon
        .state
        .artifact_store
        .insert(&format!("{:064x}", 1), &synthetic_index_entry(1));

    let _ = daemon.shutdown().await;
    let state = Arc::clone(&daemon.state);
    drop(daemon);

    assert!(
        state.shutdown_requested.load(Ordering::Acquire),
        "shutdown must latch the flag the drop-time checkpoint gates on"
    );
    let index_path = crate::core::config::index_path_from_cache_dir(&cache_dir);
    let reopened_kv =
        crate::core::kv_store::FjallMetadataStore::open_default(&cache_dir.as_path().join("kv"))
            .unwrap();
    let reopened = crate::artifact::ArtifactStore::load_from_fjall(
        &reopened_kv,
        "default",
        index_path.as_path(),
    )
    .unwrap();
    assert_eq!(reopened.len(), 1, "the graceful flush must still be intact");
}

fn synthetic_index_entry(total_size: u64) -> crate::artifact::ArtifactIndex {
    crate::artifact::ArtifactIndex::new(
        vec!["foo.o".to_string()],
        vec![total_size],
        Vec::new(),
        Vec::new(),
        0,
    )
}

#[tokio::test]
async fn second_clean_embedded_flush_performs_zero_snapshot_rewrites() {
    let tmp = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(tmp.path().join("cache"));
    let work_dir = tmp.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();

    let daemon = EmbeddedDaemon::start_with_maintenance(
        crate::ipc::unique_test_endpoint(),
        cache_dir.clone(),
        None,
        None,
        MaintenancePolicy::default(),
        false,
        None,
    )
    .await
    .unwrap();
    assert!(super::super::embedded_bringup::await_depgraph_load(&daemon.state).await);

    // Dirty all five persisted caches.
    daemon
        .state
        .artifact_store
        .insert(&"a".repeat(64), &synthetic_index_entry(64));

    let tracked = work_dir.join("tracked.h");
    std::fs::write(&tracked, b"tracked").unwrap();
    daemon.state.cache_system.metadata().insert(
        crate::core::NormalizedPath::new(&tracked),
        crate::fscache::FileMetadata {
            mtime: std::time::SystemTime::now(),
            size: 7,
            content_hash: Some([0x22; 32]),
            identity: Default::default(),
            confidence: crate::fscache::Confidence::High,
            last_verified: std::time::Instant::now(),
            hashed_at: None,
        },
    );

    let compiler = work_dir.join("cc");
    std::fs::write(&compiler, b"fake compiler").unwrap();
    daemon
        .state
        .compiler_hash_cache
        .get_or_hash_with(&compiler, |_| Some(crate::hash::hash_bytes(b"cc-id")));

    daemon
        .state
        .system_includes
        .with_for(STATE_TIMEOUT, |includes| {
            includes.insert(
                crate::core::NormalizedPath::new(&compiler),
                vec![crate::core::NormalizedPath::new(&work_dir)],
            );
        })
        .await;

    let source = work_dir.join("main.c");
    std::fs::write(&source, b"int main(void) { return 0; }\n").unwrap();
    daemon
        .state
        .dep_graph
        .load()
        .register(crate::depgraph::CompileContext {
            source_file: source.into(),
            include_search: crate::depgraph::IncludeSearchPaths::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash: crate::hash::hash_bytes(b"cc-id"),
        });

    let first = daemon.flush().await;
    assert!(first.is_complete(), "{first:?}");

    let index_path = crate::core::config::index_path_from_cache_dir(&cache_dir);
    let index_entries_path = index_path.as_path().with_extension("entries");
    let depgraph_path = depgraph_file_path_for_cache_dir(&cache_dir);
    let depgraph_entries_path = depgraph_path.as_path().with_extension("entries");
    let metadata_path = daemon.state.metadata_path.clone();
    let compiler_hash_path = daemon.state.compiler_hash_cache_path.clone();
    let system_includes_path = daemon.state.system_includes_cache_path.clone();

    let kv = daemon
        .state
        .kv_store_if_open()
        .expect("first flush must open and persist to Fjall KV");
    assert!(
        !kv.list_artifact_index_entries("default")
            .unwrap()
            .is_empty(),
        "first flush must persist artifact index in Fjall"
    );
    assert!(
        !kv.list_depgraph_entries("default").unwrap().is_empty(),
        "first flush must persist depgraph in Fjall"
    );
    for kind in [
        crate::core::kv_store::SingletonMetaKind::FscacheMetadata,
        crate::core::kv_store::SingletonMetaKind::CompilerHash,
        crate::core::kv_store::SingletonMetaKind::SystemIncludes,
    ] {
        assert!(
            kv.get_singleton_meta(kind, b"snapshot").unwrap().is_some(),
            "first flush must persist {kind:?} in Fjall"
        );
    }
    assert!(
        !crate::artifact::ArtifactStore::has_persisted_index(index_path.as_path()),
        "KV cutover must not write legacy index.bin"
    );
    assert!(
        !depgraph_path.as_path().exists() && !depgraph_entries_path.exists(),
        "KV cutover must not write legacy depgraph.bin"
    );
    for path in [&metadata_path, &compiler_hash_path, &system_includes_path] {
        assert!(
            !path.as_path().exists(),
            "KV cutover must not write legacy {}",
            path.display()
        );
    }
    let buffered_after_first = kv.buffered_flush_count();
    let sync_after_first = kv.sync_flush_count();

    // Second flush with no intervening mutations must perform zero snapshot rewrites.
    let second = daemon.flush().await;
    assert!(second.is_complete(), "{second:?}");
    assert_eq!(
        kv.buffered_flush_count(),
        buffered_after_first,
        "second clean flush must not perform buffered Fjall writes"
    );
    assert_eq!(
        kv.sync_flush_count(),
        sync_after_first,
        "second clean flush must not perform durable Fjall checkpoints"
    );
    assert!(
        !crate::artifact::ArtifactStore::has_persisted_index(index_path.as_path())
            && !index_entries_path.exists(),
        "second clean flush must not write legacy artifact index"
    );
    assert!(
        !depgraph_path.as_path().exists() && !depgraph_entries_path.exists(),
        "second clean flush must not write legacy depgraph"
    );
    for path in [&metadata_path, &compiler_hash_path, &system_includes_path] {
        assert!(
            !path.as_path().exists(),
            "second clean flush must not write legacy {}",
            path.display()
        );
    }

    let _ = daemon.shutdown().await;
}

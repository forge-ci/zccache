use super::*;

#[test]
fn perf_loaded_staged_reference_refresh_is_bounded() {
    use crate::depgraph::{CompileContext, IncludeSearchPaths, ScanResult};

    let graph = DepGraph::new();
    let mut referenced_key = String::new();
    for i in 0_u64..50_000 {
        let key = graph.register(CompileContext {
            source_file: format!("/source/{i}.c").as_str().into(),
            include_search: IncludeSearchPaths::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash: zccache_hash::hash_bytes(b"test compiler"),
        });
        let artifact = graph
            .update(
                &key,
                ScanResult {
                    resolved: Vec::new(),
                    unresolved: Vec::new(),
                    has_computed: false,
                },
                |_| Some(zccache_hash::hash_bytes(&i.to_le_bytes())),
            )
            .unwrap();
        if i == 0 {
            referenced_key = artifact.hash().to_hex();
        }
    }
    let graph = DepGraph::from_snapshot(graph.to_snapshot());
    assert_eq!(graph.stats().context_count, 50_000);

    let now = SystemTime::now();
    let mut scanned: Vec<_> = (0_u64..20_000)
        .map(|i| {
            let key = if i == 0 {
                referenced_key.clone()
            } else {
                zccache_hash::hash_bytes(&i.to_be_bytes()).to_hex()
            };
            let mut entry = artifact(&key, 4096, now, Duration::ZERO);
            entry.staged = true;
            entry.published_mtime = now;
            entry
        })
        .collect();
    let artifacts = DashMap::new();
    let started = Instant::now();
    let budget = Duration::from_secs(2);
    for (i, batch) in scanned.chunks_mut(20).enumerate() {
        refresh_live_access(batch, &artifacts, &graph, now);
        assert!(
            started.elapsed() < budget,
            "staged refresh exceeded budget after {} artifacts in {:?} (#2305)",
            (i + 1) * 20,
            started.elapsed()
        );
    }
    let plan = plan_maintenance(
        bytes_policy(1),
        MaintenanceKind::Pressure,
        now,
        FilesystemSpace {
            capacity_bytes: 1000 * GIB,
            free_bytes: 500 * GIB,
        },
        &scanned,
        0,
    );
    assert!(scanned[0].recently_published);
    assert_eq!(plan.selected.len(), 19_999);
    assert!(
        started.elapsed() < budget,
        "staged refresh and planning exceeded budget"
    );
    eprintln!(
        "loaded staged refresh and eviction planning (20,000 artifacts): {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn admitted_compiler_can_publish_during_a_maintenance_scan() {
    use crate::daemon::server::compile_resource_gate::{
        acquire_compiler_admission, acquire_resource_admission,
    };
    use crate::daemon::server::persist::{
        persist_staged_artifact_payloads, StagedHookGuard, StagedHookPoint,
    };

    let root = tempfile::tempdir().unwrap();
    let cache_dir: NormalizedPath = root.path().join("cache").into();
    let daemon = Arc::new(
        EmbeddedDaemon::start(
            crate::ipc::unique_test_endpoint(),
            cache_dir.clone(),
            None,
            bytes_policy(1),
        )
        .await
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !full_marker_path(cache_dir.as_path()).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let artifact_dir = daemon.state.artifact_dir.clone();
    let old_path = artifact_dir.join("old.meta");
    std::fs::write(&old_path, vec![0_u8; 4096]).unwrap();
    let hook = StagedHookGuard::arm(old_path.as_path(), StagedHookPoint::ScanEntryListed);
    let maintenance = {
        let daemon = Arc::clone(&daemon);
        tokio::spawn(async move { daemon.maintain_disk(MaintenanceKind::Pressure).await })
    };
    // Let the maintenance task launch its blocking scanner before waiting for
    // the scan hook, even on a single-threaded test runtime.
    let hook = tokio::task::spawn_blocking(move || {
        hook.wait_until_reached_for(Duration::from_secs(5));
        hook
    })
    .await
    .unwrap();

    let key = "a".repeat(64);
    let publication = tokio::time::timeout(Duration::from_secs(2), async {
        let resource = acquire_resource_admission(
            &daemon.state,
            crate::compiler::CompilerFamily::Rustc,
            &[],
            None,
            true,
            None,
        )
        .await
        .unwrap();
        let admission = acquire_compiler_admission(&daemon.state, resource)
            .await
            .unwrap()
            .0;
        assert!(admission.is_exclusive());
        let _resource = admission.release_compiler_slot();
        let _publication = begin_artifact_publication(&daemon.state).await.unwrap();
        persist_staged_artifact_payloads(artifact_dir.as_path(), &key, &[Arc::new(vec![1])])
            .unwrap();
        let meta = ArtifactIndex::new(vec![], vec![], Vec::new(), Vec::new(), 0);
        daemon
            .state
            .artifacts
            .insert(key.clone(), CachedArtifact::from_index(meta));
    })
    .await;
    hook.resume();
    publication.expect("compiler admission and staging must progress while the scan is paused");
    maintenance.await.unwrap().unwrap();
    assert!(!old_path.exists());
    assert!(scan_artifacts(artifact_dir.as_path())
        .unwrap()
        .iter()
        .any(|artifact| artifact.key == key && artifact.staged));
    let _ = daemon.shutdown().await;
}

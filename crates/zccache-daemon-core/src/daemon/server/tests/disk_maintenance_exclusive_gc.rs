//! Stale-checkout GC tests for exclusive full-repo-path artifacts (forge-ci/soldr#4536).

use super::*;

fn seed_artifact(
    artifact_dir: &Path,
    artifacts: &DashMap<String, CachedArtifact>,
    store: &ArtifactStore,
    key: &str,
    output_name: &str,
    last_access: SystemTime,
    exclusive_repo_root: Option<NormalizedPath>,
) {
    let payload_path = artifact_dir.join(format!("{key}_0"));
    std::fs::write(&payload_path, vec![7_u8; 4096]).unwrap();
    let mtime = kernal_api::platform::fs::FileTime::from_system_time(last_access);
    kernal_api::platform::fs::set_file_mtime(&payload_path, mtime).unwrap();

    let mut meta = ArtifactIndex::new(vec![output_name.into()], vec![4096], vec![], vec![], 0);
    meta.stored_at_secs = last_access
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    meta.exclusive_repo_root = exclusive_repo_root;
    artifacts.insert(key.to_string(), CachedArtifact::from_index(meta.clone()));
    store.insert(key, &meta);
}

#[test]
fn pressure_gc_evicts_deleted_checkout_exclusive_artifacts_before_older_shared_portable_artifacts()
{
    let root = tempfile::tempdir().unwrap();
    let artifact_dir = root.path().join("artifacts");
    let live_checkout = root.path().join("live-worktree");
    let deleted_checkout = root.path().join("deleted-worktree");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    std::fs::create_dir_all(&live_checkout).unwrap();
    std::fs::create_dir_all(&deleted_checkout).unwrap();

    let now = SystemTime::now();
    let artifacts = DashMap::new();
    let store = ArtifactStore::open_empty(&root.path().join("index.bin"));

    // 1. `shared-old`: shared portable artifact, accessed 10 days ago (oldest).
    // 2. `live-excl`: exclusive to `live_checkout`, accessed 2 days ago.
    // 3. `stale-excl`: exclusive to `deleted_checkout`, accessed 60s ago (newest).
    seed_artifact(
        &artifact_dir,
        &artifacts,
        &store,
        "shared-old",
        "shared.rlib",
        now - 10 * DAY,
        None,
    );
    seed_artifact(
        &artifact_dir,
        &artifacts,
        &store,
        "live-excl",
        "live.pch",
        now - 2 * DAY,
        Some(NormalizedPath::new(&live_checkout)),
    );
    seed_artifact(
        &artifact_dir,
        &artifacts,
        &store,
        "stale-excl",
        "stale.pch",
        now - Duration::from_secs(60),
        Some(NormalizedPath::new(&deleted_checkout)),
    );

    // Delete the ephemeral worktree from disk before maintenance runs.
    std::fs::remove_dir_all(&deleted_checkout).unwrap();

    // Budget sized so evicting exactly one artifact satisfies the hard-pressure target.
    let scanned = scan_artifacts(&artifact_dir).unwrap();
    let per_artifact = scanned[0].allocated_bytes;
    let budget = per_artifact * 3; // 3 artifacts == budget -> target 80% (<= 2.4 -> evict 1)

    let dep_graph = DepGraph::new();
    let report = maintain_disk_artifacts(MaintenancePass {
        artifact_dir: &artifact_dir,
        artifacts: &artifacts,
        artifact_store: &store,
        index_writer_tx: None,
        dep_graph: &dep_graph,
        pending_write_bytes: 0,
        policy: bytes_policy(budget),
        kind: MaintenanceKind::Pressure,
        environment: &FixedEnvironment {
            now,
            space: FilesystemSpace {
                capacity_bytes: 1000 * GIB,
                free_bytes: 500 * GIB,
            },
        },
        retired_top_level: None,
    })
    .unwrap();

    assert_eq!(report.artifacts_removed, 1);
    assert!(
        !artifacts.contains_key("stale-excl"),
        "exclusive artifact for deleted checkout must be evicted first despite being newest"
    );
    assert!(
        artifacts.contains_key("shared-old"),
        "older shared portable artifact must survive while stale exclusive artifacts are reclaimed"
    );
    assert!(
        artifacts.contains_key("live-excl"),
        "exclusive artifact for still-live checkout must survive"
    );
}

#[test]
fn full_gc_reclaims_deleted_checkout_exclusive_artifacts_without_evicting_shared_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let artifact_dir = root.path().join("artifacts");
    let deleted_checkout = root.path().join("ephemeral-slot-12");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    std::fs::create_dir_all(&deleted_checkout).unwrap();
    std::fs::remove_dir_all(&deleted_checkout).unwrap();

    let now = SystemTime::now();
    let artifacts = DashMap::new();
    let store = ArtifactStore::open_empty(&root.path().join("index.bin"));

    seed_artifact(
        &artifact_dir,
        &artifacts,
        &store,
        "shared-keep",
        "serde.rlib",
        now - DAY,
        None,
    );
    seed_artifact(
        &artifact_dir,
        &artifacts,
        &store,
        "stale-slot",
        "slot.pch",
        now - Duration::from_secs(30),
        Some(NormalizedPath::new(&deleted_checkout)),
    );

    let dep_graph = DepGraph::new();
    let report = maintain_disk_artifacts(MaintenancePass {
        artifact_dir: &artifact_dir,
        artifacts: &artifacts,
        artifact_store: &store,
        index_writer_tx: None,
        dep_graph: &dep_graph,
        pending_write_bytes: 0,
        policy: bytes_policy(10 * GIB),
        kind: MaintenanceKind::Full,
        environment: &FixedEnvironment {
            now,
            space: FilesystemSpace {
                capacity_bytes: 1000 * GIB,
                free_bytes: 500 * GIB,
            },
        },
        retired_top_level: None,
    })
    .unwrap();

    assert_eq!(report.pressure, MaintenancePressure::None);
    assert_eq!(report.artifacts_removed, 1);
    assert_eq!(report.expired_artifacts_removed, 0);
    assert!(!artifacts.contains_key("stale-slot"));
    assert!(artifacts.contains_key("shared-keep"));
}

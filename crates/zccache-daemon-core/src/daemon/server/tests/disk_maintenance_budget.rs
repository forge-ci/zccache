//! zccache#2458: a budget pass ends at 80% of the budget, neither far below
//! it (chasing the free-space reserve) nor far above it (treating cache hits
//! as fresh publications). Sizes are injected or tiny; ages are synthetic.

use super::*;

const MIB: u64 = 1024 * 1024;
const BUDGET: u64 = 342 * MIB;
const HOUR: Duration = Duration::from_secs(60 * 60);

/// A hosted runner: under the 30 GiB recovery reserve, far from critical.
const RUNNER: FilesystemSpace = FilesystemSpace {
    capacity_bytes: 150 * GIB,
    free_bytes: 22 * GIB,
};

/// Oldest first: 300 small objects with a few PCH-sized outputs among them.
fn pch_store(now: SystemTime) -> Vec<DiskArtifact> {
    let pch = [180, 395, 260, 200, 390, 300, 210, 385];
    let mut sizes = Vec::new();
    for large in pch {
        sizes.extend([MIB; 38]);
        sizes.push(large * MIB);
    }
    sizes.extend([MIB; 38]);
    let count = sizes.len();
    sizes
        .into_iter()
        .enumerate()
        .map(|(index, bytes)| {
            let age = HOUR + Duration::from_secs((count - index) as u64);
            artifact(&format!("{index:04}"), bytes, now, age)
        })
        .collect()
}

#[test]
fn issue_2458_budget_pass_stops_at_target_when_free_space_is_only_low() {
    let now = SystemTime::UNIX_EPOCH + 100 * DAY;
    let entries = pch_store(now);
    let plan = plan_maintenance(
        bytes_policy(BUDGET),
        MaintenanceKind::Full,
        now,
        RUNNER,
        &entries,
        0,
    );
    assert_eq!(plan.pressure, MaintenancePressure::Hard);

    let selected: HashSet<&str> = plan.selected.iter().map(String::as_str).collect();
    let kept = || {
        entries
            .iter()
            .filter(|e| !selected.contains(e.key.as_str()))
    };
    let remaining: u64 = kept().map(|e| e.allocated_bytes).sum();
    let target = BUDGET * 80 / 100;
    assert!(remaining <= target, "remaining {remaining} above {target}");
    // Least recently used first, stopping at the first prefix that fits.
    let prefix = entries.len() - kept().count();
    assert!(entries[..prefix]
        .iter()
        .all(|e| selected.contains(e.key.as_str())));
    let last = entries[prefix - 1].allocated_bytes;
    assert!(
        remaining + last > target,
        "overshot by more than one artifact: {remaining}"
    );
}

/// Publish one staged artifact whose files were all written a day ago.
fn publish(root: &Path, artifact_dir: &Path, key: &str) {
    let source = root.join("source");
    std::fs::write(&source, vec![0_u8; 64 * 1024]).unwrap();
    persist_staged_artifact_paths(artifact_dir, key, &[source.into()]).unwrap();
    let day_ago = kernal_api::platform::fs::FileTime::from_system_time(SystemTime::now() - DAY);
    backdate(&artifact_dir.join(".staged-v2"), day_ago);
}

fn backdate(path: &Path, time: kernal_api::platform::fs::FileTime) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            backdate(&entry.unwrap().path(), time);
        }
    }
    kernal_api::platform::fs::set_file_mtime(path, time).unwrap();
}

/// The index row of an artifact whose cache hit at `hit` was checkpointed.
fn touched(hit: SystemTime) -> ArtifactIndex {
    let mut meta = ArtifactIndex::new(
        vec!["out.gch".into()],
        vec![64 * 1024],
        Vec::new(),
        Vec::new(),
        0,
    );
    meta.stored_at_secs = hit
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    meta
}

fn run_pass(
    artifact_dir: &Path,
    artifacts: &DashMap<String, CachedArtifact>,
    store: &ArtifactStore,
    dep_graph: &DepGraph,
    now: SystemTime,
) -> DiskMaintenanceReport {
    maintain_disk_artifacts(MaintenancePass {
        artifact_dir,
        artifacts,
        artifact_store: store,
        index_writer_tx: None,
        dep_graph,
        pending_write_bytes: 0,
        policy: bytes_policy(1),
        kind: MaintenanceKind::Full,
        environment: &FixedEnvironment { now, space: RUNNER },
        retired_top_level: None,
    })
    .unwrap()
}

#[test]
fn issue_2458_a_checkpointed_hit_is_not_a_fresh_publication() {
    let root = tempfile::tempdir().unwrap();
    let artifact_dir = root.path().join("artifacts");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    let key = "a".repeat(64);
    publish(root.path(), &artifact_dir, &key);
    // Published a day ago, hit ten seconds ago by the previous daemon.
    let now = SystemTime::now();
    let meta = touched(now - Duration::from_secs(10));
    let artifacts = DashMap::new();
    artifacts.insert(key.clone(), CachedArtifact::from_index(meta.clone()));
    let store = ArtifactStore::open_empty(&root.path().join("index.bin"));
    store.insert(&key, &meta);

    let report = run_pass(&artifact_dir, &artifacts, &store, &DepGraph::new(), now);

    assert_eq!(report.artifacts_removed, 1);
    assert_eq!(report.usage_after_bytes, 0);
    assert!(store.get(&key).is_none(), "index entry outlived its files");
    assert!(artifacts.is_empty());
}

#[test]
fn issue_2458_referenced_recent_hit_is_evicted_by_the_commit_too() {
    let root = tempfile::tempdir().unwrap();
    let artifact_dir = root.path().join("artifacts");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    let dep_graph = DepGraph::new();
    let context = dep_graph.register(CompileContext {
        source_file: "/src/pch.h".into(),
        include_search: Default::default(),
        defines: Vec::new(),
        undefines: Vec::new(),
        flags: Vec::new(),
        force_includes: Vec::new(),
        unknown_flags: Vec::new(),
        compiler_hash: crate::hash::hash_bytes(b"compiler"),
    });
    let scan = crate::depgraph::ScanResult {
        resolved: Vec::new(),
        unresolved: Vec::new(),
        has_computed: false,
    };
    let key = dep_graph
        .update(&context, scan, |_| Some(crate::hash::hash_bytes(b"source")))
        .unwrap()
        .hash()
        .to_hex();
    publish(root.path(), &artifact_dir, &key);
    // Hit by this daemon just before the pass; the plan and the commit's
    // re-check must agree that a hit is not a publication.
    let now = SystemTime::now();
    let meta = touched(now);
    let artifacts = DashMap::new();
    let cached = CachedArtifact::from_index(meta.clone());
    cached.record_access(std::time::Instant::now());
    artifacts.insert(key.clone(), cached);
    let store = ArtifactStore::open_empty(&root.path().join("index.bin"));
    store.insert(&key, &meta);

    let report = run_pass(&artifact_dir, &artifacts, &store, &dep_graph, now);

    assert_eq!(report.artifacts_removed, 1);
    assert_eq!(report.usage_after_bytes, 0);
}

#[test]
fn issue_2458_fresh_publications_are_reported_and_taken_by_the_next_pass() {
    let root = tempfile::tempdir().unwrap();
    let artifact_dir = root.path().join("artifacts");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    let key = "a".repeat(64);
    let source = root.path().join("source");
    std::fs::write(&source, vec![0_u8; 64 * 1024]).unwrap();
    persist_staged_artifact_paths(&artifact_dir, &key, &[source.into()]).unwrap();
    let now = SystemTime::now();
    let meta = touched(now);
    let artifacts = DashMap::new();
    artifacts.insert(key.clone(), CachedArtifact::from_index(meta.clone()));
    let store = ArtifactStore::open_empty(&root.path().join("index.bin"));
    store.insert(&key, &meta);
    let dep_graph = DepGraph::new();

    let held = run_pass(&artifact_dir, &artifacts, &store, &dep_graph, now);
    assert_eq!(held.artifacts_removed, 0);
    assert!(held.protected_bytes > 0);
    assert_eq!(held.protected_bytes, held.usage_after_bytes);
    assert!(store.get(&key).is_some());

    let later = run_pass(&artifact_dir, &artifacts, &store, &dep_graph, now + HOUR);
    assert_eq!(later.artifacts_removed, 1);
    assert_eq!((later.usage_after_bytes, later.protected_bytes), (0, 0));
}

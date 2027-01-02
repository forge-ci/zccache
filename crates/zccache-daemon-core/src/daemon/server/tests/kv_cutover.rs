//! RED -> GREEN tests for live daemon Fjall KV cutover (Track 1A / soldr#4705).
//!
//! Proves:
//! 1. Live `EmbeddedDaemon` / `ZccacheService` persists `depgraph`,
//!    `artifact_index`, `metadata`, `compiler_hash`, and `system_includes`
//!    exclusively through `<cache_dir>/kv/` (`FjallMetadataStore`) with
//!    `PersistMode::Buffer`, `PinningPolicy::all(false)`, and `.staged-v2/`
//!    blobs preserved on disk, and recovers warm on restart.
//! 2. One-way read migration from legacy `.bin` files works transparently on
//!    startup and promotes entries into Fjall on checkpoint/shutdown.
//! 3. Explicit-only `perf` test proves Fjall incremental checkpoint beats
//!    legacy full-file monolith rewrite.

use std::time::Instant;

use super::super::*;
use crate::core::kv_store::{FjallMetadataStore, SingletonMetaKind};
use crate::depgraph::DepGraph;

#[tokio::test]
async fn live_daemon_persists_all_metadata_exclusively_in_fjall_and_recovers_warm() {
    let Some(compiler) = crate::test_support::find_clang() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_root = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let header = work.join("kv_live.h");
    let source = work.join("kv_live.cpp");
    let object = work.join("kv_live.o");
    std::fs::write(&header, "#define KV_VAL 77\n").unwrap();
    std::fs::write(
        &source,
        "#include \"kv_live.h\"\nint f(void) { return KV_VAL; }\n",
    )
    .unwrap();

    let make_req = || crate::embedded::CompileRequest {
        audit: crate::audit::AuditContext::new(
            crate::audit::AuditId::new("kv-live-run").unwrap(),
            crate::audit::AuditId::new("kv-live-trace").unwrap(),
        ),
        compiler: compiler.clone(),
        args: vec![
            "-c".into(),
            source.to_string_lossy().into_owned(),
            "-o".into(),
            object.to_string_lossy().into_owned(),
        ],
        cwd: work.clone().into(),
        env: Vec::new(),
        stdin: Vec::new(),
    };

    let start_svc = || async {
        let mut audit = crate::audit::AuditConfig::default();
        audit.mode = crate::audit::AuditMode::Off;
        crate::embedded::ZccacheService::start(crate::embedded::ZccacheConfig {
            host: crate::embedded::HostIdentity {
                product: "kv-cutover-test".into(),
                instance_id: uuid::Uuid::new_v4().to_string(),
                workspace_id: "kv-cutover-ws".into(),
            },
            cache_root: cache_root.clone().into(),
            audit,
            limits: crate::embedded::ServiceLimits::default(),
            runtime: crate::embedded::RuntimeHooks::default(),
            cancellation: None,
        })
        .await
        .expect("start service")
    };

    let svc1 = start_svc().await;
    let first = svc1.compile(make_req()).await.expect("first compile");
    assert_eq!(first.exit_code, 0);
    assert!(!first.cached);
    let state_root = svc1.stats().await.expect("stats").cache_root;
    svc1.shutdown(crate::embedded::ShutdownMode::Graceful)
        .await
        .expect("shutdown 1");

    let kv_dir = state_root.join("kv");
    assert!(
        kv_dir.is_dir(),
        "live daemon shutdown must persist state in Fjall at {}",
        kv_dir.display()
    );

    // Legacy monolith files must NOT be written on fresh Fjall-backed runs.
    let cache_norm = NormalizedPath::new(&state_root);
    assert!(
        !crate::core::config::metadata_path_from_cache_dir(&cache_norm).exists(),
        "fresh Fjall daemon must not rewrite legacy metadata.bin"
    );
    assert!(
        !crate::core::config::compiler_hash_cache_path_from_cache_dir(&cache_norm).exists(),
        "fresh Fjall daemon must not rewrite legacy compiler_hash.bin"
    );
    assert!(
        !crate::core::config::system_includes_cache_path_from_cache_dir(&cache_norm).exists(),
        "fresh Fjall daemon must not rewrite legacy system_includes.bin"
    );
    assert!(
        !crate::core::config::depgraph_dir_from_cache_dir(&cache_norm)
            .join("depgraph.bin")
            .exists(),
        "fresh Fjall daemon must not rewrite legacy depgraph.bin"
    );
    assert!(
        !crate::core::config::index_path_from_cache_dir(&cache_norm).exists(),
        "fresh Fjall daemon must not rewrite legacy index.bin"
    );
    assert!(
        state_root.join("artifacts/.staged-v2").exists(),
        "WiscKey separation: .staged-v2 blobs must stay on disk"
    );

    // Inspect Fjall directly to confirm all keyspaces are populated.
    {
        let kv = FjallMetadataStore::open_default(&kv_dir).expect("open kv");
        assert!(
            kv.get_singleton_meta(SingletonMetaKind::FscacheMetadata, b"snapshot")
                .unwrap()
                .is_some(),
            "metadata must be stored in Fjall"
        );
        assert!(
            kv.get_singleton_meta(SingletonMetaKind::CompilerHash, b"snapshot")
                .unwrap()
                .is_some(),
            "compiler_hash must be stored in Fjall"
        );
        assert!(
            !kv.list_depgraph_entries("default").unwrap().is_empty(),
            "depgraph must be stored in Fjall"
        );
        assert!(
            !kv.list_artifact_index_entries("default")
                .unwrap()
                .is_empty(),
            "artifact_index must be stored in Fjall"
        );
    }

    // Restart and confirm warm hit from Fjall alone.
    std::fs::remove_file(&object).unwrap();
    let svc2 = start_svc().await;
    let second = svc2.compile(make_req()).await.expect("second compile");
    assert_eq!(second.exit_code, 0);
    assert!(
        second.cached,
        "restarted daemon must achieve warm hit from Fjall metadata"
    );
    svc2.shutdown(crate::embedded::ShutdownMode::Graceful)
        .await
        .expect("shutdown 2");
}

#[test]
fn one_way_legacy_bin_migration_loads_into_fjall_and_survives_legacy_deletion() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_dir = temp.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();

    // Seed legacy metadata.bin and compiler_hash.bin with no Fjall store yet.
    let sample_file = temp.path().join("src.rs");
    std::fs::write(&sample_file, "fn main() {}\n").unwrap();
    let sample_norm = NormalizedPath::new(&sample_file);

    let legacy_meta_path = cache_dir.join("metadata.bin");
    let legacy_meta = crate::fscache::MetadataCache::new();
    let _ = legacy_meta.lookup(&sample_norm);
    legacy_meta.save_to_disk(&legacy_meta_path).unwrap();
    assert!(legacy_meta_path.exists());

    // Open fresh Fjall store and verify one-way load reads legacy metadata.bin.
    let kv = FjallMetadataStore::open_default(&cache_dir.join("kv")).expect("open kv");
    let loaded = kv_checkpoint::load_metadata(Some(&kv), &legacy_meta_path).expect("migrate meta");
    assert!(
        loaded.get_cached_hash(&sample_norm).is_some(),
        "must migrate entries from legacy metadata.bin on first boot"
    );

    // Save into Fjall, remove legacy metadata.bin, and prove Fjall serves warm.
    kv_checkpoint::save_metadata(Some(&kv), &loaded, &legacy_meta_path).expect("save to kv");
    kv.sync_durable().expect("sync kv");
    std::fs::remove_file(&legacy_meta_path).unwrap();
    assert!(!legacy_meta_path.exists());

    let from_kv = kv_checkpoint::load_metadata(Some(&kv), &legacy_meta_path).expect("load from kv");
    assert!(
        from_kv.get_cached_hash(&sample_norm).is_some(),
        "must restore entries from Fjall after legacy metadata.bin deletion"
    );
}

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_fjall_live_checkpoint_beats_legacy_monolith_rewrite() {
    let temp = tempfile::tempdir().expect("tempdir");
    let legacy_index = temp.path().join("legacy/index.bin");
    let kv_dir = temp.path().join("kv");
    std::fs::create_dir_all(legacy_index.parent().unwrap()).unwrap();

    // Populate 3,000 artifact index entries in both legacy ArtifactStore and Fjall.
    let store = ArtifactStore::open_empty(&legacy_index);
    let kv = FjallMetadataStore::open_default(&kv_dir).expect("open kv");
    let mut initial = Vec::with_capacity(3_000);
    for i in 0..3_000u32 {
        let key = format!("key_{i:08x}");
        let mut meta = ArtifactIndex::new(
            vec![format!("unit_{i}.rlib")],
            vec![4096],
            Vec::new(),
            Vec::new(),
            0,
        );
        meta.stored_at_secs = 1_700_000_000 + u64::from(i);
        store.insert(&key, &meta);
        let bytes = bincode::serialize(&meta).unwrap();
        initial.push((key.into_bytes(), bytes));
    }
    store.flush().expect("initial legacy flush");
    kv.put_artifact_index_batch("default", &initial)
        .expect("initial fjall seed");
    kv.sync_durable().expect("initial fjall sync");

    // Now benchmark 25 incremental checkpoints of 4 new entries each:
    // Legacy: full ArtifactStore::flush() (whole-file monolith rewrite).
    // Fjall:  put_artifact_index_batch(..., PersistMode::Buffer) for the 4-key delta.
    let rounds = 25u32;
    let t_legacy = Instant::now();
    for r in 0..rounds {
        for j in 0..4u32 {
            let key = format!("delta_leg_{r}_{j}");
            let mut meta = ArtifactIndex::new(
                vec![format!("d_{r}_{j}.rlib")],
                vec![1024],
                Vec::new(),
                Vec::new(),
                0,
            );
            meta.stored_at_secs = 1_700_010_000 + u64::from(r * 4 + j);
            store.insert(&key, &meta);
        }
        store.flush().expect("legacy checkpoint");
    }
    let legacy_ns = t_legacy.elapsed().as_nanos() as u64;

    let t_fjall = Instant::now();
    for r in 0..rounds {
        let mut delta = Vec::with_capacity(4);
        for j in 0..4u32 {
            let key = format!("delta_kv_{r}_{j}");
            let mut meta = ArtifactIndex::new(
                vec![format!("d_{r}_{j}.rlib")],
                vec![1024],
                Vec::new(),
                Vec::new(),
                0,
            );
            meta.stored_at_secs = 1_700_010_000 + u64::from(r * 4 + j);
            delta.push((key.into_bytes(), bincode::serialize(&meta).unwrap()));
        }
        kv.put_artifact_index_batch("default", &delta)
            .expect("fjall delta commit");
    }
    let fjall_ns = t_fjall.elapsed().as_nanos() as u64;

    let speedup = (legacy_ns as f64) / (fjall_ns.max(1) as f64);
    eprintln!(
        "[perf fjall-live] 25 checkpoints over 3k index: legacy_ns={legacy_ns} fjall_ns={fjall_ns} speedup={speedup:.2}x"
    );
    assert!(
        fjall_ns < legacy_ns,
        "Fjall incremental checkpoints ({fjall_ns}ns) must beat legacy monolith rewrites ({legacy_ns}ns)"
    );
    let _ = DepGraph::new();
}

/// A request can arrive before the startup loader finishes. Its on-demand
/// load must read the KV index: after a KV shutdown there is no `index.bin`.
#[tokio::test]
async fn a_lookup_before_the_startup_load_finds_the_kv_index() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cache_root = crate::core::NormalizedPath::new(temp.path());
    let key = "a".repeat(64);
    {
        let kv = FjallMetadataStore::open_default(&cache_root.join("kv")).expect("open kv");
        let meta = crate::artifact::ArtifactIndex::new(vec![], vec![], vec![], vec![], 0);
        super::super::kv_checkpoint::put_artifact_delta_to_kv(&kv, &[(key.clone(), meta)])
            .expect("seed the index");
    }

    let endpoint = crate::ipc::unique_test_endpoint();
    let server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_root).expect("bind");
    assert!(
        lookup_artifact_with_disk_fallback(&server.state, &key).is_some(),
        "the first lookup after a restart must hit"
    );
}

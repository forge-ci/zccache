use super::*;

#[test]
fn fifty_thousand_depgraph_entries_stay_under_1_2x_amplification_with_buffer_mode_and_no_pinning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = FjallStoreConfig {
        cache_size_bytes: 8 * 1024 * 1024,
        ..FjallStoreConfig::default()
    };
    let store = FjallMetadataStore::open(dir.path(), cfg).expect("open fjall");

    // Pinning policy must disable index + filter pinning so memory stays inside cache_size.
    let opts = bounded_keyspace_options();
    assert_eq!(opts.index_block_pinning_policy, PinningPolicy::all(false));
    assert_eq!(opts.filter_block_pinning_policy, PinningPolicy::all(false));
    assert_eq!(store.cache_capacity_bytes(), 8 * 1024 * 1024);

    // Write 50,000 depgraph entries in batches using PersistMode::Buffer (0 hot-path fsync).
    const TOTAL: usize = 50_000;
    const BATCH: usize = 1_000;
    let mut raw_payload_bytes: u64 = 0;
    for chunk in 0..(TOTAL / BATCH) {
        let mut batch = Vec::with_capacity(BATCH);
        for i in 0..BATCH {
            let idx = chunk * BATCH + i;
            let key = format!("ctx-{idx:08}-{}", "a".repeat(20)).into_bytes();
            let val = format!(
                "source=/workspace/crates/crate_{}/src/mod_{}.rs;deps=lib_{};ver={idx}",
                idx % 200,
                idx % 50,
                idx % 64
            )
            .into_bytes();
            raw_payload_bytes += (key.len() + val.len()) as u64;
            batch.push((key, val));
        }
        store
            .put_depgraph_batch("https://github.com/forge-ci/soldr.git", &batch)
            .expect("put batch");
    }

    assert_eq!(
        store.sync_flush_count(),
        0,
        "hot-path writes must use PersistMode::Buffer with 0 fsyncs"
    );
    assert!(store.buffered_flush_count() >= (TOTAL / BATCH) as u64);

    // Idle checkpoint rotates memtables into compressed LZ4 SSTables and drops journal duplication.
    assert!(store.checkpoint_idle(0).expect("idle checkpoint"));
    assert_eq!(store.sync_flush_count(), 1);
    assert!(
        store.cache_usage_bytes() <= store.cache_capacity_bytes(),
        "block cache usage ({}) must stay bounded by cache_size ({})",
        store.cache_usage_bytes(),
        store.cache_capacity_bytes()
    );

    let on_disk = store.keyspaces_disk_space_bytes();
    let amplification = (on_disk as f64) / (raw_payload_bytes as f64);
    assert!(
        on_disk > 0 && amplification < 1.2,
        "expected <1.2x on-disk SSTable amplification (raw={raw_payload_bytes}, sst_disk={on_disk}, ratio={amplification:.3}x)"
    );
    assert_eq!(
        store.journal_count(),
        1,
        "sealed journals must be reclaimed after idle checkpoint (no 2x journal duplication)"
    );

    // Reopen cleanly and spot-check entries.
    drop(store);
    let reopened = FjallMetadataStore::open(dir.path(), cfg).expect("reopen");
    let first = reopened
        .get_depgraph_entry(
            "https://github.com/forge-ci/soldr.git",
            format!("ctx-{:08}-{}", 0, "a".repeat(20)).as_bytes(),
        )
        .expect("get 0");
    let last = reopened
        .get_depgraph_entry(
            "https://github.com/forge-ci/soldr.git",
            format!("ctx-{:08}-{}", TOTAL - 1, "a".repeat(20)).as_bytes(),
        )
        .expect("get last");
    assert!(first.is_some());
    assert!(last.is_some());
}

#[test]
fn per_repo_isolation_ram_residency_single_repo_snapshot_and_psi_eviction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = FjallMetadataStore::open_default(dir.path()).expect("open");

    let repo_a = "https://github.com/forge-ci/repo-a.git";
    let repo_b = "https://github.com/forge-ci/repo-b.git";

    // Populate Repo A, Repo B, and shared portable_deps.
    store
        .put_depgraph_entry(repo_a, b"ctx-a1", b"val-a1")
        .expect("a dg");
    store
        .put_artifact_index(repo_a, b"art-a1", b"idx-a1")
        .expect("a idx");
    store
        .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"serde-ctx", b"serde-val")
        .expect("portable serde");
    store
        .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"unused-ctx", b"unused-val")
        .expect("portable unused");
    store
        .put_artifact_index(PORTABLE_DEPS_NAMESPACE, b"serde-art", b"serde-idx")
        .expect("portable serde art");

    // Compiling Repo B must NOT evict Repo A's hot shard within budget.
    store
        .put_depgraph_entry(repo_b, b"ctx-b1", b"val-b1")
        .expect("b dg");
    store
        .put_artifact_index(repo_b, b"art-b1", b"idx-b1")
        .expect("b idx");
    assert!(
        store.is_repo_resident(repo_a),
        "compiling Repo B must not evict Repo A within budget"
    );
    assert!(store.is_repo_resident(repo_b));

    // Export Repo A snapshot with only referenced portable keys.
    let snap = store
        .export_repo_snapshot(repo_a, &[b"serde-ctx"], &[b"serde-art"])
        .expect("export repo A");
    assert_eq!(
        snap.depgraph_entries,
        vec![(b"ctx-a1".to_vec(), b"val-a1".to_vec())]
    );
    assert_eq!(
        snap.artifact_index_entries,
        vec![(b"art-a1".to_vec(), b"idx-a1".to_vec())]
    );
    assert_eq!(
        snap.portable_depgraph_entries,
        vec![(b"serde-ctx".to_vec(), b"serde-val".to_vec())]
    );
    assert_eq!(
        snap.portable_artifact_index_entries,
        vec![(b"serde-art".to_vec(), b"serde-idx".to_vec())]
    );

    // Import into a brand-new store: Repo A + referenced portable keys exist; Repo B & unused portable absent.
    let dst_dir = tempfile::tempdir().expect("dst");
    let dst = FjallMetadataStore::open_default(dst_dir.path()).expect("open dst");
    let receipt = dst.import_repo_snapshot(&snap).expect("import");
    assert_eq!(receipt.repo_depgraph_entries, 1);
    assert_eq!(receipt.portable_depgraph_entries, 1);
    assert_eq!(
        dst.get_depgraph_entry(repo_a, b"ctx-a1").expect("get a"),
        Some(b"val-a1".to_vec())
    );
    assert_eq!(
        dst.get_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"serde-ctx")
            .expect("get serde"),
        Some(b"serde-val".to_vec())
    );
    assert_eq!(
        dst.get_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"unused-ctx")
            .expect("get unused"),
        None
    );
    assert_eq!(
        dst.get_depgraph_entry(repo_b, b"ctx-b1").expect("get b"),
        None
    );

    // Under PSI pressure while Repo B is active, coldest Repo A shard is evicted whole.
    let evicted = store.evict_coldest_repo_shard(Some(repo_b));
    assert_eq!(evicted.as_deref(), Some("github.com/forge-ci/repo-a"));
    assert!(!store.is_repo_resident(repo_a));
    assert!(store.is_repo_resident(repo_b));
}

#[test]
fn crash_crc_tail_truncation_recovers_cleanly_and_folds_rust_lib_meta_with_zero_loose_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let kv_dir = dir.path().join("kv");
    let legacy_loose_dir = dir.path().join("rust-library-metadata-v1");

    {
        let store = FjallMetadataStore::open_default(&kv_dir).expect("open");
        // Fold 500 rust-library-metadata-v1 entries into KV (0 loose files).
        for i in 0..500u32 {
            let key = format!("compiler-{i:04}-lib-{i:04}");
            let body = format!("Crate info:\nname crate_{i}\nhash {i:032x}\ntriple x86_64\n");
            store.put_rust_lib_meta(&key, &body).expect("put lib meta");
        }
        store
            .put_singleton_meta(SingletonMetaKind::FscacheMetadata, b"root", b"fscache-v1")
            .expect("fscache");
        store
            .put_singleton_meta(SingletonMetaKind::CompilerHash, b"rustc", b"hash-v1")
            .expect("compiler_hash");
        store
            .put_singleton_meta(SingletonMetaKind::SystemIncludes, b"sys", b"inc-v1")
            .expect("system_includes");
        store.flush_buffered().expect("buffer flush");
        // Simulate abrupt crash without calling sync_durable() by dropping here,
        // then appending torn partial garbage bytes to the newest journal file.
    }

    assert!(
        !legacy_loose_dir.exists(),
        "rust-library-metadata-v1 must not create loose .ls files on disk"
    );

    // Append partial/corrupt torn-write tail to journal file to simulate mid-write SIGKILL.
    let journals_dir = kv_dir.join("journals");
    if journals_dir.is_dir() {
        let mut newest: Option<NormalizedPath> = None;
        for entry in std::fs::read_dir(&journals_dir)
            .expect("read journals")
            .flatten()
        {
            let p = entry.path();
            if p.is_file() {
                newest = Some(NormalizedPath::new(p));
            }
        }
        if let Some(jpath) = newest {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(jpath.as_path())
                .expect("open journal");
            // Half-written torn record bytes (invalid CRC tail).
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03])
                .expect("append torn tail");
        }
    }

    // Reopen must recover cleanly via CRC tail truncation without OOM or error!
    let recovered = FjallMetadataStore::open_default(&kv_dir).expect("recover after torn tail");
    assert!(
        recovered
            .get_rust_lib_meta("compiler-0000-lib-0000")
            .expect("get 0")
            .is_some(),
        "committed entries before torn tail must survive recovery"
    );
    assert!(recovered
        .get_rust_lib_meta("compiler-0499-lib-0499")
        .expect("get 499")
        .is_some());
    assert_eq!(
        recovered
            .get_singleton_meta(SingletonMetaKind::FscacheMetadata, b"root")
            .expect("get fscache"),
        Some(b"fscache-v1".to_vec())
    );
    assert_eq!(
        recovered
            .get_singleton_meta(SingletonMetaKind::CompilerHash, b"rustc")
            .expect("get compiler hash"),
        Some(b"hash-v1".to_vec())
    );
    assert_eq!(
        recovered
            .get_singleton_meta(SingletonMetaKind::SystemIncludes, b"sys")
            .expect("get system includes"),
        Some(b"inc-v1".to_vec())
    );
}

//! Output-mode persistence and migration from pre-mode index snapshots.

use super::*;

#[test]
fn output_modes_survive_index_roundtrip() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.bin");
    let store = ArtifactStore::open(&path).unwrap();
    let mut meta = ArtifactIndex::new(
        vec!["app".into(), "app.debug".into()],
        vec![10, 20],
        Vec::new(),
        Vec::new(),
        0,
    );
    meta.output_modes = vec![0o751, 0o640];
    store.insert("link", &meta);
    store.flush().unwrap();
    let reopened = ArtifactStore::open(&path).unwrap();
    assert_eq!(
        reopened.get("link").unwrap().output_modes,
        vec![0o751, 0o640]
    );
}

#[test]
fn pre_mode_index_preserves_verdicts_and_multiple_rows() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.bin");
    let rows: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|key| {
            (
                key.to_string(),
                LegacyVerdictArtifactIndex {
                    output_names: Arc::from(vec!["foo.o".to_string()]),
                    output_sizes: vec![4],
                    stdout: Arc::new(Vec::new()),
                    stderr: Arc::new(Vec::new()),
                    exit_code: 0,
                    total_size: 4,
                    stored_at_secs: 42,
                    rustc_verdicts: BTreeMap::from([(
                        "lint".to_string(),
                        ArtifactVerdict {
                            stdout: Arc::new(Vec::new()),
                            stderr: Arc::new(b"lint diagnostic".to_vec()),
                            exit_code: 1,
                        },
                    )]),
                },
            )
        })
        .collect();
    std::fs::write(&path, bincode::serialize(&rows).unwrap()).unwrap();
    let store = ArtifactStore::open(&path).unwrap();
    for key in ["first", "second"] {
        let meta = store.get(key).unwrap();
        assert!(meta.output_modes.is_empty());
        assert!(meta.exclusive_repo_root.is_none());
        assert_eq!(meta.rustc_verdicts["lint"].exit_code, 1);
        assert_eq!(meta.total_size, 4);
    }
}

#[test]
fn exclusive_repo_root_survives_index_and_incremental_roundtrip() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.bin");
    let checkout = NormalizedPath::new(temp.path().join("worktree-a"));
    let store = ArtifactStore::open_empty(&path);
    let mut path_bound = ArtifactIndex::new(vec!["pch.pch".into()], vec![64], vec![], vec![], 0);
    path_bound.exclusive_repo_root = Some(checkout.clone());
    let portable = ArtifactIndex::new(vec!["lib.rlib".into()], vec![128], vec![], vec![], 0);
    store.insert("bound", &path_bound);
    store.insert("portable", &portable);
    store.flush_incremental().unwrap();

    let reopened = ArtifactStore::open(&path).unwrap();
    assert_eq!(
        reopened.get("bound").unwrap().exclusive_repo_root,
        Some(checkout.clone())
    );
    assert_eq!(reopened.get("portable").unwrap().exclusive_repo_root, None);

    reopened.flush().unwrap();
    let reopened_checkpoint = ArtifactStore::open(&path).unwrap();
    assert_eq!(
        reopened_checkpoint
            .get("bound")
            .unwrap()
            .exclusive_repo_root,
        Some(checkout)
    );
    assert_eq!(
        reopened_checkpoint
            .get("portable")
            .unwrap()
            .exclusive_repo_root,
        None
    );
}

#[test]
fn pre_exclusive_root_index_migrates_with_none() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.bin");
    let rows = vec![(
        "legacy-modes".to_string(),
        LegacyModesArtifactIndex {
            output_names: Arc::from(vec!["app".to_string()]),
            output_sizes: vec![16],
            stdout: Arc::new(Vec::new()),
            stderr: Arc::new(Vec::new()),
            exit_code: 0,
            total_size: 16,
            stored_at_secs: 99,
            rustc_verdicts: BTreeMap::new(),
            output_modes: vec![0o755],
        },
    )];
    std::fs::write(&path, bincode::serialize(&rows).unwrap()).unwrap();
    let store = ArtifactStore::open(&path).unwrap();
    let meta = store.get("legacy-modes").unwrap();
    assert_eq!(meta.output_modes, vec![0o755]);
    assert_eq!(meta.exclusive_repo_root, None);
}

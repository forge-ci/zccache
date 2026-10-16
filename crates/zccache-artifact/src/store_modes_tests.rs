//! Output-mode and multi-row verdict persistence across index reopen.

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
fn multiple_rows_keep_their_verdicts_and_modes_across_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("index.bin");
    let store = ArtifactStore::open(&path).unwrap();
    for key in ["first", "second"] {
        let mut meta = ArtifactIndex::new(
            vec!["foo.o".to_string()],
            vec![4],
            Vec::new(),
            Vec::new(),
            0,
        );
        meta.rustc_verdicts.insert(
            "lint".to_string(),
            ArtifactVerdict {
                stdout: Arc::new(Vec::new()),
                stderr: Arc::new(b"lint diagnostic".to_vec()),
                exit_code: 1,
            },
        );
        store.insert(key, &meta);
    }
    store.flush().unwrap();
    let store = ArtifactStore::open(&path).unwrap();
    for key in ["first", "second"] {
        let meta = store.get(key).unwrap();
        assert!(meta.output_modes.is_empty());
        assert_eq!(meta.rustc_verdicts["lint"].exit_code, 1);
        assert_eq!(meta.total_size, 4);
    }
}

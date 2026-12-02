use super::super::tests::bind_isolated_server;
use super::super::util::lookup_artifact_with_disk_fallback;
use super::*;

fn publish_fixture(root: &Path, key: &str, payload: &[u8]) -> SharedTier {
    let tier = SharedTier::new(root);
    let meta = ArtifactIndex::new(
        vec!["foo.o".into()],
        vec![payload.len() as u64],
        b"out".to_vec(),
        Vec::new(),
        0,
    );
    tier.publish(key, &meta, &[payload.to_vec()]).unwrap();
    tier
}

#[tokio::test]
async fn local_miss_is_served_from_the_shared_tier_and_imported() {
    let directory = tempfile::tempdir().unwrap();
    let key = "a1".repeat(32);
    let tier = publish_fixture(&directory.path().join("shared"), &key, b"object-bytes");
    let server = bind_isolated_server(directory.path());
    install(&server.state, Some(tier));

    let lookup = lookup_artifact_with_disk_fallback(&server.state, &key)
        .expect("shared tier entry must serve a local miss");
    assert_eq!(lookup.meta.output_sizes, vec![12]);
    assert_eq!(lookup.meta.stdout.as_slice(), b"out");
    drop(lookup);

    // The payload now lives in the local store under the normal layout.
    let resolved = resolve_artifact_payloads(
        &server.state.artifact_dir,
        &key,
        &[12],
        persist::staged_artifacts_enabled(),
        "shared_tier_test",
    )
    .unwrap()
    .expect("imported payload must resolve locally");
    let bytes = match &resolved[0] {
        ResolvedArtifactPayload::File(path) => std::fs::read(path.as_path()).unwrap(),
        ResolvedArtifactPayload::Bytes(bytes) => bytes.to_vec(),
    };
    assert_eq!(bytes, b"object-bytes");
}

#[tokio::test]
async fn unconfigured_or_absent_shared_entry_is_a_miss() {
    let directory = tempfile::tempdir().unwrap();
    let server = bind_isolated_server(directory.path());
    let key = "b2".repeat(32);
    assert!(lookup_artifact_with_disk_fallback(&server.state, &key).is_none());
    install(
        &server.state,
        Some(SharedTier::new(directory.path().join("empty-shared"))),
    );
    assert!(lookup_artifact_with_disk_fallback(&server.state, &key).is_none());
    assert!(!directory.path().join("empty-shared").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_shared_tier_serves_hits() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("shared");
    let key = "c3".repeat(32);
    let tier = publish_fixture(&root, &key, b"ro");
    let shard = tier.entry_path(&key).unwrap();
    let shard = shard.as_path().parent().unwrap().to_path_buf();
    let layout = shard.parent().unwrap().to_path_buf();
    let dirs = [root.clone(), layout, shard];
    for dir in &dirs {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let server = bind_isolated_server(directory.path());
    install(&server.state, Some(tier));
    let hit = lookup_artifact_with_disk_fallback(&server.state, &key).is_some();
    for dir in dirs.iter().rev() {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(hit, "a read-only shared tier must still serve hits");
}

#[test]
fn shared_publisher_skips_exclusive_repo_root_artifacts() {
    let directory = tempfile::tempdir().unwrap();
    let shared_root = directory.path().join("shared");
    let artifact_dir = directory.path().join("artifacts");
    std::fs::create_dir_all(&artifact_dir).unwrap();
    let key = "d4".repeat(32);
    let payload_path = artifact_dir.join(format!("{key}_0"));
    std::fs::write(&payload_path, b"path-bound-pch").unwrap();
    write_authoritative_blob_digest(&payload_path).unwrap();

    let mut meta = ArtifactIndex::new(vec!["bound.pch".into()], vec![14], vec![], vec![], 0);
    meta.exclusive_repo_root = Some(NormalizedPath::new(directory.path().join("worktree-a")));

    let tier = SharedTier::new(&shared_root);
    let publisher =
        SharedPublisher::spawn(tier.clone(), NormalizedPath::new(&artifact_dir)).unwrap();
    publisher.offer(&key, &meta);
    drop(publisher);

    assert!(
        !tier.entry_path(&key).unwrap().as_path().exists(),
        "path-bound exclusive artifact must never be published to the shared tier"
    );
}

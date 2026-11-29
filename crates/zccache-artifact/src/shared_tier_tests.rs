use super::*;

const KEY: &str = "ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12cd34ef56ab12";

fn meta(sizes: &[u64]) -> ArtifactIndex {
    let names = (0..sizes.len()).map(|i| format!("out{i}.o")).collect();
    let mut meta = ArtifactIndex::new(names, sizes.to_vec(), b"so".to_vec(), b"se".to_vec(), 0);
    meta.output_modes = vec![0o644; sizes.len()];
    meta
}

fn sources(dir: &Path, payloads: &[&[u8]]) -> Vec<NormalizedPath> {
    payloads
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            let path = dir.join(format!("src{i}"));
            std::fs::write(&path, bytes).unwrap();
            NormalizedPath::from(path)
        })
        .collect()
}

#[test]
fn publish_then_lookup_round_trips() {
    let work = tempfile::tempdir().unwrap();
    let tier = SharedTier::new(work.path().join("shared"));
    let srcs = sources(work.path(), &[b"hello", b"world!"]);
    let outcome = tier.publish_files(KEY, &meta(&[5, 6]), &srcs).unwrap();
    assert_eq!(outcome, SharedPublish::Published);

    let hit = tier.lookup(KEY).unwrap().expect("published entry must hit");
    assert_eq!(hit.payloads, vec![b"hello".to_vec(), b"world!".to_vec()]);
    assert_eq!(
        &*hit.meta.output_names,
        &["out0.o".to_string(), "out1.o".to_string()]
    );
    assert_eq!(hit.meta.output_sizes, vec![5, 6]);
    assert_eq!(hit.meta.output_modes, vec![0o644, 0o644]);
    assert_eq!(hit.meta.stdout.as_slice(), b"so");
    assert_eq!(hit.meta.stderr.as_slice(), b"se");
    assert_eq!(hit.scope, None);
}

#[test]
fn missing_entry_is_a_clean_miss() {
    let work = tempfile::tempdir().unwrap();
    let tier = SharedTier::new(work.path().join("never-created"));
    assert!(tier.lookup(KEY).unwrap().is_none());
    assert!(
        !work.path().join("never-created").exists(),
        "lookup must not create the shared root"
    );
}

#[test]
fn first_writer_wins() {
    let work = tempfile::tempdir().unwrap();
    let tier = SharedTier::new(work.path().join("shared"));
    let first = sources(work.path(), &[b"first"]);
    assert_eq!(
        tier.publish_files(KEY, &meta(&[5]), &first).unwrap(),
        SharedPublish::Published
    );
    std::fs::write(first[0].as_path(), b"other").unwrap();
    assert_eq!(
        tier.publish_files(KEY, &meta(&[5]), &first).unwrap(),
        SharedPublish::AlreadyPresent
    );
    assert_eq!(tier.lookup(KEY).unwrap().unwrap().payloads[0], b"first");
}

#[test]
fn corrupt_entry_is_rejected() {
    let work = tempfile::tempdir().unwrap();
    let tier = SharedTier::new(work.path().join("shared"));
    let srcs = sources(work.path(), &[b"payload"]);
    tier.publish_files(KEY, &meta(&[7]), &srcs).unwrap();
    let path = tier.entry_path(KEY).unwrap();
    let mut bytes = std::fs::read(path.as_path()).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(path.as_path(), &bytes).unwrap();
    assert!(tier.lookup(KEY).is_err(), "digest mismatch must not hit");
    bytes.truncate(last);
    std::fs::write(path.as_path(), &bytes).unwrap();
    assert!(tier.lookup(KEY).is_err(), "truncated entry must not hit");
}

#[test]
fn source_size_mismatch_is_not_published() {
    let work = tempfile::tempdir().unwrap();
    let tier = SharedTier::new(work.path().join("shared"));
    let srcs = sources(work.path(), &[b"abc"]);
    assert!(tier.publish_files(KEY, &meta(&[99]), &srcs).is_err());
    assert!(tier.lookup(KEY).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn lookup_works_on_a_read_only_tree_and_writes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let work = tempfile::tempdir().unwrap();
    let root = work.path().join("shared");
    let tier = SharedTier::new(&root);
    let srcs = sources(work.path(), &[b"ro-bytes"]);
    tier.publish_files(KEY, &meta(&[8]), &srcs).unwrap();

    let mut dirs = vec![root.clone()];
    let mut all = Vec::new();
    while let Some(dir) = dirs.pop() {
        all.push(dir.clone());
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }
    let listing = |root: &Path| {
        let mut names: Vec<String> = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                names.push(path.display().to_string());
                if path.is_dir() {
                    stack.push(path);
                }
            }
        }
        names.sort();
        names
    };
    let before = listing(&root);
    for dir in &all {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    let hit = tier
        .lookup(KEY)
        .unwrap()
        .expect("read-only tree must still hit");
    assert_eq!(hit.payloads[0], b"ro-bytes");
    assert!(tier.lookup(&"cd".repeat(32)).unwrap().is_none());
    // Publishing into a read-only tier fails without side effects.
    let other = "ef".repeat(32);
    assert!(tier.publish_files(&other, &meta(&[8]), &srcs).is_err());
    assert_eq!(listing(&root), before);

    for dir in &all {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn layout_is_version_namespaced_and_rejects_bad_keys() {
    let tier = SharedTier::new(Path::new("root"));
    let path = tier.entry_path(KEY).unwrap();
    assert!(path
        .as_path()
        .starts_with(Path::new("root").join(SHARED_LAYOUT_DIR)));
    assert!(tier.entry_path("../etc").is_err());
    assert!(tier.lookup("zz").is_err());
}

#[test]
fn scoped_entries_only_serve_their_scope_and_shared_entries_serve_all() {
    let work = tempfile::tempdir().unwrap();
    let tier = SharedTier::new(work.path().join("shared"));
    let scoped = "aa".repeat(32);
    let shared = "bb".repeat(32);
    tier.publish_scoped(&scoped, &meta(&[1]), &[b"s".to_vec()], Some("A"))
        .unwrap();
    tier.publish(&shared, &meta(&[1]), &[b"x".to_vec()])
        .unwrap();

    let hit = tier.lookup_for_scope(&scoped, Some("A")).unwrap().unwrap();
    assert_eq!(hit.scope.as_deref(), Some("A"));
    assert!(tier.lookup_for_scope(&scoped, Some("B")).unwrap().is_none());
    assert!(tier.lookup_for_scope(&scoped, None).unwrap().is_none());
    assert!(tier.lookup_for_scope(&shared, Some("B")).unwrap().is_some());
    assert!(tier.lookup_for_scope(&shared, None).unwrap().is_some());
}

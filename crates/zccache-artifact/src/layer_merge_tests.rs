//! Two jobs start from the same published cache and are published one over the
//! other as filesystem layers (an overlay: added and changed files win,
//! deleted files stay deleted).

use super::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path);
            } else {
                let name = path.strip_prefix(root).unwrap().to_path_buf();
                out.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn write(root: &Path, tree: &BTreeMap<PathBuf, Vec<u8>>) {
    for (name, bytes) in tree {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

fn meta() -> ArtifactIndex {
    let names = vec!["a".into(), "b".into()];
    ArtifactIndex::new(names, vec![1, 1], Vec::new(), Vec::new(), 0)
}

/// How a job persists its new entry.
#[derive(Clone, Copy, PartialEq)]
enum Fold {
    No,
    /// What the daemon calls once the journal has 2048 batches.
    Yes,
    /// What daemons up to 1.15 do: replace the one fixed checkpoint.
    Old,
}

fn open(dir: &Path) -> ArtifactStore {
    ArtifactStore::open(&dir.join("index.bin")).unwrap()
}

fn keys(dir: &Path) -> Vec<String> {
    let mut keys: Vec<String> = open(dir).load_all().into_iter().map(|row| row.0).collect();
    keys.sort();
    keys
}

fn seed(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let store = open(dir);
    for key in ["base-1", "base-2"] {
        store.insert(key, &meta());
        store.flush_incremental().unwrap();
    }
}

fn persist(store: &ArtifactStore, fold: Fold) {
    match fold {
        Fold::No => store.flush_incremental().unwrap(),
        Fold::Yes => store.flush().unwrap(),
        Fold::Old => {
            store.flush_incremental().unwrap();
            let journal = store.journal();
            let view = journal.read().unwrap();
            let covered = view.covered.clone();
            let rows = incremental::overlay_incremental_view(view, Vec::new()).unwrap();
            let bytes = crate::journal::encode_record(&rows).unwrap();
            journal.checkpoint(&bytes, &covered).unwrap();
        }
    }
}

/// Apply what one layer changed: added and changed files win, deletions stay.
fn publish(
    result: &mut BTreeMap<PathBuf, Vec<u8>>,
    base: &BTreeMap<PathBuf, Vec<u8>>,
    after: BTreeMap<PathBuf, Vec<u8>>,
) {
    result.retain(|name, _| after.contains_key(name) || !base.contains_key(name));
    result.extend(
        after
            .into_iter()
            .filter(|(name, bytes)| base.get(name) != Some(bytes)),
    );
}

/// Every job starts from the same published base and runs `work`.
fn layered(temp: &Path, jobs: &[(&str, Fold)], work: impl Fn(&str, &ArtifactStore)) -> PathBuf {
    let base_dir = temp.join("base");
    seed(&base_dir);
    let base = files(&base_dir);
    let mut result = base.clone();
    for (job, fold) in jobs {
        let dir = temp.join(job);
        write(&dir, &base);
        let store = open(&dir);
        store.insert(job, &meta());
        work(job, &store);
        persist(&store, *fold);
        publish(&mut result, &base, files(&dir));
    }
    let dir = temp.join("published");
    write(&dir, &result);
    dir
}

fn merged(folds: [Fold; 2]) -> Vec<String> {
    let temp = tempfile::tempdir().unwrap();
    let jobs = [("lower", folds[0]), ("upper", folds[1])];
    keys(&layered(temp.path(), &jobs, |_, _| {}))
}

const ALL: [&str; 4] = ["base-1", "base-2", "lower", "upper"];

#[test]
fn batches_of_both_jobs_survive_when_neither_folds() {
    assert_eq!(merged([Fold::No, Fold::No]), ALL);
}

#[test]
fn batches_of_both_jobs_survive_when_only_the_lower_folds() {
    assert_eq!(merged([Fold::Yes, Fold::No]), ALL);
}

#[test]
fn batches_of_both_jobs_survive_when_only_the_upper_folds() {
    assert_eq!(merged([Fold::No, Fold::Yes]), ALL);
}

#[test]
fn entries_of_both_jobs_survive_when_both_fold() {
    assert_eq!(merged([Fold::Yes, Fold::Yes]), ALL);
}

#[test]
fn an_older_and_a_newer_daemon_folding_keep_both_entries() {
    assert_eq!(merged([Fold::Old, Fold::Yes]), ALL);
    assert_eq!(merged([Fold::Yes, Fold::Old]), ALL);
}

/// One store, no layers: a store with the fixed checkpoint opens as it is, and
/// old and new daemons can take turns on it, in either order.
#[test]
fn old_and_new_daemons_take_turns_on_one_store() {
    for order in [[Fold::Old, Fold::Yes], [Fold::Yes, Fold::Old]] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("store");
        seed(&dir);
        let mut expected = vec!["base-1".to_string(), "base-2".to_string()];
        for (turn, fold) in order.into_iter().chain(order).enumerate() {
            let store = open(&dir);
            let key = format!("turn-{turn}");
            store.insert(&key, &meta());
            persist(&store, fold);
            expected.push(key);
            assert_eq!(keys(&dir), expected);
        }
    }
}

#[test]
fn entries_of_three_jobs_survive_and_the_next_fold_leaves_one_batch() {
    let temp = tempfile::tempdir().unwrap();
    let jobs = [("one", Fold::Yes), ("two", Fold::Yes), ("three", Fold::Yes)];
    let dir = layered(temp.path(), &jobs, |_, _| {});
    let expected = ["base-1", "base-2", "one", "three", "two"];
    assert_eq!(keys(&dir), expected);
    let store = open(&dir);
    store.insert("after", &meta());
    store.flush().unwrap();
    assert_eq!(store.journal().record_ids().unwrap().len(), 1);
    assert_eq!(
        keys(&dir),
        ["after", "base-1", "base-2", "one", "three", "two"]
    );
}

#[test]
fn a_removed_entry_stays_removed_after_folds() {
    let temp = tempfile::tempdir().unwrap();
    let jobs = [("lower", Fold::Yes), ("upper", Fold::Yes)];
    let dir = layered(temp.path(), &jobs, |job, store| {
        if job == "upper" {
            store.load_from_disk().unwrap();
            assert!(store.remove("base-1"));
        }
    });
    assert_eq!(keys(&dir), ["base-2", "lower", "upper"]);
}

#[test]
fn a_fold_interrupted_before_its_clean_up_loses_and_revives_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("store");
    seed(&dir);
    let store = open(&dir);
    assert!(store.remove("base-1"));
    store.flush_incremental().unwrap();
    let before = files(&dir);
    store.flush().unwrap();
    // The fold published its result, then died: every batch it folded is back.
    let after = files(&dir);
    for (name, bytes) in &before {
        if !after.contains_key(name) {
            write(&dir, &BTreeMap::from([(name.clone(), bytes.clone())]));
        }
    }
    assert_eq!(keys(&dir), ["base-2"]);
    let store = open(&dir);
    store.insert("later", &meta());
    store.flush().unwrap();
    assert_eq!(keys(&dir), ["base-2", "later"]);
}

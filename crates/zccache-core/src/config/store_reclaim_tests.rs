use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use super::hook;
use crate::cache_root_lock::CacheRootWriterLock;
use crate::config::{
    prune_stale_version_dirs_in, sweep_retired_version_stores_in,
    sweep_retired_version_stores_in_with_mode, RetiredSweepMode,
};

const MAX_AGE: Duration = Duration::from_secs(3 * 24 * 3600);
const OLD: Duration = Duration::from_secs(30 * 24 * 3600);

fn aged_file(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"data").unwrap();
    set_age(path, OLD);
}

fn set_age(path: &Path, age: Duration) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
}

fn store_with_data(top: &Path) -> (PathBuf, PathBuf) {
    let store = top.join("v0.0.1");
    let blob = store.join("artifacts").join("blob.bin");
    aged_file(&blob);
    (store, blob)
}

fn clear(top: &Path) -> crate::config::PruneReport {
    prune_stale_version_dirs_in(top, "v9.9.9")
}

fn sweep(top: &Path, mode: RetiredSweepMode) {
    let _ =
        sweep_retired_version_stores_in_with_mode(top, "9.9.9", MAX_AGE, SystemTime::now(), mode);
}

/// A daemon that starts on `root` when the cleaner is about to remove
/// `target`. Returns the claim it got, if it got one.
fn daemon_arrives_at(target: PathBuf, root: PathBuf) -> Rc<RefCell<Option<CacheRootWriterLock>>> {
    let claim = Rc::new(RefCell::new(None));
    let slot = Rc::clone(&claim);
    let mut arrived = false;
    hook::set(move |path| {
        if path == target && !arrived {
            arrived = true;
            *slot.borrow_mut() = CacheRootWriterLock::acquire(&root).ok();
        }
    });
    claim
}

/// Either the arriving daemon is refused, or its store stays where it is.
fn assert_owner_kept(claim: &Rc<RefCell<Option<CacheRootWriterLock>>>, root: &Path) {
    if claim.borrow().is_some() {
        assert!(
            root.join(".writer.lock").is_file(),
            "a daemon holds {} but it was removed",
            root.display()
        );
    }
}

#[test]
fn clear_keeps_and_names_a_store_whose_writer_lock_is_held() {
    let top = tempfile::tempdir().unwrap();
    let (store, blob) = store_with_data(top.path());
    let _daemon = CacheRootWriterLock::acquire(&store).unwrap();

    let report = clear(top.path());

    assert!(blob.exists());
    assert_eq!(report.skipped, vec!["v0.0.1".to_string()]);
    assert!(report.removed.is_empty());
}

#[test]
fn clear_and_sweep_keep_a_store_with_a_scoped_daemon() {
    let top = tempfile::tempdir().unwrap();
    let (store, blob) = store_with_data(top.path());
    let _daemon = CacheRootWriterLock::acquire(&store.join("scopes").join("a")).unwrap();

    sweep(top.path(), RetiredSweepMode::Pressure);
    assert!(blob.exists(), "sweep removed a scoped daemon's store");
    assert_eq!(clear(top.path()).skipped, vec!["v0.0.1".to_string()]);
    assert!(blob.exists(), "clear removed a scoped daemon's store");
}

#[test]
fn clear_still_removes_a_store_left_by_a_dead_daemon() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    // A killed holder leaves the lock file; the OS drops the lock.
    drop(CacheRootWriterLock::acquire(&store).unwrap());

    let report = clear(top.path());

    assert_eq!(report.removed, vec!["v0.0.1".to_string()]);
    assert!(!store.exists());
}

#[test]
fn daemon_arriving_between_clear_check_and_removal_keeps_its_store() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    let claim = daemon_arrives_at(store.clone(), store.clone());

    clear(top.path());

    assert_owner_kept(&claim, &store);
}

#[test]
fn scoped_daemon_arriving_between_clear_check_and_removal_keeps_its_store() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    let scope = store.join("scopes").join("late");
    let claim = daemon_arrives_at(store.clone(), scope.clone());

    clear(top.path());

    assert_owner_kept(&claim, &scope);
}

#[test]
fn daemon_arriving_between_sweep_check_and_removal_keeps_its_store() {
    // With and without a lock file left behind by an earlier daemon.
    for has_lock_file in [true, false] {
        let top = tempfile::tempdir().unwrap();
        let (store, _) = store_with_data(top.path());
        if has_lock_file {
            std::fs::write(store.join(".writer.lock"), b"").unwrap();
        }
        let claim = daemon_arrives_at(store.clone(), store.clone());

        sweep(top.path(), RetiredSweepMode::Routine);

        assert_owner_kept(&claim, &store);
    }
}

#[test]
fn daemon_arriving_during_a_sweep_of_a_store_without_a_lock_file_is_excluded() {
    let top = tempfile::tempdir().unwrap();
    let (store, blob) = store_with_data(top.path());
    let claim = daemon_arrives_at(blob, store.clone());

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(
        claim.borrow().is_none(),
        "a daemon claimed a store while the sweep was deleting from it"
    );
}

fn fetch_tree(store: &Path, marker_age: Option<Duration>) -> PathBuf {
    let tool = store.join("fetch").join("trees").join("aa").join("tool");
    aged_file(&tool);
    if let Some(age) = marker_age {
        let marker = store.join("fetch").join(".last-used");
        aged_file(&marker);
        set_age(&marker, age);
    }
    tool
}

#[test]
fn recently_used_fetch_tree_survives_sweep_and_clear() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    let tool = fetch_tree(&store, Some(Duration::from_secs(60)));

    sweep(top.path(), RetiredSweepMode::Routine);
    sweep(top.path(), RetiredSweepMode::Pressure);
    assert!(tool.exists(), "sweep removed a fetch tree in use");
    assert_eq!(clear(top.path()).skipped, vec!["v0.0.1".to_string()]);
    assert!(tool.exists(), "clear removed a fetch tree in use");
}

#[test]
fn sweep_keeps_a_fetch_tree_that_has_no_sign_of_use_either_way() {
    let top = tempfile::tempdir().unwrap();
    let (store, blob) = store_with_data(top.path());
    let tool = fetch_tree(&store, None);

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(tool.exists(), "an older CLI leaves no marker: cannot tell");
    assert!(!blob.exists(), "the rest of the store is still reclaimed");
}

#[test]
fn idle_fetch_tree_is_reclaimed() {
    let top = tempfile::tempdir().unwrap();
    let store = top.path().join("v0.0.1");
    fetch_tree(&store, Some(OLD));

    let report = sweep_retired_version_stores_in(top.path(), "9.9.9", MAX_AGE, SystemTime::now());

    assert!(!store.exists());
    assert_eq!(report.stores_removed, 1);
}

#[test]
fn cli_arriving_between_fetch_check_and_removal_keeps_its_tree() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    let tool = fetch_tree(&store, Some(OLD));
    let fetch = store.join("fetch");
    let marker = fetch.join(".last-used");
    let watched = fetch.clone();
    let mut arrived = false;
    hook::set(move |path| {
        if path.starts_with(&watched) && !arrived {
            arrived = true;
            set_age(&marker, Duration::ZERO);
        }
    });

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(tool.exists(), "the CLI was handed this path");
}

#[test]
fn leftovers_of_a_killed_cleaner_are_removed() {
    for by_clear in [true, false] {
        let top = tempfile::tempdir().unwrap();
        let leftover = top.path().join(".reclaim-1-0");
        aged_file(&leftover.join("blob.bin"));
        std::fs::write(top.path().join(".reclaim.lock"), b"").unwrap();

        if by_clear {
            clear(top.path());
        } else {
            sweep(top.path(), RetiredSweepMode::Routine);
        }

        assert!(!leftover.exists());
    }
}

#[test]
fn daemon_whose_store_is_moved_aside_while_locking_claims_the_current_path() {
    let top = tempfile::tempdir().unwrap();
    let store = top.path().join("v0.0.1");
    let lock_path = store.join(".writer.lock");
    let (from, to) = (store.clone(), top.path().join("moved"));
    let moved = Rc::new(RefCell::new(None));
    let outcome = Rc::clone(&moved);
    hook::set(move |path| {
        if path == lock_path && outcome.borrow().is_none() {
            *outcome.borrow_mut() = Some(std::fs::rename(&from, &to).is_ok());
        }
    });

    let _first = CacheRootWriterLock::acquire(&store).unwrap();

    // Windows refuses to move a folder with the lock file open in it.
    assert_eq!(*moved.borrow(), Some(!crate::host::is_windows()));
    assert!(
        CacheRootWriterLock::acquire(&store).is_err(),
        "two daemons hold the same cache root"
    );
}

#[test]
fn an_idle_scoped_store_is_removed_entirely() {
    let top = tempfile::tempdir().unwrap();
    let store = top.path().join("v0.0.1");
    let scope = store.join("scopes").join("a");
    drop(CacheRootWriterLock::acquire(&scope).unwrap());
    set_age(&scope.join(".last-active"), OLD);
    aged_file(&scope.join("artifacts").join("blob.bin"));

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(!store.exists());
}

#[test]
fn a_recently_active_scope_keeps_the_store_in_a_routine_sweep() {
    let top = tempfile::tempdir().unwrap();
    let (store, blob) = store_with_data(top.path());
    drop(CacheRootWriterLock::acquire(&store.join("scopes").join("a")).unwrap());

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(blob.exists());
}

/// A `rust-plan` bundle, as the CLI lays it out below a store root.
fn rust_bundle(artifacts_dir: &Path, marker_age: Option<Duration>) -> PathBuf {
    let bundle = artifacts_dir
        .join("rust-plan")
        .join("key")
        .join("manifest.json");
    aged_file(&bundle);
    if let Some(age) = marker_age {
        let marker = artifacts_dir.join(".last-used");
        aged_file(&marker);
        set_age(&marker, age);
    }
    bundle
}

#[test]
fn a_rust_plan_bundle_in_use_survives_sweep_and_clear() {
    for below in [
        "rust-artifacts",
        "daemon-state/ns/rust-artifacts",
        "scopes/a/rust-artifacts",
    ] {
        let top = tempfile::tempdir().unwrap();
        let (store, _) = store_with_data(top.path());
        let bundle = rust_bundle(&store.join(below), Some(Duration::from_secs(60)));

        sweep(top.path(), RetiredSweepMode::Routine);
        sweep(top.path(), RetiredSweepMode::Pressure);
        assert!(bundle.exists(), "sweep removed a bundle in use at {below}");
        assert_eq!(clear(top.path()).skipped, vec!["v0.0.1".to_string()]);
        assert!(bundle.exists(), "clear removed a bundle in use at {below}");
    }
}

#[test]
fn rust_plan_arriving_between_clear_check_and_removal_keeps_its_bundle() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    let artifacts_dir = store.join("rust-artifacts");
    let bundle = rust_bundle(&artifacts_dir, Some(OLD));
    let (watched, marker) = (store.clone(), artifacts_dir.join(".last-used"));
    hook::set(move |path| {
        if path == watched {
            set_age(&marker, Duration::ZERO);
        }
    });

    clear(top.path());

    assert!(bundle.exists(), "clear removed a bundle during a restore");
}

#[test]
fn rust_plan_arriving_between_sweep_check_and_removal_keeps_its_bundle() {
    let top = tempfile::tempdir().unwrap();
    let (store, _) = store_with_data(top.path());
    let artifacts_dir = store.join("rust-artifacts");
    let bundle = rust_bundle(&artifacts_dir, Some(OLD));
    let (watched, marker) = (artifacts_dir.clone(), artifacts_dir.join(".last-used"));
    hook::set(move |path| {
        if path.starts_with(&watched) {
            set_age(&marker, Duration::ZERO);
        }
    });

    sweep(top.path(), RetiredSweepMode::Pressure);

    assert!(bundle.exists(), "sweep removed a bundle during a restore");
}

#[test]
fn an_idle_rust_plan_bundle_is_reclaimed() {
    let top = tempfile::tempdir().unwrap();
    let store = top.path().join("v0.0.1");
    rust_bundle(&store.join("rust-artifacts"), Some(OLD));

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(!store.exists());
}

#[test]
fn an_unmarked_fetch_tree_is_reclaimed_thirty_days_after_it_is_first_seen() {
    let top = tempfile::tempdir().unwrap();
    let store = top.path().join("v0.0.1");
    let tool = fetch_tree(&store, None);
    let first_seen = store.join(".fetch-first-seen");

    sweep(top.path(), RetiredSweepMode::Pressure);
    assert!(first_seen.is_file(), "the first sighting is not recorded");
    set_age(&first_seen, Duration::from_secs(29 * 24 * 3600));
    sweep(top.path(), RetiredSweepMode::Pressure);
    assert!(tool.exists(), "removed before the grace ran out");
    set_age(&first_seen, Duration::from_secs(31 * 24 * 3600));
    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(!store.exists());
}

#[test]
fn cli_arriving_after_the_grace_ran_out_keeps_its_unmarked_fetch_tree() {
    let top = tempfile::tempdir().unwrap();
    let store = top.path().join("v0.0.1");
    let tool = fetch_tree(&store, None);
    let first_seen = store.join(".fetch-first-seen");
    aged_file(&first_seen);
    set_age(&first_seen, Duration::from_secs(31 * 24 * 3600));
    let fetch = store.join("fetch");
    let watched = fetch.clone();
    let mut arrived = false;
    hook::set(move |path| {
        if path == watched && !arrived {
            arrived = true;
            std::fs::write(watched.join(".last-used"), b"").unwrap();
        }
    });

    sweep(top.path(), RetiredSweepMode::Routine);

    assert!(tool.exists(), "the CLI was handed this path");
}

#[test]
fn a_leftover_with_a_fresh_marker_is_not_deleted() {
    let top = tempfile::tempdir().unwrap();
    // A fetch tree that could not be renamed back.
    let leftover = top.path().join(".reclaim-1-0");
    aged_file(&leftover.join("blob.bin"));
    std::fs::write(leftover.join(".last-used"), b"").unwrap();

    clear(top.path());

    assert!(leftover.join("blob.bin").exists());
}

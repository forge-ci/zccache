//! A bundle being restored is not removed under the restore (#2510).

use super::super::local::after_manifest_read;
use super::super::*;
use super::{sample_plan, synthetic_target};
use std::sync::mpsc;
use std::time::Duration;

#[test]
fn a_save_arriving_during_a_restore_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    synthetic_target(dir.path());
    let plan = sample_plan(dir.path(), RustPlanMode::Thin);
    let cache = dir.path().join("cache");
    let saved = save_rust_plan_local(&plan, &cache).unwrap();
    std::fs::remove_dir_all(plan.target_dir.as_path()).unwrap();
    std::fs::create_dir_all(plan.target_dir.as_path()).unwrap();

    let (done_tx, done_rx) = mpsc::channel();
    let (saver_tx, saver_rx) = mpsc::channel();
    let (other_plan, other_cache) = (plan.clone(), cache.clone());
    after_manifest_read::set(move || {
        let saver = std::thread::spawn(move || {
            let result = save_rust_plan_local(&other_plan, &other_cache);
            let _ = done_tx.send(());
            result
        });
        // Unless the restore excludes it, the saver finishes here, having
        // replaced the bundle with one made from a still empty target dir.
        let _ = done_rx.recv_timeout(Duration::from_secs(3));
        saver_tx.send(saver).unwrap();
    });

    let restored = restore_rust_plan_local(&plan, &cache);
    saver_rx.recv().unwrap().join().unwrap().unwrap();

    let restored = restored.expect("the bundle stays whole while it is read");
    assert_eq!(restored.restored_file_count, saved.saved_file_count);
}

/// A remover killed part way must not leave its debris for ever.
#[test]
fn the_next_save_removes_what_a_killed_remover_left() {
    let dir = tempfile::tempdir().unwrap();
    synthetic_target(dir.path());
    let plan = sample_plan(dir.path(), RustPlanMode::Thin);
    let cache = dir.path().join("cache");
    let bundle = rust_plan_bundle_dir(&cache, &rust_plan_cache_key(&plan));
    let mut leftover = bundle.as_os_str().to_os_string();
    leftover.push(".removing");
    let leftover = std::path::PathBuf::from(leftover);
    super::write(&leftover.join("files/old.rlib"), b"old");

    save_rust_plan_local(&plan, &cache).unwrap();

    assert!(!leftover.exists());
}

/// The debris of a bundle nobody saves again goes too.
#[test]
fn a_later_save_of_another_bundle_removes_the_debris_unless_it_is_being_removed() {
    let dir = tempfile::tempdir().unwrap();
    synthetic_target(dir.path());
    let plan = sample_plan(dir.path(), RustPlanMode::Thin);
    let cache = dir.path().join("cache");
    let parent = cache.join("rust-plan");
    let abandoned = parent.join("gone.removing");
    let being_removed = parent.join("busy.removing");
    for leftover in [&abandoned, &being_removed] {
        super::write(&leftover.join("files/old.rlib"), b"old");
    }
    let lock = std::fs::File::create(parent.join("busy.lock")).unwrap();
    let _held = kernal_api::platform::fs::try_lock_exclusive_owned(lock).unwrap();

    save_rust_plan_local(&plan, &cache).unwrap();

    assert!(!abandoned.exists());
    assert!(being_removed.exists(), "its remover holds the lock");
}

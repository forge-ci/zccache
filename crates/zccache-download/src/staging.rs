//! Private staging folders for downloads and extractions (zccache#2508).
//!
//! Every process and every download gets its own folder, so nothing another
//! run writes can be removed or overwritten. The owner holds an OS lock on a
//! file inside the folder for as long as it uses it. A folder whose lock can
//! be taken has no owner left (it crashed or was killed) and is removed by the
//! next run that creates a folder beside it. Age is never consulted.
//!
//! Only the owner creates the lock file, and cleanup deletes it last, so a
//! killed cleanup can be finished later and a claimed folder is never taken.
//!
//! Where the file system has no locks, staging goes on without one and nothing
//! there is reaped. Where locks are local to one machine (some NFS mounts),
//! two machines sharing a folder can reap each other's live staging.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::platform::fs::{is_lock_conflict, try_lock_exclusive_owned, OwnedFileLock};
use zccache_core::NormalizedPath;

const PREFIX: &str = ".zccache-staging-";
const LOCK_FILE: &str = "lock";
/// A new folder is lost only to a reaper that saw it before it was locked.
const CREATE_ATTEMPTS: usize = 16;

type LockFn = fn(File) -> io::Result<OwnedFileLock>;

/// A staging folder owned by this value. Dropping it removes the folder.
#[derive(Debug)]
pub struct StagingDir {
    path: NormalizedPath,
    lock: Option<OwnedFileLock>,
}

impl StagingDir {
    /// Create a new locked folder under `parent`, first removing abandoned
    /// ones there. Publish results out of it with a rename.
    pub fn create(parent: &Path) -> io::Result<Self> {
        Self::create_with(parent, try_lock_exclusive_owned)
    }

    fn create_with(parent: &Path, lock: LockFn) -> io::Result<Self> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);

        fs::create_dir_all(parent)?;
        reap_abandoned(parent);
        let mut last_error = io::Error::other("no staging folder could be claimed");
        for _ in 0..CREATE_ATTEMPTS {
            // Another run may have removed an empty parent since the last turn.
            fs::create_dir_all(parent)?;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default();
            let path = NormalizedPath::new(parent).join(format!(
                "{PREFIX}{}-{}-{nanos}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            if let Err(error) = fs::create_dir(&path) {
                last_error = error;
                continue;
            }
            match adopt(&path, lock) {
                Ok(lock) => return Ok(Self { path, lock }),
                Err(error) => {
                    remove(&path, None);
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        remove(&self.path, self.lock.take());
    }
}

/// Create and lock the lock file of a folder this run just made. `None` when
/// the file system cannot lock: the name alone is still private.
fn adopt(dir: &Path, lock: LockFn) -> io::Result<Option<OwnedFileLock>> {
    let path = NormalizedPath::new(dir).join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    match lock(file) {
        // A reaper may have removed the folder before the lock landed.
        Ok(held) if path.is_file() => Ok(Some(held)),
        Ok(_) => Err(io::ErrorKind::NotFound.into()),
        Err(error) if is_lock_conflict(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Remove a staging folder, the lock file last and while still held. If
/// anything else cannot be removed the lock file stays, for a later reaper.
fn remove(dir: &Path, lock: Option<OwnedFileLock>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut emptied = true;
    for entry in entries.flatten() {
        if entry.file_name() == LOCK_FILE {
            continue;
        }
        let entry_path = NormalizedPath::from_dir_entry(&entry);
        let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            fs::remove_dir_all(&entry_path)
        } else {
            fs::remove_file(&entry_path)
        };
        emptied &= removed.is_ok();
    }
    if emptied {
        let _ = fs::remove_file(NormalizedPath::new(dir).join(LOCK_FILE));
    }
    // Windows keeps the folder until the lock handle closes.
    drop(lock);
    let _ = fs::remove_dir(dir);
}

/// Best effort: a folder that cannot be inspected or removed stays.
fn reap_abandoned(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(PREFIX)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = NormalizedPath::from_dir_entry(&entry);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.join(LOCK_FILE));
        match file.map(try_lock_exclusive_owned) {
            Ok(Ok(held)) => remove(&path, Some(held)),
            // Owned, or this file system cannot say.
            Ok(Err(_)) => {}
            // Never claimed, or half removed: only an empty folder may go.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let _ = fs::remove_dir(&path);
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_folder_survives_and_an_abandoned_one_is_reaped() {
        let parent = tempfile::tempdir().unwrap();
        let live = StagingDir::create(parent.path()).unwrap();
        fs::write(live.path().join("payload"), b"in flight").unwrap();

        // What a killed process leaves: files and a lock nobody holds.
        let abandoned = parent.path().join(format!("{PREFIX}0-0-0"));
        fs::create_dir(&abandoned).unwrap();
        fs::write(abandoned.join(LOCK_FILE), b"").unwrap();
        fs::write(abandoned.join("segment-000.part"), b"debris").unwrap();
        let unrelated = parent.path().join("other.part");
        fs::write(&unrelated, b"not ours").unwrap();

        let second = StagingDir::create(parent.path()).unwrap();

        assert!(!abandoned.exists(), "abandoned folder was not reaped");
        assert!(live.path().join("payload").is_file());
        assert!(unrelated.is_file());
        assert_ne!(second.path(), live.path());
        let live_path = live.path().to_path_buf();
        drop(live);
        assert!(!live_path.exists());
    }

    fn entries(parent: &Path) -> usize {
        fs::read_dir(parent).unwrap().count()
    }

    #[test]
    fn a_mount_without_lock_support_still_stages() {
        let parent = tempfile::tempdir().unwrap();
        let staging =
            StagingDir::create_with(parent.path(), |_| Err(io::ErrorKind::Unsupported.into()))
                .expect("a file system without locks must not fail a download");
        fs::write(staging.path().join("payload"), b"bytes").unwrap();
        drop(staging);
        assert_eq!(entries(parent.path()), 0);
    }

    #[test]
    fn a_lost_claim_leaves_no_folder_behind() {
        let parent = tempfile::tempdir().unwrap();
        // What this host reports when someone else holds the lock.
        let held: LockFn = |_| {
            Err([11, 33, 35]
                .map(io::Error::from_raw_os_error)
                .into_iter()
                .find(is_lock_conflict)
                .expect("a conflict code"))
        };
        StagingDir::create_with(parent.path(), held).expect_err("never claimed");
        assert_eq!(entries(parent.path()), 0);
    }

    #[test]
    fn a_folder_without_a_lock_is_removed_only_when_empty() {
        let parent = tempfile::tempdir().unwrap();
        let empty = parent.path().join(format!("{PREFIX}0-0-1"));
        let full = parent.path().join(format!("{PREFIX}0-0-2"));
        fs::create_dir(&empty).unwrap();
        fs::create_dir(&full).unwrap();
        fs::write(full.join("payload"), b"someone's").unwrap();

        let _staging = StagingDir::create(parent.path()).unwrap();

        assert!(!empty.exists(), "an empty leftover must go");
        assert!(
            full.join("payload").is_file(),
            "only the owner creates `lock`"
        );
        assert!(!full.join(LOCK_FILE).exists());
    }
}

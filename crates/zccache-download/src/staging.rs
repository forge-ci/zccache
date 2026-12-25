//! Private staging folders for downloads and extractions (zccache#2508).
//!
//! Every process and every download gets its own folder, so nothing another
//! run writes can be removed or overwritten. The owner holds an OS lock on a
//! file inside the folder for as long as it uses it. A folder whose lock can
//! be taken has no owner left (it crashed or was killed) and is removed by the
//! next run that creates a folder beside it. Age is never consulted.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::platform::fs::{try_lock_exclusive_owned, OwnedFileLock};
use zccache_core::NormalizedPath;

const PREFIX: &str = ".zccache-staging-";
const LOCK_FILE: &str = "lock";
/// A new folder is lost only to a reaper that saw it before it was locked.
const CREATE_ATTEMPTS: usize = 16;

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
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);

        fs::create_dir_all(parent)?;
        reap_abandoned(parent);
        let mut last_error = io::Error::other("no staging folder could be claimed");
        for _ in 0..CREATE_ATTEMPTS {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or_default();
            let path = NormalizedPath::new(parent.join(format!(
                "{PREFIX}{}-{}-{nanos}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            )));
            if let Err(error) = fs::create_dir(&path) {
                last_error = error;
                continue;
            }
            match claim(&path) {
                // A reaper may have removed the folder before the lock landed.
                Ok(lock) if path.join(LOCK_FILE).is_file() => {
                    return Ok(Self {
                        path,
                        lock: Some(lock),
                    });
                }
                Ok(_) => {}
                Err(error) => last_error = error,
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
        // Unlock first: Windows cannot remove a folder holding an open file.
        drop(self.lock.take());
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn claim(dir: &Path) -> io::Result<OwnedFileLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))?;
    try_lock_exclusive_owned(file)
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
        let path = entry.path();
        if let Ok(lock) = claim(&path) {
            // Held while removing, so a creator cannot adopt the folder.
            let _ = fs::remove_dir_all(&path);
            drop(lock);
            // Windows leaves the folder until the lock handle closes.
            let _ = fs::remove_dir(&path);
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
}

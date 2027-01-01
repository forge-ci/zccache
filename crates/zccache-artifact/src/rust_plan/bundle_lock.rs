//! One lock per bundle: many readers or one writer (#2510).
//!
//! A save and a GHA restore replace a bundle directory, and a restore reads
//! it file by file. The lock file is `<cache_dir>/rust-plan/<key>.lock`, beside
//! the directory, so replacing the bundle leaves the lock in place. It is never
//! removed. Nobody holds more than one writer lock at a time, and a holder that
//! is killed releases its lock.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::Duration;

use kernal_api::platform::fs::OwnedFileLock;
use zccache_core::wait::{lock_exclusive_owned_for, lock_shared_owned_for};
use zccache_core::NormalizedPath;

/// Long enough to copy a large bundle on a loaded host.
const BUNDLE_LOCK_WAIT: Duration = Duration::from_secs(600);

/// Lock a bundle for replacing it.
pub(super) fn lock_bundle_for_write(bundle_dir: &Path) -> io::Result<OwnedFileLock> {
    let path = lock_path(bundle_dir);
    create_parent(&path)?;
    lock_exclusive_owned_for(|| open_for_lock(&path), BUNDLE_LOCK_WAIT)
}

/// Lock a bundle for reading it. `None` when there is neither a bundle nor a
/// writer that could be making one, so a miss leaves no file behind.
pub(super) fn lock_bundle_for_read(bundle_dir: &Path) -> io::Result<Option<OwnedFileLock>> {
    let path = lock_path(bundle_dir);
    if !bundle_dir.exists() && !path.exists() {
        return Ok(None);
    }
    let open = || {
        // A read-only cache can still be locked, if the file is there.
        open_for_lock(&path).or_else(|_| File::open(path.as_path()))
    };
    match lock_shared_owned_for(open, BUNDLE_LOCK_WAIT) {
        Ok(lock) => Ok(Some(lock)),
        // No lock file and no way to make one: nobody can write here either.
        Err(error) if !path.exists() && error.kind() != io::ErrorKind::TimedOut => Ok(None),
        Err(error) => Err(error),
    }
}

/// The `<key>.removing` trees under `parent` that no remover is working on:
/// a remover holds the writer lock of `<key>`, so a free lock means it was
/// killed. Each comes with that lock, to be held while it is deleted.
pub(super) fn abandoned_removals(parent: &Path) -> Vec<(NormalizedPath, OwnedFileLock)> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let key = name.to_str()?.strip_suffix(".removing")?;
            let file = open_for_lock(&lock_path(&NormalizedPath::new(parent).join(key))).ok()?;
            let lock = kernal_api::platform::fs::try_lock_exclusive_owned(file).ok()?;
            Some((NormalizedPath::from_dir_entry(&entry), lock))
        })
        .collect()
}

fn lock_path(bundle_dir: &Path) -> NormalizedPath {
    let mut name = bundle_dir.as_os_str().to_os_string();
    name.push(".lock");
    NormalizedPath::new(name)
}

fn create_parent(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), std::fs::create_dir_all)
}

fn open_for_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

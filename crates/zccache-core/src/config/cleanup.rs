//! Cleanup helpers for legacy and stale daemon state.
//!
//! * [`cleanup_legacy_temp_root_state`] — older builds wrote cache state directly
//!   under `%TEMP%`. We remove those exact-match legacy paths when they're safe
//!   (i.e. not the current cache dir and not its ancestor).
//! * [`cleanup_stale_depfile_dirs`] — sweep `{pid}-{instance}` subdirs in the
//!   current depfile dir; remove the ones nobody owns.
//!
//! A daemon owns its subdir through a lock on the sibling `{name}.lock`
//! ([`claim_depfile_dir`]). A held lock keeps the dir however old it is; a free
//! one that a daemon wrote to means the owner is gone. Without such a file the
//! PID and age decide, as for dirs of builds that took no lock.

use super::paths::depfile_dir;
use crate::NormalizedPath;
use kernal_api::platform::fs::{file_identity, path_identity, OwnedFileLock};
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

/// How old a depfile directory must be before it is reclaimed even though its
/// PID still looks alive (#1165 finding 6).
///
/// `is_alive(pid)` is the primary signal, but PIDs are reused. Once the OS
/// hands a dead daemon's number to an unrelated long-running process, that
/// daemon's directory is pinned for as long as the new process lives — which
/// on a busy machine with high PID churn is indefinitely.
///
/// Age is the backstop. A depfile directory belongs to one daemon instance and
/// is removed on clean shutdown, so one this old is debris regardless of what
/// currently holds its number. The window is deliberately generous: reclaiming
/// a live daemon's directory breaks a build, while leaving debris a few days
/// longer costs only disk.
const DEPFILE_DIR_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long a daemon waits for a sweep to let go of its new lock file.
const DEPFILE_CLAIM_WAIT: Duration = Duration::from_secs(10);
const LOCK_SUFFIX: &str = ".lock";

/// Ownership of one depfile directory, held for as long as its daemon lives.
#[derive(Debug)]
pub struct DepfileDirClaim {
    _lock: OwnedFileLock,
}

/// Create `dir` and mark it as owned by the caller until the claim is dropped.
///
/// # Errors
///
/// Fails when the lock file cannot be opened, locked or written, or the
/// directory cannot be created.
pub fn claim_depfile_dir(dir: &Path) -> io::Result<DepfileDirClaim> {
    let lock_path = lock_path_of(dir);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A sweep may remove the file between our open and our lock.
    for _ in 0..5 {
        let lock = crate::wait::lock_exclusive_owned_for(
            || open_lock_file(lock_path.as_path()),
            DEPFILE_CLAIM_WAIT,
        )?;
        if !is_current(&lock, lock_path.as_path()) {
            continue;
        }
        writeln!(lock.file(), "{}", std::process::id())?;
        std::fs::create_dir_all(dir)?;
        return Ok(DepfileDirClaim { _lock: lock });
    }
    Err(io::Error::other("depfile lock file kept being replaced"))
}

fn lock_path_of(dir: &Path) -> NormalizedPath {
    let mut name = dir.as_os_str().to_os_string();
    name.push(LOCK_SUFFIX);
    NormalizedPath::new(name)
}

fn open_lock_file(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Is the locked file still the one at `path`?
fn is_current(lock: &OwnedFileLock, path: &Path) -> bool {
    matches!(
        (file_identity(lock.file()), path_identity(path)),
        (Ok(Some(held)), Ok(Some(named))) if held == named
    )
}

/// Lock the file of `dir` without waiting. `None` means somebody holds it or
/// it cannot be told, so the directory counts as in use.
fn try_lock_dir(dir: &Path) -> Option<(OwnedFileLock, NormalizedPath)> {
    let lock_path = lock_path_of(dir);
    let file = open_lock_file(lock_path.as_path()).ok()?;
    let lock = kernal_api::platform::fs::try_lock_exclusive_owned(file).ok()?;
    is_current(&lock, lock_path.as_path()).then_some((lock, lock_path))
}

/// Remove legacy zccache state left directly under the OS temp directory.
///
/// Older builds stored the full cache root at `%TEMP%/.zccache` and created
/// depfile directories as `%TEMP%/zccache-depfiles-*`. Those paths are safe to
/// remove only when they are exact legacy matches and do not point at the
/// current cache directory.
pub fn cleanup_legacy_temp_root_state<F>(
    temp_root: &Path,
    current_cache_dir: &Path,
    is_alive: F,
) -> usize
where
    F: Fn(u32) -> bool,
{
    let mut cleaned = cleanup_legacy_temp_cache_dir(temp_root, current_cache_dir);
    cleaned += cleanup_legacy_temp_depfile_dirs(temp_root, is_alive);
    cleaned
}

/// Remove stale depfile directories from previous (dead) daemon instances.
///
/// Scans [`depfile_dir()`] for subdirectories matching `{pid}-{instance}`.
/// Removes those whose owner is gone (see the module documentation).
/// Returns the number of directories cleaned up.
pub fn cleanup_stale_depfile_dirs<F>(is_alive: F) -> usize
where
    F: Fn(u32) -> bool,
{
    sweep_depfile_dirs(depfile_dir().as_path(), is_alive, DEPFILE_DIR_MAX_AGE)
}

/// [`cleanup_stale_depfile_dirs`] for the depfile root of one cache.
pub fn cleanup_stale_depfile_dirs_in<F>(base: &Path, is_alive: F) -> usize
where
    F: Fn(u32) -> bool,
{
    sweep_depfile_dirs(base, is_alive, DEPFILE_DIR_MAX_AGE)
}

/// [`cleanup_stale_depfile_dirs`] with an explicit base directory and age
/// floor, so tests can exercise both sides of the gate without touching the
/// process-global depfile root or sleeping for a week.
pub(super) fn sweep_depfile_dirs<F>(base: &Path, is_alive: F, max_age: Duration) -> usize
where
    F: Fn(u32) -> bool,
{
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };

    let mut cleaned = 0;
    let mut lock_files = Vec::new();
    for entry in entries.flatten() {
        let path = NormalizedPath::from_dir_entry(&entry);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(pid) = owner_pid(name) else {
            continue;
        };
        if !path.is_dir() {
            if let Some(dir_name) = name.strip_suffix(LOCK_SUFFIX) {
                lock_files.push(NormalizedPath::new(base).join(dir_name));
            }
            continue;
        }
        if sweep_one_depfile_dir(path.as_path(), pid, &is_alive, max_age) {
            cleaned += 1;
        }
    }
    // Lock files whose directory went away with a clean shutdown.
    for dir in lock_files {
        if dir.exists() {
            continue;
        }
        if let Some((_lock, lock_path)) = try_lock_dir(dir.as_path()) {
            if !dir.exists() {
                let _ = std::fs::remove_file(lock_path.as_path());
            }
        }
    }
    cleaned
}

fn owner_pid(name: &str) -> Option<u32> {
    name.split('-').next()?.parse().ok()
}

/// Remove one depfile directory if nobody owns it. The lock stays held over
/// the check and the deletion, so a daemon cannot move in between them.
fn sweep_one_depfile_dir<F>(path: &Path, pid: u32, is_alive: &F, max_age: Duration) -> bool
where
    F: Fn(u32) -> bool,
{
    let Some((lock, lock_path)) = try_lock_dir(path) else {
        return false;
    };
    // Only a claim writes into the file; an empty one is ours, just made.
    let Ok(metadata) = lock.file().metadata() else {
        return false;
    };
    let claimed = metadata.len() > 0;
    // #1165: without a claim a reused PID would pin the directory forever, so
    // age reclaims it regardless of what currently holds that number.
    let expired = !claimed && dir_is_older_than(path, max_age);
    let dead = claimed || !is_alive(pid) || expired;
    let mut removed = false;
    if dead {
        #[cfg(test)]
        before_removal::fire(path);
        match std::fs::remove_dir_all(path) {
            Ok(()) => {
                removed = true;
                let reason = if claimed {
                    "owner_gone"
                } else if expired {
                    "age"
                } else {
                    "dead_pid"
                };
                tracing::info!(path = %path.display(), reason, "removed stale depfile dir");
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), "failed to remove stale depfile dir: {e}");
            }
        }
    }
    // A claimed file stays while its directory does, so the next sweep knows.
    if removed || !claimed {
        let _ = std::fs::remove_file(lock_path.as_path());
    }
    removed
}

/// Is this directory old enough that a live-looking PID can only mean reuse?
///
/// Errs toward "no": an unreadable mtime, or a clock that makes the directory
/// look like it is from the future, both return false. Skipping real debris
/// costs disk until the next sweep; reclaiming a live daemon's depfile
/// directory breaks its build. Same bias as the staging-root age gate.
fn dir_is_older_than(path: &Path, max_age: Duration) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    let Ok(age) = std::time::SystemTime::now().duration_since(modified) else {
        return false;
    };
    age >= max_age
}

fn cleanup_legacy_temp_cache_dir(temp_root: &Path, current_cache_dir: &Path) -> usize {
    let legacy_cache_dir = NormalizedPath::new(temp_root).join(".zccache");
    if path_is_or_contains(&legacy_cache_dir, current_cache_dir) {
        return 0;
    }

    if !is_real_dir(&legacy_cache_dir) {
        return 0;
    }

    match std::fs::remove_dir_all(&legacy_cache_dir) {
        Ok(()) => {
            tracing::info!(path = %legacy_cache_dir.display(), "removed legacy temp cache dir");
            1
        }
        Err(e) => {
            tracing::warn!(
                path = %legacy_cache_dir.display(),
                "failed to remove legacy temp cache dir: {e}"
            );
            0
        }
    }
}

fn cleanup_legacy_temp_depfile_dirs<F>(temp_root: &Path, is_alive: F) -> usize
where
    F: Fn(u32) -> bool,
{
    let entries = match std::fs::read_dir(temp_root) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };

    let mut cleaned = 0;
    for entry in entries.flatten() {
        let path = NormalizedPath::from_dir_entry(&entry);
        let file_name = entry.file_name();
        let name = match file_name.to_str() {
            Some(name) if name.starts_with("zccache-depfiles-") => name,
            _ => continue,
        };

        if !is_real_dir(&path) {
            continue;
        }

        let pid = match legacy_temp_depfile_pid(name) {
            Some(pid) => pid,
            None => continue,
        };

        if is_alive(pid) {
            continue;
        }

        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                cleaned += 1;
                tracing::info!(path = %path.display(), "removed legacy temp depfile dir");
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    "failed to remove legacy temp depfile dir: {e}"
                );
            }
        }
    }
    cleaned
}

fn legacy_temp_depfile_pid(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix("zccache-depfiles-")?;
    suffix.split('-').next()?.parse().ok()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_dir())
        .unwrap_or(false)
}

fn path_is_or_contains(parent: &Path, child: &Path) -> bool {
    if child.starts_with(parent) {
        return true;
    }

    let parent = match NormalizedPath::canonicalize(parent) {
        Ok(parent) => parent,
        Err(_) => return false,
    };
    NormalizedPath::canonicalize(child)
        .map(|child| child.starts_with(parent))
        .unwrap_or(false)
}

/// Lets a test put a daemon between the sweep's checks and its deletion.
#[cfg(test)]
pub(super) mod before_removal {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnOnce(&Path)>;
    thread_local!(static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) });

    pub(crate) fn set(hook: impl FnOnce(&Path) + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn fire(path: &Path) {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook(path);
        }
    }
}

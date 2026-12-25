//! Deleting a `v<VERSION>` store only while nobody uses it (zccache#2509).
//!
//! A store's users are daemons, which hold `.writer.lock` in the store root
//! or in `scopes/<id>/`, and the CLI-only `fetch/` cache, which stamps
//! [`FETCH_LAST_USED_MARKER_FILE`]. A deletion claims every writer lock
//! (creating missing ones), renames the tree aside, checks again under the
//! new name, and only then deletes. Anything that cannot be read counts as
//! in use.
//!
//! The lock files live inside the folder being renamed, so:
//! - Linux and macOS rename with the locks held. A daemon that opened a lock
//!   file before the rename and locks it afterwards sees that the path no
//!   longer names its file and tries again
//!   ([`CacheRootWriterLock::acquire`](crate::cache_root_lock::CacheRootWriterLock::acquire)).
//! - Windows cannot rename a folder with an open file in it, so the locks are
//!   released first and the rename itself fails if anybody has arrived.
//!
//! A cleaner that is killed leaves a `.reclaim-*` folder behind. All renames
//! and deletions happen under `<top>/.reclaim.lock`, which the OS releases
//! with its holder, so the next cleaner that takes it owns any leftover.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use kernal_api::platform::fs::{LinkKind, OwnedFileLock};

use super::retired_store::{LAST_ACTIVE_MARKER_FILE, WRITER_LOCK_FILE_NAME};
use super::scope::SCOPES_DIR;
use crate::NormalizedPath;

/// Directory of the CLI-only `zccache fetch` cache inside a store root.
pub(super) const FETCH_DIR_NAME: &str = "fetch";

/// Name of the marker `zccache fetch` stamps inside `fetch/`.
pub const FETCH_LAST_USED_MARKER_FILE: &str = ".last-used";

/// How long after its last use a `fetch/` cache counts as in use.
pub(super) const FETCH_IDLE_AGE: Duration = Duration::from_secs(72 * 60 * 60);

const RECLAIM_LOCK_FILE_NAME: &str = ".reclaim.lock";
const LEFTOVER_PREFIX: &str = ".reclaim-";

/// Record that the CLI is using the `fetch/` cache of `store`.
///
/// # Errors
/// Returns any I/O error from creating the marker or setting its mtime.
pub fn touch_fetch_activity_marker(store: &Path) -> io::Result<()> {
    let fetch = store.join(FETCH_DIR_NAME);
    std::fs::create_dir_all(&fetch)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(fetch.join(FETCH_LAST_USED_MARKER_FILE))?;
    file.set_modified(SystemTime::now())
}

/// Whether the marker at `path` was stamped less than `max_age` ago, or
/// cannot be read. `missing` is the answer when there is no marker.
pub(super) fn marker_in_use(
    path: &Path,
    now: SystemTime,
    max_age: Duration,
    missing: bool,
) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => !metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= max_age),
        Err(error) if error.kind() == io::ErrorKind::NotFound => missing,
        Err(_) => true,
    }
}

/// Whether the `fetch/` cache of one store root is in use.
///
/// `unmarked` answers for a cache without a marker: CLIs older than the
/// marker leave no sign of use at all.
pub(super) fn fetch_in_use(
    root: &Path,
    now: SystemTime,
    max_age: Duration,
    unmarked: bool,
) -> bool {
    let fetch = root.join(FETCH_DIR_NAME);
    match std::fs::symlink_metadata(&fetch) {
        Ok(_) => marker_in_use(
            &fetch.join(FETCH_LAST_USED_MARKER_FILE),
            now,
            max_age,
            unmarked,
        ),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

/// The directories of `store` that can each have their own user: the store
/// itself and every `scopes/<id>`.
pub(super) fn store_roots(store: &Path) -> io::Result<Vec<NormalizedPath>> {
    let mut roots = vec![NormalizedPath::new(store)];
    let scopes = store.join(SCOPES_DIR);
    match kernal_api::platform::fs::classify(&scopes) {
        Ok(LinkKind::Regular) => {}
        Ok(_) => return Ok(roots),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(roots),
        Err(error) => return Err(error),
    }
    for entry in std::fs::read_dir(&scopes)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            roots.push(entry.path().into());
        }
    }
    Ok(roots)
}

/// Why a store could not be claimed.
#[derive(Debug)]
pub(super) enum ClaimError {
    /// A live process holds a writer lock.
    Held,
    /// A lock or directory could not be read.
    Unknown,
}

/// Exclusive writer locks on every root of one store.
#[derive(Default)]
pub(super) struct StoreLocks {
    /// Keyed by scope id; `None` is the store root itself.
    held: Vec<(Option<OsString>, OwnedFileLock)>,
}

impl StoreLocks {
    /// Claim every root of the store at `base` that is not yet claimed.
    pub(super) fn claim(&mut self, base: &Path) -> Result<(), ClaimError> {
        for root in store_roots(base).map_err(|_| ClaimError::Unknown)? {
            let scope = (root.as_path() != base)
                .then(|| root.file_name().map(OsStr::to_os_string))
                .flatten();
            if self.held.iter().any(|(held, _)| *held == scope) {
                continue;
            }
            let lock = try_lock_file(&root.join(WRITER_LOCK_FILE_NAME))?;
            self.held.push((scope, lock));
        }
        Ok(())
    }

    fn release(&mut self) {
        self.held.clear();
    }
}

fn try_lock_file(path: &Path) -> Result<OwnedFileLock, ClaimError> {
    let file: File = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| ClaimError::Unknown)?;
    kernal_api::platform::fs::try_lock_exclusive_owned(file).map_err(|error| {
        if kernal_api::platform::fs::is_lock_conflict(&error) {
            ClaimError::Held
        } else {
            ClaimError::Unknown
        }
    })
}

/// Outcome of a checked deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Removal {
    Removed,
    /// Somebody is using it, or that cannot be ruled out. Left in place.
    InUse,
    /// The deletion itself failed. Retried by a later pass.
    Failed,
}

/// Rename `path` aside, run `still_unused` on the renamed tree, then delete it.
///
/// Pass `locks` when `path` is the store that holds them. `empty` may delete
/// the content with its own accounting before the folder is removed.
pub(super) fn remove_aside(
    top: &Path,
    path: &Path,
    mut locks: Option<&mut StoreLocks>,
    still_unused: impl FnOnce(&Path) -> bool,
    empty: impl FnOnce(&Path),
) -> Removal {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    let Ok(_reclaim) = try_lock_file(&top.join(RECLAIM_LOCK_FILE_NAME)) else {
        return Removal::InUse;
    };
    if crate::host::is_windows() {
        if let Some(locks) = locks.as_deref_mut() {
            locks.release();
        }
    }
    #[cfg(test)]
    hook::fire(path);
    let aside = top.join(format!(
        "{LEFTOVER_PREFIX}{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::rename(path, &aside).is_err() {
        // On Windows this is how an arriving user shows up.
        return Removal::InUse;
    }
    let claimed = locks.is_none_or(|locks| locks.claim(&aside).is_ok());
    if !(claimed && still_unused(&aside)) {
        // A newcomer may already have made a fresh `path`; the rename then
        // fails and the old tree stays a leftover for a later pass.
        return match std::fs::rename(&aside, path) {
            Ok(()) => Removal::InUse,
            Err(_) => Removal::Failed,
        };
    }
    empty(&aside);
    match std::fs::remove_dir_all(&aside) {
        Ok(()) => Removal::Removed,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Removal::Removed,
        Err(_) => Removal::Failed,
    }
}

/// Delete what a killed or failed cleaner left under `top`.
pub(super) fn remove_leftovers(top: &Path) {
    let Ok(entries) = std::fs::read_dir(top) else {
        return;
    };
    let leftovers: Vec<NormalizedPath> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(LEFTOVER_PREFIX)
        })
        .map(|entry| entry.path().into())
        .collect();
    if leftovers.is_empty() {
        return;
    }
    let Ok(_reclaim) = try_lock_file(&top.join(RECLAIM_LOCK_FILE_NAME)) else {
        return;
    };
    for leftover in leftovers {
        let mut locks = StoreLocks::default();
        if locks.claim(&leftover).is_err() {
            continue;
        }
        if crate::host::is_windows() {
            locks.release();
        }
        let _ = std::fs::remove_dir_all(&leftover);
    }
}

/// Delete one whole store for `zccache clear`, unless somebody uses it.
///
/// `.last-active` is deliberately not consulted: `clear` removes the stores of
/// versions that are not running now.
pub(super) fn remove_unused_store(top: &Path, store: &Path) -> Removal {
    let mut locks = StoreLocks::default();
    if locks.claim(store).is_err() || any_fetch_in_use(store) {
        return Removal::InUse;
    }
    remove_aside(
        top,
        store,
        Some(&mut locks),
        |aside| !any_fetch_in_use(aside),
        |_| {},
    )
}

fn any_fetch_in_use(store: &Path) -> bool {
    let now = SystemTime::now();
    store_roots(store).map_or(true, |roots| {
        roots
            .iter()
            .any(|root| fetch_in_use(root, now, FETCH_IDLE_AGE, false))
    })
}

/// Whether `name` is a store-root file that is not cached content.
pub(super) fn is_root_marker(name: &OsStr) -> bool {
    name == WRITER_LOCK_FILE_NAME || name == LAST_ACTIVE_MARKER_FILE
}

#[cfg(test)]
pub(crate) mod hook {
    //! Lets a test be the user that arrives between a check and the deletion.
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnMut(&Path)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `f` on every watched path this thread is about to act on.
    pub(crate) fn set(f: impl FnMut(&Path) + 'static) {
        HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(f)));
    }

    pub(crate) fn fire(path: &Path) {
        // Taken out while it runs so the arriving user cannot re-enter it.
        let taken = HOOK.with(|hook| hook.borrow_mut().take());
        if let Some(mut f) = taken {
            f(path);
            HOOK.with(|hook| *hook.borrow_mut() = Some(f));
        }
    }
}

#[cfg(test)]
#[path = "store_reclaim_tests.rs"]
mod tests;

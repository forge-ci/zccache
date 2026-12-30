//! Verify the complete filtered inventory off the watch-map shard (#1908, #2539).
//! A failed observation discards the entire candidate snapshot.

use std::collections::HashMap;

use rayon::prelude::*;

use super::TrackedFile;

/// Cheap stat signals for one tracked file, captured in a single pass.
///
/// mtime and size alone cannot distinguish "untouched" from "replaced with an
/// equally long file whose mtime was restored", so the observation also carries
/// the file identity and the Unix `ctime`.
#[derive(Debug, Clone, Default)]
pub(super) struct FileObservation {
    pub(super) mtime_ns: u64,
    pub(super) size: u64,
    pub(super) file_id: Option<crate::platform::fs::identity::FileIdentity>,
    /// Unix `ctime` in nanoseconds, or `0` where the platform exposes none.
    pub(super) inode_change_ns: u64,
}

/// Stat `path` once and record the signals the layer-1 predicate compares.
///
/// `None` when the file is missing or unreadable, which the caller treats as a
/// change. On Unix the identity lookup is a second `stat`, so this stays at two
/// syscalls per file — the same count as the separate `persist::mtime_ns` and
/// `persist::file_size` calls this replaced.
pub(super) fn observe(path: &std::path::Path) -> Option<FileObservation> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime_ns = metadata
        .modified()
        .ok()
        .map(|modified| {
            modified
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64
        })
        .unwrap_or(0);
    Some(FileObservation {
        mtime_ns,
        size: metadata.len(),
        file_id: crate::platform::fs::identity::file_identity(path).ok(),
        inode_change_ns: crate::platform::fs::inode_change_ns(&metadata),
    })
}

/// Layer-1 predicate: every cheap signal the platform can give us matches.
///
/// An unavailable signal is treated as "carries no information" rather than as
/// a difference. `file_identity` can fail transiently — most often on Windows,
/// where it opens the file with all sharing modes — and a `None` compared
/// against a tracked `Some` would otherwise manufacture a mismatch, send the
/// file to layer 2, and store the `None` back, pinning that file to a re-hash
/// on every subsequent check until an identity lookup happens to succeed. It
/// can only cost a missed detection, never a false "run", because layer 2 is
/// still the arbiter of whether content actually changed.
fn unchanged(tracked: &TrackedFile, observed: &FileObservation) -> bool {
    if observed.mtime_ns != tracked.mtime_ns || observed.size != tracked.size {
        return false;
    }
    if observed.inode_change_ns != tracked.inode_change_ns {
        return false;
    }
    match observed.file_id {
        Some(id) => tracked.file_id == Some(id),
        None => true,
    }
}

pub(super) struct Verification {
    pub files: HashMap<String, TrackedFile>,
    pub changed: Vec<String>,
}

/// Reuse the previous hash only for an existing path with unchanged signals.
/// New paths always enter the parallel hash pass, even for empty files.
pub(super) fn collect_verifications(
    scanned: Vec<crate::fingerprint::ScannedFile>,
    previous: &HashMap<String, TrackedFile>,
) -> Result<Verification, String> {
    #[cfg(test)]
    fire_collect_hook();

    let mut files = HashMap::with_capacity(scanned.len());
    let mut candidates = Vec::new();
    for file in scanned {
        let observed = observe(&file.absolute).ok_or_else(|| file.relative.clone())?;
        if let Some(old) = previous
            .get(&file.relative)
            .filter(|old| unchanged(old, &observed))
        {
            files.insert(file.relative, old.clone());
        } else {
            candidates.push((file, observed));
        }
    }

    let hashed = candidates
        .into_par_iter()
        .map(|(file, observed)| {
            let hash = crate::hash::hash_file(&file.absolute).map_err(|_| file.relative.clone())?;
            let mut tracked = TrackedFile::default();
            tracked.observe(&observed, hash.to_hex());
            Ok((file.relative, tracked))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let mut changed = Vec::new();
    for (path, tracked) in hashed {
        if previous
            .get(&path)
            .is_none_or(|old| old.hash_hex != tracked.hash_hex)
        {
            changed.push(path.clone());
        }
        files.insert(path, tracked);
    }
    changed.extend(
        previous
            .keys()
            .filter(|path| !files.contains_key(*path))
            .cloned(),
    );
    Ok(Verification { files, changed })
}

// ── Test seam ───────────────────────────────────────────────────────────────
//
// The regression test for #1908 needs to pause *inside* the verification
// window deterministically so it can prove no watch-map guard is live while
// hashing. Test-only; never called from a production path.
//
// Firing is armed per-thread rather than by a bare `Once`: every test in this
// binary calls `check`, and a process-wide one-shot would be claimed by an
// unrelated test's collect pass before the regression test ever reaches it.
// The thread that calls [`arm_collect_hook`] is the only one that can consume
// the hook, and only once.

#[cfg(test)]
type CollectHook = Box<dyn Fn() + Send + Sync>;

#[cfg(test)]
static COLLECT_HOOK: std::sync::OnceLock<std::sync::Mutex<Option<CollectHook>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
static COLLECT_HOOK_CLAIMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    static COLLECT_HOOK_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn fire_collect_hook() {
    let armed = COLLECT_HOOK_ARMED.with(|a| a.get());
    if !armed {
        return;
    }
    if COLLECT_HOOK_CLAIMED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    // The hook runs while the mutex is held: it is installed once, before the
    // verification thread starts, and fired at most once per process (the
    // claimed flag above), so no other caller can be waiting on this lock.
    if let Some(hook) = COLLECT_HOOK.get() {
        if let Ok(guard) = hook.lock() {
            if let Some(f) = guard.as_ref() {
                f();
            }
        }
    }
}

/// Install the collect hook. Does not arm it — see [`arm_collect_hook`].
#[cfg(test)]
pub(super) fn set_collect_hook(f: impl Fn() + Send + Sync + 'static) {
    *COLLECT_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap() = Some(Box::new(f));
}

/// Let the calling thread's next (and only next) [`collect_verifications`]
/// invoke the installed hook. Call from inside the spawned thread so no other
/// test's collect pass can steal it.
#[cfg(test)]
pub(super) fn arm_collect_hook() {
    COLLECT_HOOK_ARMED.with(|a| a.set(true));
}

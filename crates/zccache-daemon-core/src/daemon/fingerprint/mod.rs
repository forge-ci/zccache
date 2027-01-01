//! Daemon-side fingerprint manager.
//!
//! Watcher events record changes eagerly. Every check also walks the filtered
//! tree and verifies file contents off the watch-map shard (#1908, #2539).

use crate::core::NormalizedPath;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use dashmap::DashMap;
use zccache_fingerprint::RunStatus;

use self::verify::FileObservation;

mod verify;

#[cfg(test)]
mod tests;

/// Key identifying a unique fingerprint watch.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub(crate) struct WatchKey {
    /// Canonicalized root directory being watched.
    pub root: NormalizedPath,
    /// Canonical path to the cache file.
    pub cache_file: NormalizedPath,
    /// Caller-supplied identity (tool version, arguments). Part of the key, so
    /// a record made under other keys, or under none, never matches (#2585).
    pub keys: Vec<String>,
}

/// Per-file tracked entry within a watch.
#[derive(Debug, Clone, Default)]
struct TrackedFile {
    mtime_ns: u64,
    size: u64,
    /// File identity, used by the filesystem-verification pass to catch a replacement
    /// that preserved mtime and size (#1897).
    file_id: Option<crate::platform::fs::identity::FileIdentity>,
    /// Unix `ctime` in nanoseconds, or `0` where the platform exposes none.
    inode_change_ns: u64,
    hash_hex: String,
}

impl TrackedFile {
    /// Record a full content-changing observation.
    fn observe(&mut self, observed: &FileObservation, hash_hex: String) {
        self.apply(observed);
        self.hash_hex = hash_hex;
    }

    /// Record a content-preserving ("smart touch") observation.
    fn refresh(&mut self, observed: &FileObservation) {
        self.apply(observed);
    }

    /// Adopt the cheap stat signals, which `collect_verifications` re-reads
    /// before deciding the file is unchanged.
    fn apply(&mut self, observed: &FileObservation) {
        self.mtime_ns = observed.mtime_ns;
        self.size = observed.size;
        self.file_id = observed.file_id;
        self.inode_change_ns = observed.inode_change_ns;
    }
}

/// Pre-computed metadata for a single changed path in an `on_batch` call.
///
/// Built once per watcher batch *outside* the watch-map lock so the per-watch
/// update loop never holds a DashMap shard lock across filesystem I/O (issue #724).
struct ChangedMeta {
    /// Canonicalized absolute path of the changed file.
    canon: NormalizedPath,
    /// Untracked paths invalidate concurrent scans but must never be opened.
    observation: Option<(FileObservation, String)>,
}

/// State of a single fingerprint watch.
#[allow(dead_code)]
struct WatchState {
    /// Per-file state keyed by relative path (forward slashes).
    files: Arc<HashMap<String, TrackedFile>>,
    /// Whether any file has changed since last mark-success.
    dirty: bool,
    /// Relative paths of files changed since last mark-success (Bug A fix).
    dirty_files: HashSet<String>,
    /// Monotonic counter bumped on each content-changing `on_batch` (Bug B fix).
    generation: u64,
    /// Generation at the time of the last `check` that returned "run".
    checked_generation: u64,
    /// "success", "pending", or "failure".
    status: RunStatus,
    /// Cache algorithm: "hash" or "two-layer".
    cache_type: String,
    /// Root directory (canonical).
    root: NormalizedPath,
}

/// Result of a fingerprint check.
pub(crate) struct FpCheckResult {
    /// "skip" or "run".
    pub decision: String,
    /// Reason string when decision is "run".
    pub reason: Option<String>,
    /// Changed file paths (relative).
    pub changed_files: Vec<String>,
}

/// Daemon-side fingerprint manager.
///
/// Holds in-memory state for all active fingerprint watches. The FS watcher
/// feeds events through `on_batch()` between checks.
pub(crate) struct FingerprintManager {
    watches: DashMap<WatchKey, WatchState>,
}

/// Strip the `\\?\` extended-length prefix on Windows.
/// No-op on other platforms.
fn strip_win_prefix(path: NormalizedPath) -> NormalizedPath {
    crate::platform::fs::path::strip_verbatim_prefix(&path)
}

/// Canonicalize a path, stripping the `\\?\` prefix on Windows.
fn canon(path: &Path) -> NormalizedPath {
    match NormalizedPath::canonicalize(path) {
        Ok(c) => strip_win_prefix(c),
        Err(_) => path.into(),
    }
}

/// Canonicalize a path that may not exist yet.
/// Tries full canonicalization first, then falls back to canonicalizing
/// the parent directory and joining the filename. Used for cache file
/// paths and for watcher event paths (removed files no longer exist).
fn canon_maybe_missing(path: &Path) -> NormalizedPath {
    if let Ok(c) = NormalizedPath::canonicalize(path) {
        return strip_win_prefix(c);
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(cp) = NormalizedPath::canonicalize(parent) {
            return strip_win_prefix(cp).join(name);
        }
    }
    path.into()
}

impl FingerprintManager {
    pub fn new() -> Self {
        Self {
            watches: DashMap::new(),
        }
    }

    /// Check whether files have changed for the given watch.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the fields of Request::FingerprintCheck"
    )]
    pub fn check(
        &self,
        cache_file: &Path,
        cache_type: &str,
        root: &Path,
        extensions: &[String],
        include_globs: &[String],
        exclude: &[String],
        keys: &[String],
    ) -> FpCheckResult {
        let canon_root = canon(root);
        let canon_cf = canon_maybe_missing(cache_file);
        let key = WatchKey {
            root: canon_root.clone(),
            cache_file: canon_cf,
            keys: keys.to_vec(),
        };

        // A batch can land between discovery and publication. Repeat once
        // against the newer snapshot, then request a full run on contention.
        for _ in 0..2 {
            let snapshot = self
                .watches
                .get(&key)
                .map(|w| (Arc::clone(&w.files), w.generation));
            let scanned = match Self::scan_files(&canon_root, extensions, include_globs, exclude) {
                Ok(files) => files,
                Err(e) => return Self::full_run(format!("scan error: {e}")),
            };
            let empty = HashMap::new();
            let previous = snapshot
                .as_ref()
                .map_or(&empty, |(files, _)| files.as_ref());
            let verified = match verify::collect_verifications(scanned, previous) {
                Ok(verified) => verified,
                Err(path) => return Self::full_run(format!("verification failed: {path}")),
            };

            use dashmap::mapref::entry::Entry;
            match (self.watches.entry(key.clone()), snapshot) {
                (Entry::Vacant(entry), None) => {
                    entry.insert(WatchState {
                        files: Arc::new(verified.files),
                        dirty: false,
                        dirty_files: HashSet::new(),
                        generation: 0,
                        checked_generation: 0,
                        status: RunStatus::Pending,
                        cache_type: cache_type.to_string(),
                        root: canon_root,
                    });
                    return Self::full_run("no cache file".into());
                }
                (Entry::Occupied(mut entry), Some((files, generation))) => {
                    let w = entry.get_mut();
                    if w.generation == generation && Arc::ptr_eq(&files, &w.files) {
                        return Self::apply_verifications(w, verified);
                    }
                }
                _ => {} // A concurrent check inserted or invalidated the watch.
            }
        }
        Self::full_run("watch changed during verification".into())
    }

    fn full_run(reason: String) -> FpCheckResult {
        FpCheckResult {
            decision: "run".into(),
            reason: Some(reason),
            changed_files: vec![],
        }
    }

    fn apply_verifications(w: &mut WatchState, verified: verify::Verification) -> FpCheckResult {
        w.files = Arc::new(verified.files);
        if !verified.changed.is_empty() {
            w.dirty_files.extend(verified.changed);
            w.dirty = true;
            w.generation += 1;
        }
        if !w.dirty && w.status == RunStatus::Success {
            return FpCheckResult {
                decision: "skip".into(),
                reason: None,
                changed_files: vec![],
            };
        }

        let reason = if w.dirty {
            "content changed"
        } else if w.status == RunStatus::Failure {
            "previous failure"
        } else {
            "pending"
        };
        w.status = RunStatus::Pending;
        w.checked_generation = w.generation;
        FpCheckResult {
            decision: "run".into(),
            reason: Some(reason.into()),
            changed_files: w.dirty_files.iter().cloned().collect(),
        }
    }

    /// Mark the watch as successful.
    ///
    /// Bug B fix: only clears dirty if no new events arrived since the last
    /// check (generation == checked_generation). If on_batch bumped the
    /// generation between check and mark_success, dirty stays set.
    /// Only the watch checked under the same `keys` is marked.
    pub fn mark_success(&self, cache_file: &Path, keys: &[String]) {
        let canon_cf = canon_maybe_missing(cache_file);
        for mut entry in self.watches.iter_mut() {
            if entry.key().cache_file == canon_cf && entry.key().keys == keys {
                let w = entry.value_mut();
                if w.generation == w.checked_generation {
                    w.dirty = false;
                    w.dirty_files.clear();
                }
                w.status = RunStatus::Success;
                tracing::debug!("fingerprint mark-success: {}", cache_file.display());
                return;
            }
        }
        tracing::debug!(
            "fingerprint mark-success: no watch for {}",
            cache_file.display()
        );
    }

    /// Mark the watch as failed.
    pub fn mark_failure(&self, cache_file: &Path, keys: &[String]) {
        let canon_cf = canon_maybe_missing(cache_file);
        for mut entry in self.watches.iter_mut() {
            if entry.key().cache_file == canon_cf && entry.key().keys == keys {
                entry.value_mut().status = RunStatus::Failure;
                tracing::debug!("fingerprint mark-failure: {}", cache_file.display());
                return;
            }
        }
    }

    /// Invalidate (remove) every watch of this cache file, whatever its keys.
    pub fn invalidate(&self, cache_file: &Path) {
        let canon_cf = canon_maybe_missing(cache_file);
        self.watches.retain(|key, _| key.cache_file != canon_cf);
        tracing::debug!("fingerprint invalidate: {}", cache_file.display());
    }

    /// Called by the watcher consumer when files change on disk.
    ///
    /// For each changed/removed path, checks all watches whose root contains
    /// the path, marks them dirty, and re-hashes only the affected file.
    pub fn on_batch(&self, changed: &[NormalizedPath], removed: &[NormalizedPath]) {
        if changed.is_empty() && removed.is_empty() {
            return;
        }

        // Only a path under a watch root can change a watch, so no other path is
        // opened. The watcher also reports build outputs next to tracked sources.
        // Hashing maps a large file, and the daemon dies with SIGBUS when another
        // process truncates it during the hash, as `ranlib` does to an archive.
        let roots: Vec<_> = self
            .watches
            .iter()
            .map(|entry| (entry.root.clone(), Arc::clone(&entry.files)))
            .collect();
        if roots.is_empty() {
            return;
        }

        // Pre-compute canonical path + stat + content hash for each changed path
        // ONCE, before touching the watch map. The previous implementation did this
        // canonicalize()/hash_file() I/O *inside* `watches.iter_mut()`, holding a
        // DashMap write-shard lock across blocking filesystem reads and repeating
        // the same hash once per watch. Large ESP32/LPC builds register hundreds of
        // watch roots, so a single watcher batch starved every RPC handler waiting
        // on those shards and wedged the daemon (issue #724). Hoisting the I/O out
        // of the lock keeps shard hold-times to in-memory map updates only, and
        // hashes each changed file exactly once instead of once per watch.
        let changed_meta: Vec<ChangedMeta> = changed
            .iter()
            .map(|path| canon(path))
            .filter(|canon_path| roots.iter().any(|(root, _)| canon_path.starts_with(root)))
            .map(|canon_path| {
                let tracked = roots.iter().any(|(root, files)| {
                    canon_path.strip_prefix(root).is_ok_and(|rel| {
                        files.contains_key(&rel.to_string_lossy().replace('\\', "/"))
                    })
                });
                let observation = if tracked {
                    verify::observe(&canon_path).and_then(|observed| {
                        crate::hash::hash_file(&canon_path)
                            .ok()
                            .map(|h| (observed, h.to_hex()))
                    })
                } else {
                    None
                };
                ChangedMeta {
                    canon: canon_path,
                    observation,
                }
            })
            .collect();
        drop(roots);
        let removed_canon: Vec<NormalizedPath> = removed
            .iter()
            .map(|path| canon_maybe_missing(path))
            .collect();

        for mut entry in self.watches.iter_mut() {
            let watch = entry.value_mut();
            let root = &watch.root;

            for cm in &changed_meta {
                if let Ok(rel) = cm.canon.strip_prefix(root) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");

                    // Only a filtered walk may admit new paths. A notification
                    // invalidates in-flight discovery even for unknown paths.
                    if !watch.files.contains_key(&rel_str) {
                        watch.generation += 1;
                        continue;
                    }
                    if let Some((observed, hash)) = &cm.observation {
                        if let Some(file) = Arc::make_mut(&mut watch.files).get_mut(&rel_str) {
                            if file.hash_hex == *hash {
                                file.refresh(observed);
                                continue;
                            }
                            file.observe(observed, hash.clone());
                        }
                    }
                    watch.dirty = true;
                    watch.dirty_files.insert(rel_str);
                    watch.generation += 1;
                }
            }

            for canon_path in &removed_canon {
                if let Ok(rel) = canon_path.strip_prefix(root) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if Arc::make_mut(&mut watch.files).remove(&rel_str).is_some() {
                        watch.dirty = true;
                        watch.dirty_files.insert(rel_str);
                        watch.generation += 1;
                    }
                }
            }
        }
    }

    /// Scan files using the fingerprint library's walk functions.
    fn scan_files(
        root: &Path,
        extensions: &[String],
        include_globs: &[String],
        exclude: &[String],
    ) -> std::result::Result<
        Vec<crate::fingerprint::ScannedFile>,
        crate::fingerprint::FingerprintError,
    > {
        if !include_globs.is_empty() {
            let include_refs: Vec<&str> = include_globs.iter().map(|s| s.as_str()).collect();
            let exclude_refs: Vec<&str> = exclude.iter().map(|s| s.as_str()).collect();
            crate::fingerprint::walk_files_glob(root, &include_refs, &exclude_refs)
        } else {
            let ext_refs: Vec<&str> = extensions.iter().map(|s| s.as_str()).collect();
            let exclude_refs: Vec<&str> = exclude.iter().map(|s| s.as_str()).collect();
            crate::fingerprint::walk_files(root, &ext_refs, &exclude_refs)
        }
    }

    /// Number of active watches (for status/diagnostics).
    #[allow(dead_code)]
    pub fn watch_count(&self) -> usize {
        self.watches.len()
    }
}

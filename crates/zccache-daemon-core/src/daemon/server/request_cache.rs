//! Types backing the request-level fast path and cross-root validation cache.
//!
//! These records describe pre-computed compile-request data so repeated
//! invocations of the same request can skip arg parsing, dep-graph
//! registration, system-include discovery, and response-file expansion.

use super::*;

/// Exclusive full-repo-path namespace key for [`RequestCache`] (forge-ci/soldr#4536).
///
/// Each checkout (`repo_namespace`, derived from the request's key root) owns
/// its own exclusive slot for a given normalized `request_fp`, preventing
/// concurrent or rotating repos and sibling worktrees from clobbering each
/// other's `RequestCacheEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct RequestCacheKey {
    pub(super) repo_namespace: Option<NormalizedPath>,
    pub(super) request_fp: ContentHash,
}

/// Dual-key request-level fast-path cache (forge-ci/soldr#4536).
///
/// * `exclusive` stores one [`RequestCacheEntry`] per `(repo_namespace, request_fp)`
///   so distinct repos or sibling worktrees never clobber each other's
///   same-checkout `HIT_REQUEST` fast path.
/// * `shared_index` maps a root-normalized `request_fp` to a known
///   `cross_root_shareable` exclusive key, allowing a fresh checkout that has
///   no exclusive entry yet to take the `HIT_WORKTREE_REQUEST` fallback without
///   overwriting another checkout's exclusive slot.
pub(super) struct RequestCache {
    exclusive: DashMap<RequestCacheKey, RequestCacheEntry>,
    shared_index: DashMap<ContentHash, RequestCacheKey>,
}

impl RequestCache {
    pub(super) fn new() -> Self {
        Self {
            exclusive: DashMap::new(),
            shared_index: DashMap::new(),
        }
    }

    pub(super) fn insert(&self, request_fp: ContentHash, entry: RequestCacheEntry) {
        let key = RequestCacheKey {
            repo_namespace: entry.root.clone(),
            request_fp,
        };
        if entry.cross_root_shareable {
            self.shared_index.insert(request_fp, key.clone());
        }
        self.exclusive.insert(key, entry);
    }

    /// Probe the checkout's exclusive slot first; on miss with a known key
    /// root, fall back to a `cross_root_shareable` entry via `shared_index`.
    pub(super) fn get_for_root(
        &self,
        request_fp: ContentHash,
        key_root: Option<&NormalizedPath>,
    ) -> Option<dashmap::mapref::one::Ref<'_, RequestCacheKey, RequestCacheEntry>> {
        let exclusive_key = RequestCacheKey {
            repo_namespace: key_root.cloned(),
            request_fp,
        };
        if let Some(entry) = self.exclusive.get(&exclusive_key) {
            return Some(entry);
        }
        key_root?;
        let shared_key = self
            .shared_index
            .get(&request_fp)
            .map(|entry| entry.value().clone())?;
        let entry = self.exclusive.get(&shared_key)?;
        entry.cross_root_shareable.then_some(entry)
    }

    pub(super) fn clear(&self) {
        self.exclusive.clear();
        self.shared_index.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.exclusive.len()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.exclusive.is_empty()
    }

    #[cfg(test)]
    pub(super) fn contains_key(&self, key: &RequestCacheKey) -> bool {
        self.exclusive.contains_key(key)
    }

    #[cfg(test)]
    pub(super) fn contains_shared_fp(&self, request_fp: &ContentHash) -> bool {
        self.shared_index.contains_key(request_fp)
    }

    pub(super) fn trim_at(&self, max_age: Duration, now: Instant) -> usize {
        let mut removed = 0;
        self.exclusive.retain(|_, entry| {
            if cache_entry_expired_at(now, entry.cached_at, max_age) {
                removed += 1;
                false
            } else {
                true
            }
        });
        if self.exclusive.len() > REQUEST_CACHE_MAX_ENTRIES {
            let remaining = self.exclusive.len();
            self.exclusive.clear();
            self.shared_index.clear();
            removed += remaining;
        } else if removed > 0 {
            self.shared_index
                .retain(|_, target| self.exclusive.contains_key(target));
        }
        removed
    }
}

/// Pre-computed compile request data for the request-level fast path.
pub(super) struct RequestCacheEntry {
    pub(super) context_key: ContextKey,
    pub(super) root: Option<NormalizedPath>,
    pub(super) source_path: CachedRequestPath,
    pub(super) output_path: CachedRequestPath,
    /// Issue #643: where the user wants the depfile written on hit.
    /// `Some` when the original miss saw `-MD`/`-MF` flags, `None`
    /// otherwise. Captured as `CachedRequestPath` so cross-worktree
    /// hits (`cross_root_shareable`) get the destination rebased to
    /// the current key root just like `source_path` / `output_path`.
    pub(super) depfile_path: Option<CachedRequestPath>,
    pub(super) input_paths: Vec<CachedRequestPath>,
    pub(super) cross_root_shareable: bool,
    /// A rustc `--test` harness entry, served only to requests whose
    /// admission policy admits harnesses (zccache#1550).
    pub(super) test_harness: bool,
    pub(super) cached_at: std::time::Instant,
}

impl RequestCacheEntry {
    /// Mark whether this entry serves a rustc `--test` harness.
    pub(super) fn for_test_harness(mut self, test_harness: bool) -> Self {
        self.test_harness = test_harness;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct RequestValidationKey {
    pub(super) request_fp: ContentHash,
    pub(super) root: NormalizedPath,
}

pub(super) struct RequestValidationEntry {
    pub(super) artifact_key_hex: String,
    pub(super) clock: Clock,
    pub(super) cached_at: std::time::Instant,
}

pub(super) struct SessionWorktreeRoot {
    pub(super) working_dir: NormalizedPath,
    pub(super) root: Option<NormalizedPath>,
}

#[derive(Clone)]
pub(super) enum CachedRequestPath {
    RootRelative(NormalizedPath),
    Absolute(NormalizedPath),
}

impl CachedRequestPath {
    pub(super) fn capture(path: &Path, key_root: Option<&Path>) -> Self {
        if let Some(root) = key_root {
            if let Ok(relative) = path.strip_prefix(root) {
                return Self::RootRelative(NormalizedPath::new(relative));
            }
        }
        Self::Absolute(NormalizedPath::new(path))
    }

    pub(super) fn resolve(&self, key_root: Option<&Path>) -> NormalizedPath {
        match (self, key_root) {
            (Self::RootRelative(relative), Some(root)) => NormalizedPath::new(root).join(relative),
            (Self::RootRelative(relative), None) | (Self::Absolute(relative), _) => {
                relative.clone()
            }
        }
    }

    pub(super) fn is_root_relative(&self) -> bool {
        matches!(self, Self::RootRelative(_))
    }
}

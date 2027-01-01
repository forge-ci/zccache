//! Small server helpers without a more natural home.

use super::*;

/// Enter an artifact-publication critical section unless shutdown has closed
/// the daemon to new publishers.
///
/// The shutdown flag must be checked *after* acquiring the fair canonical lock:
/// a request may have started before shutdown but queued behind shutdown's
/// writer. In that case it must not publish after the writer drains and the
/// index task has stopped.
pub(super) async fn begin_artifact_publication(
    state: &SharedState,
) -> Option<crate::core::sync::PublicationReadPermit> {
    if state.shutdown_requested.load(Ordering::Acquire) {
        return None;
    }
    let guard = Arc::clone(&state.artifact_publication)
        .read_for(crate::core::sync::OPERATION_TIMEOUT)
        .await;
    if state.shutdown_requested.load(Ordering::Acquire) {
        None
    } else {
        Some(guard)
    }
}

/// Blocking-worker counterpart to [`begin_artifact_publication`].
pub(super) fn begin_artifact_publication_blocking(
    state: &SharedState,
) -> Option<crate::core::sync::PublicationReadPermit> {
    let guard = state
        .artifact_publication
        .blocking_read_for(crate::core::sync::OPERATION_TIMEOUT);
    if state.shutdown_requested.load(Ordering::Acquire) {
        None
    } else {
        Some(guard)
    }
}

/// How many artifact-persist tasks may be in flight concurrently.
///
/// The daemon's persist path writes each cached artifact to disk via
/// `std::fs::write` inside `tokio::task::spawn_blocking`.
///
/// **Sizing (zccache#2390 / gh-runner#866):**
///
/// Capped at `available_parallelism().clamp(4, 8)` by default. This saturates
/// single-container NVMe write concurrency without spawning 32+ concurrent
/// writers per container (which caused 768-way queue collapse across 24
/// containers on DRAM-less NVMe) and also stays within the Windows Defender
/// write-scan ceiling of 8.
///
/// Override with `ZCCACHE_STORE_WORKERS=<N>` (must be ≥ 1, clamped to 1024).
pub(super) fn persist_workers_default() -> usize {
    let env_override = zccache_core::config::EnvKey::ZccacheStoreWorkers.var().ok();
    let parallelism = crate::platform::host::available_parallelism().unwrap_or(8);
    persist_workers_for_parallelism(env_override.as_deref(), parallelism)
}

fn persist_workers_for_parallelism(env_override: Option<&str>, parallelism: usize) -> usize {
    if let Some(v) = env_override {
        if let Ok(n) = v.parse::<usize>() {
            if n >= 1 {
                return n.min(1024);
            }
        }
    }
    parallelism.clamp(4, 8)
}

/// Hash a file using the metadata cache (with watcher-assisted confidence).
pub(super) fn hash_file_via_cache(state: &SharedState, path: &Path) -> Option<ContentHash> {
    // Try metadata cache first (stat-verified hash)
    if let Ok(hash) = state.cache_system.metadata().lookup(path) {
        return Some(hash);
    }
    // Fall back to direct hash
    crate::hash::hash_file(path).ok()
}

/// Hash a normalized path without repeating path normalization in the cache.
pub(super) fn hash_normalized_file_via_cache(
    state: &SharedState,
    path: &NormalizedPath,
) -> Option<ContentHash> {
    if let Ok(hash) = state.cache_system.metadata().lookup_normalized(path) {
        return Some(hash);
    }
    crate::hash::hash_file(path).ok()
}

/// Hash a file using the CacheSystem's metadata cache.
///
/// This stat-verifies the file, hashes if needed (with TOCTOU protection),
/// and caches the result. The file watcher proactively downgrades confidence
/// on changes, ensuring stale hashes are re-computed.
///
/// `clock` should be snapped once at the start of each compile request so all
/// files in a single compilation see a consistent journal clock.
pub(super) fn hash_file(
    cache_system: &CacheSystem,
    path: &Path,
    clock: Clock,
) -> Result<ContentHash, String> {
    let lookup_path = path_for_cache_lookup(path);
    cache_system
        .lookup_since(&lookup_path, clock)
        .map(|r| r.hash)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn path_for_cache_lookup(path: &Path) -> NormalizedPath {
    crate::platform::fs::path::strip_verbatim_prefix(path)
}

/// Watcher silence is evidence only for paths whose events are not filtered.
/// Ignored paths must fall through to the caller's stat/hash validation.
pub(super) fn journal_proves_fresh(
    journal: &crate::fscache::ChangeJournal,
    path: &NormalizedPath,
    since: Clock,
) -> bool {
    static IGNORE: std::sync::LazyLock<crate::watcher::IgnoreFilter> =
        std::sync::LazyLock::new(crate::watcher::IgnoreFilter::default);
    !IGNORE.should_ignore(path.as_path()) && !journal.changed_since(path, since)
}

/// Check if all files in a context's dependency list are unchanged since
/// the given clock. Uses per-file journal tracking instead of global clock
/// comparison, so output file changes (like .o writes) don't invalidate
/// fast-hit entries for unrelated source contexts.
pub(super) fn context_files_fresh(
    state: &SharedState,
    context_key: &ContextKey,
    source_path: &Path,
    since: Clock,
) -> bool {
    let journal = state.cache_system.journal();
    // The watcher drops events for ignored path components even when the
    // daemon itself is healthy. Silence for those paths is not freshness:
    // decline the zero-hash tiers and let the depgraph stat/hash its inputs.
    // This applies to generated includes and rustc externs as well as sources.
    if !journal_proves_fresh(journal, &source_path.into(), since) {
        return false;
    }
    if let Some(includes) = state.dep_graph.load().get_includes(context_key) {
        for header in &includes {
            if !journal_proves_fresh(journal, header, since) {
                return false;
            }
        }
    }
    // Force-includes (`-include`, `-include-pch`) are key inputs too. A PCH
    // binary regenerated under an ignored `build/` directory has no watcher
    // event, so silence here must not authorize a zero-hash hit (#1609).
    if let Some(force_includes) = state.dep_graph.load().get_force_includes(context_key) {
        for path in &force_includes {
            if !journal_proves_fresh(journal, path, since) {
                return false;
            }
        }
    }
    if let Some(externs) = state.dep_graph.load().get_rustc_externs(context_key) {
        for (_, path) in &externs {
            if !journal_proves_fresh(journal, path, since) {
                return false;
            }
        }
    }
    true
}

/// Validate the fast entry's artifact against stat-checked input hashes and
/// current Rust env-deps. Watcher silence alone cannot prove unchanged bytes.
pub(super) fn context_artifact_is_fresh(
    state: &SharedState,
    context_key: &ContextKey,
    source_path: &Path,
    since: Clock,
    client_env: Option<&[(String, String)]>,
    expected_artifact: &str,
) -> bool {
    context_artifact_is_fresh_with(
        state,
        context_key,
        source_path,
        since,
        client_env,
        expected_artifact,
        None,
    )
}

/// Stat-validated input hashes shared by the units of one multi-file request.
///
/// #1987 made every fast hit stat-verify each recorded input (source plus
/// every resolved header). The units of one `-c a.cpp b.cpp ...` request
/// share nearly all of their headers, so without sharing, a 50-unit request
/// over ~110 headers re-stats and re-normalizes the same paths ~5,500 times.
/// Units of one request are checked concurrently in arbitrary order, so one
/// verdict per path for the whole request is the same contract.
pub(super) type InputHashMemo = dashmap::DashMap<NormalizedPath, Option<ContentHash>>;

/// [`context_artifact_is_fresh`], consulting and filling `memo` when given.
pub(super) fn context_artifact_is_fresh_with(
    state: &SharedState,
    context_key: &ContextKey,
    source_path: &Path,
    since: Clock,
    client_env: Option<&[(String, String)]>,
    expected_artifact: &str,
    memo: Option<&InputHashMemo>,
) -> bool {
    if !context_files_fresh(state, context_key, source_path, since) {
        return false;
    }
    let recorded_env_deps = recorded_root_relative_env_deps(state, context_key, client_env);
    let graph = state.dep_graph.load();
    let includes = graph.get_includes(context_key).unwrap_or_default();
    graph
        .try_fast_hit_for_artifact_with_normalized_inputs(
            context_key,
            expected_artifact,
            |path| {
                if let Some(known) = memo.and_then(|memo| memo.get(path).map(|entry| *entry)) {
                    return known;
                }
                // No memo shard guard is held across the stat.
                let hash = state
                    .cache_system
                    .metadata()
                    .get_cached_hash_if_stat_valid(path);
                if let Some(memo) = memo {
                    memo.insert(path.clone(), hash);
                }
                hash
            },
            |name| {
                rustc_env_dep_lookup_value(
                    &recorded_env_deps,
                    client_env,
                    name,
                    source_path,
                    &includes,
                )
            },
        )
        .is_some()
}

/// Look up an artifact by key, falling through to the on-disk
/// [`ArtifactStore`] when the in-memory [`SharedState::artifacts`] DashMap
/// has not yet been hydrated.
///
/// # Why the fallthrough is required
///
/// Daemon startup spawns a background task that copies every entry from
/// `state.artifact_store` (loaded synchronously by `ArtifactStore::open`)
/// into `state.artifacts`. The daemon begins accepting IPC requests
/// immediately, before that background task finishes. Without this
/// helper, the warm-after-restore window (`soldr load` → first compile)
/// reports MISS on every lookup until the DashMap catches up — measured
/// at 0/115 hits on the medium fixture's `cold-tar-untar-warm`
/// scenario (perf-cluster run 26255457227).
///
/// The DashMap is a cache *of* the on-disk store; the on-disk store is
/// the source of truth for artifact existence. Lookups now:
/// 1. Hit the in-memory DashMap (fast path; populated by stores +
///    background load).
/// 2. On miss, consult the in-memory hashmap that backs
///    [`ArtifactStore::open`] (also fast — already hydrated from
///    `index.bin` at daemon bind time).
/// 3. On disk-store hit, hydrate the DashMap so subsequent lookups
///    skip the fallback entirely.
///
/// # Guard lifetime
///
/// The returned value owns an allocation-free artifact clone and a read lease
/// on the artifact-publication barrier. The DashMap guard therefore exists
/// only long enough to clone one `Arc`; filesystem payload discovery and
/// access checkpointing never hold a shard lock. Disk maintenance and Clear
/// take the barrier's write side, so they cannot delete files or order an
/// index removal ahead of an already-started hit.
pub(super) struct CachedArtifactLookup {
    // Field order releases publication before a last cached-record owner can
    // recursively clean a private staging plan, including during unwind.
    _publication_guard: crate::core::sync::PublicationReadPermit,
    cached: CachedArtifact,
}

impl CachedArtifactLookup {
    /// Separate publication from the owned record for delivery. Tuple field
    /// order also releases publication first if the result is discarded.
    pub(super) fn into_parts(self) -> (crate::core::sync::PublicationReadPermit, CachedArtifact) {
        (self._publication_guard, self.cached)
    }

    fn new(
        cached: CachedArtifact,
        publication_guard: crate::core::sync::PublicationReadPermit,
    ) -> Self {
        Self {
            _publication_guard: publication_guard,
            cached,
        }
    }
}

impl std::ops::Deref for CachedArtifactLookup {
    type Target = CachedArtifact;

    fn deref(&self) -> &Self::Target {
        &self.cached
    }
}

pub(super) fn lookup_artifact_with_disk_fallback(
    state: &SharedState,
    key_hex: &str,
) -> Option<CachedArtifactLookup> {
    // Maintenance/Clear already owns or is queued for the write side. Treat
    // this as a cache miss instead of making a request wait behind destructive
    // work. The canonical fair RwLock also rejects new readers once a writer queues.
    let publication_guard = Arc::clone(&state.artifact_publication)
        .try_read_owned()
        .ok()?;
    if let Some(entry) = state.artifacts.get(key_hex) {
        return Some(CachedArtifactLookup::new(
            entry.value().clone(),
            publication_guard,
        ));
    }
    // Issue #784 phase 2d: the artifact-index blob is no longer read at
    // bind time — `bind_with_cache_dir` constructs an empty store and a
    // background `spawn_blocking` calls `load_from_disk`. If a lookup
    // races ahead of that load, fall through to the disk read on the
    // spot so this helper's contract ("DashMap miss → on-disk fallback
    // hit") still holds. Idempotent: the background loader and this
    // synchronous path can both insert the same entries; DashMap
    // inserts are last-writer-wins of equivalent values, so the live
    // store converges. We swap `artifact_store_loaded` to `true`
    // afterwards so subsequent misses (including from other request
    // handlers) skip the disk read.
    if !state
        .artifact_store_loaded
        .load(std::sync::atomic::Ordering::Acquire)
    {
        // The index lives in the KV store when one is open; `index.bin` is
        // only its legacy form and is absent after a KV shutdown.
        let kv = state.kv_store_if_open();
        if let Err(error) =
            kv_checkpoint::load_artifact_store(kv.as_deref(), &state.artifact_store)
        {
            tracing::warn!(%error, "on-demand artifact index load failed");
        }
        state
            .artifact_store_loaded
            .store(true, std::sync::atomic::Ordering::Release);
    }
    let (publication_guard, meta) = match state.artifact_store.get(key_hex) {
        Some(meta) => (publication_guard, meta),
        None => {
            // #1864: release publication before the shared-tier read so slow
            // shared storage never holds a watched permit.
            drop(publication_guard);
            super::shared_tier::import_shared_artifact(state, key_hex)?
        }
    };
    let cached = CachedArtifact::from_index(meta);
    let cached = state
        .artifacts
        .entry(key_hex.to_string())
        .or_insert(cached)
        .clone();
    Some(CachedArtifactLookup::new(cached, publication_guard))
}

/// Refresh an artifact's maintenance-visible access time at most once per
/// hour. The in-memory timestamp protects hot entries immediately; the
/// throttled index update preserves that access across daemon restarts without
/// adding a clock read or WAL write to every cache hit (issue #1148).
pub(super) fn record_artifact_access(
    state: &SharedState,
    key_hex: &str,
    artifact: &CachedArtifact,
    now: Instant,
) {
    if let Some(stored_at_secs) = artifact.record_access(now) {
        let _ = state.index_writer_tx.send(IndexWriterCommand::Touch(
            key_hex.to_string(),
            stored_at_secs,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{persist_workers_default, persist_workers_for_parallelism};

    #[test]
    fn persist_workers_default_clamped_across_1_to_64_cpus() {
        for cpus in 1..=64 {
            let workers = persist_workers_for_parallelism(None, cpus);
            assert!(
                (4..=8).contains(&workers),
                "expected persist workers in [4, 8] for {cpus} CPUs, got {workers}"
            );
            assert_eq!(workers, cpus.clamp(4, 8));
        }
        if zccache_core::config::EnvKey::ZccacheStoreWorkers
            .get_os()
            .is_none()
        {
            let workers = persist_workers_default();
            assert!(
                (4..=8).contains(&workers),
                "persist_workers_default() should be in [4, 8], got {workers}"
            );
        }
    }

    #[test]
    fn persist_workers_honors_explicit_override() {
        assert_eq!(persist_workers_for_parallelism(Some("1"), 64), 1);
        assert_eq!(persist_workers_for_parallelism(Some("16"), 4), 16);
        assert_eq!(persist_workers_for_parallelism(Some("2048"), 8), 1024);
        assert_eq!(persist_workers_for_parallelism(Some("0"), 64), 8);
        assert_eq!(persist_workers_for_parallelism(Some("not-a-number"), 2), 4);
    }
}

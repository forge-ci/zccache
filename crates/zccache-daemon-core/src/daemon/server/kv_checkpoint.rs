//! Live daemon Fjall KV bringup and checkpoint bridge (soldr#4705 / Track 1A).
//!
//! Routes live daemon persistence for `depgraph`, `artifact_index`,
//! `metadata.bin`, `compiler_hash.bin`, and `system_includes.bin` exclusively
//! through `<cache_dir>/kv/` (`FjallMetadataStore`) using `PersistMode::Buffer`
//! on the hot path and idle-gated `checkpoint_idle()`, while preserving
//! `.staged-v2/` blobs on disk (WiscKey pattern) and supporting transparent
//! one-way read migration from legacy `.bin` snapshots on first boot.

use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::artifact::{ArtifactIndex, ArtifactStore};
use crate::core::kv_store::{FjallMetadataStore, SingletonMetaKind};
use crate::depgraph::{DepGraph, DepGraphLoadOutcome, SystemIncludeCache};
use crate::fscache::MetadataCache;

use super::compiler_hash::CompilerHashCache;

/// Default live daemon KV repo keyspace when no explicit repo shard is bound.
pub(super) const DEFAULT_KV_REPO: &str = "default";
const SINGLETON_SNAPSHOT_KEY: &[u8] = b"snapshot";

/// Open the daemon-exclusive Fjall store under `<cache_dir>/kv/`.
/// Logs a warning and returns `None` only if the directory cannot be created or
/// opened (e.g. a read-only test fixture).
pub(super) fn open_daemon_kv(cache_dir: &Path) -> Option<Arc<FjallMetadataStore>> {
    let kv_dir = crate::core::NormalizedPath::new(cache_dir).join("kv");
    #[cfg(any(test, feature = "test-support"))]
    let open_result = FjallMetadataStore::open(
        &kv_dir,
        crate::core::kv_store::FjallStoreConfig {
            cache_size_bytes: 2 * 1024 * 1024,
            max_resident_bytes: 4 * 1024 * 1024,
            ..crate::core::kv_store::FjallStoreConfig::default()
        },
    );
    #[cfg(not(any(test, feature = "test-support")))]
    let open_result = FjallMetadataStore::open_default(&kv_dir);
    match open_result {
        Ok(store) => Some(Arc::new(store)),
        Err(error) => {
            tracing::warn!(
                path = %kv_dir.display(),
                %error,
                "failed to open daemon Fjall KV store; falling back to legacy persistence"
            );
            None
        }
    }
}

/// Load `MetadataCache` from Fjall first, falling back one-way to legacy `metadata.bin`.
pub(super) fn load_metadata(
    kv: Option<&FjallMetadataStore>,
    legacy_path: &Path,
) -> io::Result<MetadataCache> {
    if let Some(store) = kv {
        if let Some(bytes) =
            store.get_singleton_meta(SingletonMetaKind::FscacheMetadata, SINGLETON_SNAPSHOT_KEY)?
        {
            return MetadataCache::decode_snapshot_bytes(&bytes);
        }
    }
    MetadataCache::load_from_disk(legacy_path)
}

/// Persist `MetadataCache` into Fjall (no legacy `metadata.bin` rewrite when KV is active).
pub(super) fn save_metadata(
    kv: Option<&FjallMetadataStore>,
    cache: &MetadataCache,
    legacy_path: &Path,
) -> io::Result<()> {
    let Some(store) = kv else {
        return cache.save_to_disk(legacy_path);
    };
    let Some(bytes) = cache.encode_snapshot_bytes()? else {
        return Ok(());
    };
    store.put_singleton_meta(
        SingletonMetaKind::FscacheMetadata,
        SINGLETON_SNAPSHOT_KEY,
        &bytes,
    )?;
    store.flush_buffered()
}

/// Load `CompilerHashCache` from Fjall first, falling back one-way to legacy `compiler_hash.bin`.
pub(super) fn load_compiler_hashes(
    kv: Option<&FjallMetadataStore>,
    legacy_path: &Path,
) -> io::Result<CompilerHashCache> {
    if let Some(store) = kv {
        if let Some(bytes) =
            store.get_singleton_meta(SingletonMetaKind::CompilerHash, SINGLETON_SNAPSHOT_KEY)?
        {
            return CompilerHashCache::decode_snapshot_bytes(&bytes);
        }
    }
    CompilerHashCache::load_from_disk(legacy_path)
}

/// Persist `CompilerHashCache` into Fjall (no legacy `compiler_hash.bin` rewrite when KV is active).
pub(super) fn save_compiler_hashes(
    kv: Option<&FjallMetadataStore>,
    cache: &CompilerHashCache,
    legacy_path: &Path,
) -> io::Result<()> {
    let Some(store) = kv else {
        return cache.save_to_disk(legacy_path);
    };
    let Some(bytes) = cache.encode_snapshot_bytes()? else {
        return Ok(());
    };
    store.put_singleton_meta(
        SingletonMetaKind::CompilerHash,
        SINGLETON_SNAPSHOT_KEY,
        &bytes,
    )?;
    store.flush_buffered()
}

/// Load `SystemIncludeCache` from Fjall first, falling back one-way to legacy `system_includes.bin`.
pub(super) fn load_system_includes(
    kv: Option<&FjallMetadataStore>,
    legacy_path: &Path,
) -> io::Result<SystemIncludeCache> {
    if let Some(store) = kv {
        if let Some(bytes) =
            store.get_singleton_meta(SingletonMetaKind::SystemIncludes, SINGLETON_SNAPSHOT_KEY)?
        {
            return SystemIncludeCache::decode_snapshot_bytes(&bytes);
        }
    }
    SystemIncludeCache::load_from_disk(legacy_path)
}

/// Persist `SystemIncludeCache` into Fjall (no legacy `system_includes.bin` rewrite when KV is active).
pub(super) fn save_system_includes(
    kv: Option<&FjallMetadataStore>,
    cache: &SystemIncludeCache,
    legacy_path: &Path,
) -> io::Result<()> {
    let Some(store) = kv else {
        return cache.save_to_disk(legacy_path);
    };
    let Some(bytes) = cache.encode_snapshot_bytes()? else {
        return Ok(());
    };
    store.put_singleton_meta(
        SingletonMetaKind::SystemIncludes,
        SINGLETON_SNAPSHOT_KEY,
        &bytes,
    )?;
    store.flush_buffered()
}

/// Load `DepGraph` from Fjall first; if Fjall has no depgraph rows yet, fall
/// back one-way to legacy `depgraph.bin` via `classify_load`.
pub(super) fn load_depgraph(
    kv: Option<&FjallMetadataStore>,
    legacy_path: &Path,
) -> DepGraphLoadOutcome {
    if let Some(store) = kv {
        match store.list_depgraph_entries(DEFAULT_KV_REPO) {
            Ok(rows) if !rows.is_empty() => match DepGraph::load_from_fjall(store, DEFAULT_KV_REPO)
            {
                Ok(graph) => return DepGraphLoadOutcome::Loaded { graph },
                Err(error) => {
                    tracing::warn!(%error, "failed to load depgraph from Fjall; falling back to legacy snapshot");
                }
            },
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "failed to scan Fjall depgraph keyspace; falling back to legacy snapshot");
            }
        }
    }
    crate::depgraph::classify_load(legacy_path)
}

/// Persist `DepGraph` into Fjall (or legacy file when KV is unavailable).
pub(super) fn save_depgraph(
    kv: Option<&FjallMetadataStore>,
    graph: &DepGraph,
    legacy_path: &Path,
    inflight_compiles: usize,
) -> Result<(), crate::depgraph::SnapshotError> {
    let Some(store) = kv else {
        return crate::depgraph::save_to_file(graph, legacy_path);
    };
    if crate::depgraph::take_injected_save_failure_for_tests(legacy_path) {
        return Err(crate::depgraph::SnapshotError::Io(io::Error::other(
            "injected depgraph save failure for test",
        )));
    }
    let _ = graph.save_to_fjall(store, DEFAULT_KV_REPO)?;
    let _ = store
        .checkpoint_idle(inflight_compiles)
        .map_err(crate::depgraph::SnapshotError::Io)?;
    Ok(())
}

/// Load `ArtifactStore` rows from Fjall into `store`; if Fjall has no rows yet,
/// fall back one-way to legacy `index.bin` via `store.load_from_disk()`.
pub(super) fn load_artifact_store(
    kv: Option<&FjallMetadataStore>,
    store: &ArtifactStore,
) -> io::Result<usize> {
    if let Some(kv_store) = kv {
        let rows = kv_store.list_artifact_index_entries(DEFAULT_KV_REPO)?;
        if !rows.is_empty() {
            let mut batch = Vec::with_capacity(rows.len());
            for (key_bytes, val_bytes) in rows {
                let key = String::from_utf8(key_bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
                let meta: ArtifactIndex = bincode::deserialize(&val_bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
                batch.push((key, meta));
            }
            let count = batch.len();
            // A load must not replace a row published since the daemon started.
            store.fill_missing(batch);
            return Ok(count);
        }
    }
    store.load_from_disk()?;
    Ok(store.len())
}

/// Flush a delta batch of artifact index rows into Fjall with `PersistMode::Buffer`.
pub(super) fn put_artifact_delta_to_kv(
    kv: &FjallMetadataStore,
    entries: &[(String, ArtifactIndex)],
) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut batch = Vec::with_capacity(entries.len());
    for (key, meta) in entries {
        let encoded = bincode::serialize(meta)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        batch.push((key.as_bytes().to_vec(), encoded));
    }
    kv.put_artifact_index_batch(DEFAULT_KV_REPO, &batch)
}

/// Sync the full in-memory `ArtifactStore` into Fjall (used at shutdown/drop
/// checkpoint when KV is active) without writing `index.bin`.
pub(super) fn sync_artifact_store(
    kv: Option<&FjallMetadataStore>,
    store: &ArtifactStore,
) -> io::Result<()> {
    let Some(kv_store) = kv else {
        return store.flush();
    };
    let _ = store.sync_to_fjall(kv_store, DEFAULT_KV_REPO)?;
    Ok(())
}

/// Idle-gated checkpoint of the daemon's Fjall store.
pub(super) fn checkpoint_idle(
    kv: Option<&FjallMetadataStore>,
    inflight_compiles: usize,
) -> io::Result<()> {
    if let Some(store) = kv {
        let _ = store.checkpoint_idle(inflight_compiles)?;
    }
    Ok(())
}

/// Synchronous flush helper for embedded drop/flush paths: persists
/// `artifact_store`, `metadata`, `compiler_hash`, and `system_includes` via
/// Fjall (or legacy files if KV is unavailable).
pub(super) fn save_embedded_artifact_store(state: &super::SharedState) -> Result<(), String> {
    if state.artifact_store.is_empty() && state.kv_store_if_open().is_none() {
        return Ok(());
    }
    let kv = state.kv_store();
    sync_artifact_store(kv.as_deref(), &state.artifact_store).map_err(|error| error.to_string())
}

pub(super) fn save_embedded_metadata(state: &super::SharedState) -> Result<(), String> {
    if state.cache_system.metadata().is_empty() && state.kv_store_if_open().is_none() {
        return Ok(());
    }
    let kv = state.kv_store();
    save_metadata(
        kv.as_deref(),
        state.cache_system.metadata(),
        state.metadata_path.as_path(),
    )
    .map_err(|error| error.to_string())
}

pub(super) fn save_embedded_compiler_hashes(state: &super::SharedState) -> Result<(), String> {
    if state.compiler_hash_cache.entries.is_empty() && state.kv_store_if_open().is_none() {
        return Ok(());
    }
    let kv = state.kv_store();
    save_compiler_hashes(
        kv.as_deref(),
        &state.compiler_hash_cache,
        state.compiler_hash_cache_path.as_path(),
    )
    .map_err(|error| error.to_string())
}

pub(super) fn save_embedded_system_includes(
    state: &super::SharedState,
    includes: &SystemIncludeCache,
) -> Result<(), String> {
    if includes.is_empty() && state.kv_store_if_open().is_none() {
        return Ok(());
    }
    let kv = state.kv_store();
    save_system_includes(
        kv.as_deref(),
        includes,
        state.system_includes_cache_path.as_path(),
    )
    .map_err(|error| error.to_string())
}

pub(super) fn save_embedded_depgraph(
    state: &super::SharedState,
    dg: &DepGraph,
    legacy_path: &Path,
) -> Result<(), String> {
    if dg.stats().context_count == 0 && state.kv_store_if_open().is_none() {
        if crate::depgraph::take_injected_save_failure_for_tests(legacy_path) {
            return Err("injected depgraph save failure for test".to_string());
        }
        state
            .dep_graph_persisted
            .store(true, std::sync::atomic::Ordering::Release);
        return Ok(());
    }
    let kv = state.kv_store();
    if kv.is_none() {
        if let Some(parent) = legacy_path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
    }
    save_depgraph(kv.as_deref(), dg, legacy_path, 0).map_err(|error| error.to_string())?;
    state
        .dep_graph_persisted
        .store(true, std::sync::atomic::Ordering::Release);
    Ok(())
}

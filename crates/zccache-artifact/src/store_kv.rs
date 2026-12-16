//! Per-repo Fjall KV persistence for [`ArtifactStore`] metadata (soldr#4705).
//!
//! Preserves WiscKey blob separation: compiler outputs stay untouched in
//! `artifacts/.staged-v2/` on the filesystem while index metadata rows live in
//! per-repo Fjall keyspaces with `PersistMode::Buffer`.

use std::io;
use std::path::Path;

use zccache_core::kv_store::FjallMetadataStore;

use crate::{ArtifactIndex, ArtifactStore};

impl ArtifactStore {
    /// Persist all in-memory [`ArtifactIndex`] rows into `store` under
    /// `repo_id`'s isolated keyspace using `PersistMode::Buffer`.
    /// Never moves or copies `.staged-v2/` output blobs on disk.
    pub fn sync_to_fjall(&self, store: &FjallMetadataStore, repo_id: &str) -> io::Result<usize> {
        let was_dirty = self.take_dirty();
        let pending_keys: Vec<String> = self
            .pending
            .iter()
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|key| self.pending.remove(&key).map(|(k, ())| k))
            .collect();
        let was_cleared = self
            .clear_requested
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        let was_migrating = self
            .migration_requested
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        let restore_dirty = || {
            if was_dirty {
                self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            for key in &pending_keys {
                self.pending.insert(key.clone(), ());
            }
            if was_cleared {
                self.clear_requested
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            if was_migrating {
                self.migration_requested
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        };

        let rows = self.load_all();
        let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(rows.len());
        for (key, meta) in &rows {
            let encoded = match bincode::serialize(meta) {
                Ok(bytes) => bytes,
                Err(err) => {
                    restore_dirty();
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string()));
                }
            };
            batch.push((key.as_bytes().to_vec(), encoded));
        }
        let count = batch.len();
        if let Err(err) = store.put_artifact_index_batch(repo_id, &batch) {
            restore_dirty();
            return Err(err);
        }
        Ok(count)
    }

    /// Reconstruct an [`ArtifactStore`] from `repo_id`'s Fjall keyspace.
    pub fn load_from_fjall(
        store: &FjallMetadataStore,
        repo_id: &str,
        legacy_index_path: &Path,
    ) -> io::Result<Self> {
        let loaded = Self::open_empty(legacy_index_path);
        for (key_bytes, val_bytes) in store.list_artifact_index_entries(repo_id)? {
            let key = String::from_utf8(key_bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
            let meta: ArtifactIndex = bincode::deserialize(&val_bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
            loaded.entries.insert(key, meta);
        }
        Ok(loaded)
    }
}

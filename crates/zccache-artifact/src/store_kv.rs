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
        let rows = self.load_all();
        let mut batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(rows.len());
        for (key, meta) in &rows {
            let encoded = bincode::serialize(meta)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
            batch.push((key.as_bytes().to_vec(), encoded));
        }
        let count = batch.len();
        store.put_artifact_index_batch(repo_id, &batch)?;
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
            loaded.insert(&key, &meta);
        }
        Ok(loaded)
    }
}

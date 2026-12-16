//! Per-repo Fjall KV persistence for [`DepGraph`] (soldr#4705).
//!
//! Stores each [`ContextEntrySnapshot`] and [`FileEntrySnapshot`] as its own
//! key inside `FjallMetadataStore`'s per-repo keyspace using
//! `PersistMode::Buffer` (0 hot-path `fsync`, <1.2× on-disk amplification,
//! eliminating the 2× `depgraph.bin` + `depgraph.entries/` rewrite cliff).

use bincode::Options;
use zccache_core::kv_store::FjallMetadataStore;

use super::super::graph::DepGraph;
use super::{
    ContextEntrySnapshot, DepGraphSnapshot, FileEntrySnapshot, SnapshotError, SnapshotStats,
};

const KEY_CTX_PREFIX: &[u8] = b"c:";
const KEY_FILE_PREFIX: &[u8] = b"f:";

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .allow_trailing_bytes()
}

impl DepGraph {
    /// Persist all contexts and file records of this graph into `store` under
    /// `repo_id`'s isolated keyspace using buffered commits (`PersistMode::Buffer`).
    pub fn save_to_fjall(
        &self,
        store: &FjallMetadataStore,
        repo_id: &str,
    ) -> Result<usize, SnapshotError> {
        let was_dirty = self.take_dirty();
        let pending: Vec<_> = self
            .pending_contexts
            .iter()
            .map(|entry| *entry.key())
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|key| self.pending_contexts.remove(&key))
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
            for (key, stamp) in &pending {
                self.pending_contexts.entry(*key).or_insert(*stamp);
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

        let snapshot = self.to_snapshot();
        let mut batch: Vec<(Vec<u8>, Vec<u8>)> =
            Vec::with_capacity(snapshot.contexts.len() + snapshot.files.len());
        for ctx in &snapshot.contexts {
            let mut key = Vec::with_capacity(KEY_CTX_PREFIX.len() + 32);
            key.extend_from_slice(KEY_CTX_PREFIX);
            key.extend_from_slice(&ctx.context_key);
            let val = match codec().serialize(ctx) {
                Ok(bytes) => bytes,
                Err(e) => {
                    restore_dirty();
                    return Err(SnapshotError::Corrupt(format!("serialize ctx: {e}")));
                }
            };
            batch.push((key, val));
        }
        for file in &snapshot.files {
            let mut key = Vec::with_capacity(KEY_FILE_PREFIX.len() + file.path.len());
            key.extend_from_slice(KEY_FILE_PREFIX);
            key.extend_from_slice(file.path.as_bytes());
            let val = match codec().serialize(file) {
                Ok(bytes) => bytes,
                Err(e) => {
                    restore_dirty();
                    return Err(SnapshotError::Corrupt(format!("serialize file: {e}")));
                }
            };
            batch.push((key, val));
        }
        let count = batch.len();
        if let Err(e) = store.put_depgraph_batch(repo_id, &batch) {
            restore_dirty();
            return Err(SnapshotError::Io(e));
        }
        Ok(count)
    }

    /// Reconstruct a [`DepGraph`] from `repo_id`'s isolated Fjall keyspace.
    pub fn load_from_fjall(
        store: &FjallMetadataStore,
        repo_id: &str,
    ) -> Result<Self, SnapshotError> {
        let rows = store
            .list_depgraph_entries(repo_id)
            .map_err(SnapshotError::Io)?;
        let mut files = Vec::new();
        let mut contexts = Vec::new();
        for (key, val) in rows {
            if key.starts_with(KEY_CTX_PREFIX) {
                let ctx: ContextEntrySnapshot = codec()
                    .deserialize(&val)
                    .map_err(|e| SnapshotError::Corrupt(format!("deserialize ctx: {e}")))?;
                contexts.push(ctx);
            } else if key.starts_with(KEY_FILE_PREFIX) {
                let file: FileEntrySnapshot = codec()
                    .deserialize(&val)
                    .map_err(|e| SnapshotError::Corrupt(format!("deserialize file: {e}")))?;
                files.push(file);
            }
        }
        let file_count = files.len() as u64;
        let context_count = contexts.len() as u64;
        Ok(Self::from_snapshot(DepGraphSnapshot {
            files,
            contexts,
            stats: SnapshotStats {
                saved_at_epoch_secs: 0,
                file_count,
                context_count,
            },
        }))
    }
}

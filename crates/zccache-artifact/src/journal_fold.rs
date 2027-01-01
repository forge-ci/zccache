//! Folding batches so that the result survives layered publication
//! (zccache#2520), and how a reader notices a fold.

use super::*;

/// Start of the name of every batch written by a fold. Names are otherwise
/// hashes and no daemon reads meaning into them, so older ones are unaffected.
const FOLD_MARK: [u8; 8] = *b"zc-fold\0";

impl Journal<'_> {
    /// Whether a fold ran since `covered` was listed: a listed batch vanished,
    /// or a fold result appeared, which a fold publishes before removing any.
    pub(super) fn folded_since(&self, kv: &KvStore, covered: &[Key]) -> io::Result<bool> {
        let listed = kv.namespace_keys(&self.records).map_err(kv_error)?;
        let listed: HashSet<_> = listed.into_iter().map(|key| key.0).collect();
        let known: HashSet<_> = covered.iter().map(|key| key.0).collect();
        Ok(!known.is_subset(&listed)
            || listed
                .difference(&known)
                .any(|name| name.starts_with(&FOLD_MARK)))
    }

    /// Replace the batches of `view` with one batch holding `bytes`, their
    /// merged rows including deletions. The checkpoint is left alone: it has
    /// one fixed name, so a second filesystem layer would hide it, while
    /// batches of different layers merge (zccache#2520). Older daemons read the
    /// result as an ordinary batch.
    ///
    /// Requires the cache-root writer lease.
    pub fn fold(&self, view: &JournalView, bytes: &[u8]) -> io::Result<()> {
        if view.covered.len() <= 1 {
            return Ok(());
        }
        let kv = self.kv()?;
        let mut result = None;
        let mut retained = HashSet::new();
        // No newest stamp: only batches the checkpoint already consumed remain.
        if let Some(newest) = view.newest {
            let payload = self.store_payload(kv, bytes, CHUNK_BYTES)?;
            if let Payload::Chunks { keys, .. } = &payload {
                retained.extend(keys.iter().copied());
            }
            // Directly after what it folds and before any later append.
            let stamp = Stamp {
                sequence: newest.sequence.saturating_add(1),
                ..newest
            };
            let segment = encode_record(&Segment { stamp, payload })?;
            let mut key = Key::from_hash(kernal_api::hash::blake3_bytes(&segment));
            key.0[..FOLD_MARK.len()].copy_from_slice(&FOLD_MARK);
            kv.put(&self.records, &key, &segment).map_err(kv_error)?;
            result = Some(key);
        }
        if let Some(Payload::Chunks { keys, .. }) =
            self.checkpoint_record(kv)?.map(|value| value.payload)
        {
            retained.extend(keys);
        }
        let mut kept = HashSet::new();
        for key in view
            .covered
            .iter()
            .filter(|key| Some(key.0) != result.map(|key| key.0))
        {
            if let Err(error) = kv.remove(&self.records, key) {
                tracing::warn!(%error, "journal batch reclamation deferred");
                kept.insert(key.0);
            }
        }
        for (record, keys) in &view.chunks {
            if kept.contains(&record.0) {
                retained.extend(keys.iter().copied());
            }
        }
        for key in view.chunks.iter().flat_map(|(_, keys)| keys) {
            if !retained.contains(key) {
                if let Err(error) = kv.remove(&self.chunks, &Key(*key)) {
                    tracing::warn!(%error, "journal chunk reclamation deferred");
                }
            }
        }
        self.state.batches.store(1, Ordering::Release);
        Ok(())
    }
}

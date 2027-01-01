//! Daemon side of `ZCCACHE_SHARED_DIR` (#1864).
//!
//! * [`import_shared_artifact`] runs on a local index miss. The shared read
//!   happens with **no** guard held (the caller releases its publication
//!   permit first), so a slow or remote shared filesystem can never trip the
//!   holder watchdog. The verified bytes are then persisted into the local
//!   store through the normal layout owner and indexed like any miss.
//! * [`SharedPublisher`] receives every committed index insert from the WAL
//!   writer and republishes it on a dedicated thread. Offers never block: a
//!   full queue drops the offer. Publish failures are logged and ignored.

use super::*;
use crate::artifact::{resolve_artifact_payloads, ResolvedArtifactPayload, SharedTier};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender, TrySendError};

const PUBLISH_QUEUE_DEPTH: usize = 1024;

/// Non-blocking handle on the shared-tier publisher thread.
#[derive(Clone)]
pub(super) struct SharedPublisher {
    tx: SyncSender<(String, ArtifactIndex)>,
}

impl SharedPublisher {
    /// Start the publisher thread. It exits when every handle is dropped.
    pub(super) fn spawn(tier: SharedTier, artifact_dir: NormalizedPath) -> std::io::Result<Self> {
        let (tx, rx) = sync_channel::<(String, ArtifactIndex)>(PUBLISH_QUEUE_DEPTH);
        std::thread::Builder::new()
            .name("zccache-shared-publish".into())
            .spawn(move || loop {
                match rx.recv_timeout(zccache_core::wait::LIFECYCLE_POLL) {
                    Ok((key, meta)) => publish_one(&tier, &artifact_dir, &key, &meta),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            })?;
        Ok(Self { tx })
    }

    /// Queue one committed artifact for publication; never blocks.
    pub(super) fn offer(&self, key: &str, meta: &ArtifactIndex) {
        if meta.exclusive_repo_root.is_some() {
            // Path-bound artifacts stay quarantined to their checkout's
            // exclusive namespace and never pollute the shared portable tier
            // (forge-ci/soldr#4536).
            return;
        }
        match self.tx.try_send((key.to_string(), meta.clone())) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                tracing::debug!(key, "shared tier publish queue full; offer dropped");
            }
        }
    }
}

fn publish_one(tier: &SharedTier, artifact_dir: &Path, key: &str, meta: &ArtifactIndex) {
    if tier
        .entry_path(key)
        .is_ok_and(|path| path.as_path().exists())
    {
        return;
    }
    let result = resolve_artifact_payloads(
        artifact_dir,
        key,
        &meta.output_sizes,
        persist::staged_artifacts_enabled(),
        "shared_tier_publish",
    )
    .and_then(|resolved| {
        let resolved = resolved.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "local payloads gone")
        })?;
        let payloads = resolved
            .into_iter()
            .map(|payload| match payload {
                ResolvedArtifactPayload::File(path) => std::fs::read(path.as_path()),
                ResolvedArtifactPayload::Bytes(bytes) => Ok(bytes.to_vec()),
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        tier.publish_scoped(key, meta, &payloads, zccache_core::config::scope_key_salt())
    });
    if let Err(error) = result {
        tracing::debug!(key, %error, "shared tier publish skipped");
    }
}

/// Configure the tier and start its publisher. Publisher start failure only
/// disables publication; lookups still work.
pub(super) fn install(state: &SharedState, tier: Option<SharedTier>) {
    let Some(tier) = tier else { return };
    match SharedPublisher::spawn(tier.clone(), state.artifact_dir.clone()) {
        Ok(publisher) => {
            let _ = state.shared_publisher.set(publisher);
        }
        Err(error) => tracing::warn!(%error, "shared tier publisher did not start"),
    }
    tracing::info!(root = %tier.root().display(), "shared artifact tier enabled");
    let _ = state.shared_tier.set(tier);
}

/// Copy a shared-tier hit into the local store and return its index row.
///
/// Must be called without any publication permit or state guard held; it
/// acquires the publication read permit itself only for the local persist.
pub(super) fn import_shared_artifact(
    state: &SharedState,
    key_hex: &str,
) -> Option<(crate::core::sync::PublicationReadPermit, ArtifactIndex)> {
    let tier = state.shared_tier.get()?;
    let entry = match tier.lookup_for_scope(key_hex, zccache_core::config::scope_key_salt()) {
        Ok(Some(entry)) => entry,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(key = key_hex, %error, "shared tier entry rejected");
            return None;
        }
    };
    let publication_guard = Arc::clone(&state.artifact_publication)
        .try_read_owned()
        .ok()?;
    let tmp_root = crate::core::config::tmp_dir_from_cache_dir(&state.cache_dir);
    let persisted = std::fs::create_dir_all(tmp_root.as_path())
        .and_then(|()| tempfile::tempdir_in(tmp_root.as_path()))
        .and_then(|scratch| {
            let mut sources = Vec::with_capacity(entry.payloads.len());
            let scratch_root = NormalizedPath::new(scratch.path());
            for (index, bytes) in entry.payloads.iter().enumerate() {
                let path = scratch_root.join(format!("shared-{index}"));
                std::fs::write(&path, bytes)?;
                sources.push(path);
            }
            persist::persist_artifact_paths(
                &state.artifact_dir,
                key_hex,
                &sources,
                MaterializationMode::default(),
            )
        });
    if let Err(error) = persisted {
        tracing::warn!(key = key_hex, %error, "shared tier import failed");
        return None;
    }
    staged_publish::enqueue_index_insert(state, key_hex.to_string(), entry.meta.clone());
    Some((publication_guard, entry.meta))
}

#[cfg(test)]
#[path = "shared_tier_tests.rs"]
mod tests;

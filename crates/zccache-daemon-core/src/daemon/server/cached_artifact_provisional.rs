//! Own resident payloads only while durable publication is incomplete (#1965).

use super::*;

#[cfg(test)]
#[path = "cached_artifact_provisional_tests.rs"]
mod tests;

/// The only production boundary for constructing and publishing resident entries.
/// Keeping the cached entry private prevents callers from inserting its bytes as
/// an already-durable row. An in-progress hit may retain its own owned clone.
#[derive(Clone)]
pub(in crate::daemon::server) struct ProvisionalArtifact {
    cached: CachedArtifact,
}

impl ProvisionalArtifact {
    pub(in crate::daemon::server) fn new(artifact: &ArtifactData, modes: Vec<u32>) -> Self {
        Self::new_with_exclusive_root(artifact, modes, None)
    }

    pub(in crate::daemon::server) fn new_with_exclusive_root(
        artifact: &ArtifactData,
        modes: Vec<u32>,
        exclusive_repo_root: Option<NormalizedPath>,
    ) -> Self {
        Self {
            cached: CachedArtifact::from_artifact_data_with_modes_and_exclusive_root(
                artifact,
                modes,
                exclusive_repo_root,
            ),
        }
    }

    pub(in crate::daemon::server) fn meta(&self) -> &ArtifactIndex {
        &self.cached.meta
    }

    /// Publish immediate hits while persistence owns the payload bytes.
    pub(in crate::daemon::server) fn publish(
        &self,
        artifacts: &DashMap<String, CachedArtifact>,
        key: String,
    ) -> Option<CachedArtifact> {
        artifacts.insert(key, self.cached.clone())
    }

    /// Call only after successful payload/index publication. Payload discovery
    /// follows the existing lazy disk-backed hit path, without extra hit I/O.
    pub(in crate::daemon::server) fn durable(&self) -> CachedArtifact {
        let durable = CachedArtifact::from_index(self.cached.meta.clone());
        *durable.access() = self.cached.access().clone();
        durable
    }

    pub(in crate::daemon::server) fn persist_bytes(
        &self,
        state: &SharedState,
        key: &str,
        payloads: &[Arc<Vec<u8>>],
    ) -> std::io::Result<()> {
        // Stdout/stderr-only results live entirely in the index. The staged
        // payload writer requires at least one file and must not receive them.
        if !self.meta().output_sizes.is_empty() {
            persist_artifact_payloads(&state.artifact_dir, key, payloads).inspect_err(|_| {
                state.shutdown_completion.fail();
            })?;
        }
        enqueue_index_insert(state, key.to_string(), self.meta().clone());
        self.demote_to_durable(&state.artifacts, key);
        Ok(())
    }

    /// A stale completion must not replace a newer same-key publication. The
    /// comparison and replacement share one map guard; no filesystem I/O occurs
    /// while it is held. Failed persistence never calls this operation.
    pub(in crate::daemon::server) fn demote_to_durable(
        &self,
        artifacts: &DashMap<String, CachedArtifact>,
        key: &str,
    ) {
        if let Some(mut current) = artifacts.get_mut(key) {
            if current.same_instance(&self.cached) {
                *current = self.durable();
            }
        }
    }
}

impl CachedArtifact {
    /// Track publication independently of how durable payloads are decoded.
    pub(in crate::daemon::server) fn is_provisional(&self) -> bool {
        self.provisional
    }
}

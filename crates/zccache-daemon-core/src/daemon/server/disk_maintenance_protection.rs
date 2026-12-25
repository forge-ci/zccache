//! What a pass may not take yet: live access and fresh publications.

use super::*;
use std::time::Instant;

/// A hard pass leaves a result published within the last
/// [`HARD_PRESSURE_MIN_AGE`] for a later pass.
pub(super) fn held_as_fresh_publication(artifact: &DiskArtifact, now: SystemTime) -> bool {
    artifact.recently_published && age(now, artifact.last_access) <= HARD_PRESSURE_MIN_AGE
}

/// Bytes held by fresh publications when a hard pass ended above its 80%
/// target (zccache#2458), logged so an over-budget store is never silent.
pub(super) fn report_protected_bytes(
    pressure: MaintenancePressure,
    budget_bytes: u64,
    usage_after_bytes: u64,
    remaining: &[DiskArtifact],
    now: SystemTime,
) -> u64 {
    let target_bytes = budget_bytes.saturating_mul(80) / 100;
    if pressure != MaintenancePressure::Hard || usage_after_bytes <= target_bytes {
        return 0;
    }
    let protected_bytes = remaining
        .iter()
        .filter(|artifact| held_as_fresh_publication(artifact, now))
        .fold(0_u64, |total, artifact| {
            total.saturating_add(artifact.allocated_bytes)
        });
    tracing::warn!(
        usage_after_bytes,
        target_bytes,
        protected_bytes,
        "disk maintenance ended above its target; fresh publications are left for a later pass"
    );
    protected_bytes
}

pub(super) fn refresh_artifact_access(
    artifact: &mut DiskArtifact,
    artifacts: &DashMap<String, CachedArtifact>,
    dep_graph: &DepGraph,
    now: SystemTime,
) -> Option<Instant> {
    // A staged generation carries its own durable publication mtime. Use
    // it before index hydration has populated `artifacts`, otherwise a
    // low-space startup pass can evict the generation during the narrow
    // interval before its metadata is visible. The index's
    // `stored_at_secs` is not that time: every hit checkpoint advances it
    // (zccache#2458).
    let fresh_on_disk =
        artifact.staged && age(now, artifact.published_mtime) <= HARD_PRESSURE_MIN_AGE;
    artifact.recently_published = fresh_on_disk && dep_graph.references_artifact_key(&artifact.key);
    if let Some(cached) = artifacts.get(&artifact.key) {
        let access = cached.access_snapshot();
        let live_last_use = if access.used_in_process {
            now.checked_sub(access.last_used.elapsed()).unwrap_or(now)
        } else {
            access.last_used_wall.min(now)
        };
        artifact.last_access = artifact.last_access.max(live_last_use);
        // A staged artifact's durable generation may be restored by a
        // new daemon before its first lookup. Retain its short
        // publication grace window across that restart so low-space
        // startup maintenance cannot evict it before depgraph load.
        // Legacy artifacts keep the existing in-process-only behavior.
        artifact.recently_published |= access.published_in_process || fresh_on_disk;
        access.used_in_process.then_some(access.last_used)
    } else {
        None
    }
}

//! Short maintenance commit; recursive cleanup is returned to the caller.
use super::*;

struct RemovalCommit {
    keys: Vec<String>,
    trash: DetachedStagedTrash,
}

// Give waiting publishers a chance to acquire a read lease between batches.
const EVICTION_BATCH_SIZE: usize = 64;

pub(super) fn commit_maintenance_plan(
    pass: &MaintenancePass<'_>,
    scanned: &[DiskArtifact],
    plan: &MaintenancePlan,
    now: SystemTime,
    pass_started: Instant,
    barrier: Option<&Arc<crate::core::sync::PublicationBarrier>>,
    shutdown_requested: Option<&AtomicBool>,
) -> io::Result<(Vec<String>, u64)> {
    let planned: HashSet<&str> = plan.selected.iter().map(String::as_str).collect();
    let candidates: Vec<_> = scanned
        .iter()
        .filter(|artifact| planned.contains(artifact.key.as_str()))
        .collect();
    let mut removed = Vec::new();
    let mut reclaimed = 0_u64;
    for batch in candidates.chunks(EVICTION_BATCH_SIZE) {
        if shutdown_requested.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            break;
        }
        let mut candidates: Vec<_> = batch.iter().map(|artifact| (*artifact).clone()).collect();
        // Cached records can own recursive private-plan destructors.
        let mut retired = Vec::with_capacity(candidates.len());
        let commit = {
            let _writer = barrier
                .map(|barrier| barrier.blocking_write_for(crate::core::sync::OPERATION_TIMEOUT));
            if barrier.is_some() {
                candidates.retain_mut(|artifact| {
                    let last_access = artifact.last_access;
                    let recently_published = artifact.recently_published;
                    let last_used =
                        refresh_artifact_access(artifact, pass.artifacts, pass.dep_graph, now);
                    // Treat hits and newly protected publications that raced
                    // the plan as fresh. Staged detachment also checks that
                    // the on-disk generation pointer has not changed.
                    last_used.is_none_or(|used| used < pass_started)
                        && artifact.last_access == last_access
                        && (recently_published || !artifact.recently_published)
                });
            }
            remove_planned_artifacts(pass, &candidates, &mut retired)?
        };
        drop(retired);
        removed.extend(commit.keys);
        reclaimed = reclaimed.saturating_add(
            commit
                .trash
                .sweep_for(crate::core::wait::PROBE)?
                .reclaimed_bytes,
        );
    }
    Ok((removed, reclaimed))
}

fn remove_planned_artifacts(
    pass: &MaintenancePass<'_>,
    candidates: &[DiskArtifact],
    retired_artifacts: &mut Vec<CachedArtifact>,
) -> io::Result<RemovalCommit> {
    let staged_expected: HashMap<String, Option<String>> = candidates
        .iter()
        .filter(|artifact| artifact.staged)
        .map(|artifact| (artifact.key.clone(), artifact.staged_generation.clone()))
        .collect();
    let mut detached = evict_v2_artifact_keys_if_unchanged(pass.artifact_dir, &staged_expected)?;
    let staged_removed = &detached.removed;
    let mut removed_keys = Vec::new();
    for artifact in candidates
        .iter()
        .filter(|artifact| !artifact.staged || staged_removed.contains(&artifact.key))
    {
        for file in &artifact.legacy_files {
            detached
                .trash
                .detach_legacy_blob_for(file, Duration::from_secs(2))?;
        }
        removed_keys.push(artifact.key.clone());
    }
    if removed_keys.is_empty() {
        return Ok(RemovalCommit {
            keys: removed_keys,
            trash: detached.trash,
        });
    }

    let keys: Vec<&str> = removed_keys.iter().map(String::as_str).collect();
    // The caller owns the publication barrier's write side. Every cache hit
    // that acquired an owned read lease has therefore finished payload
    // discovery and enqueued its access checkpoint; the subsequent Remove is
    // ordered after every such Insert. New lookups cannot acquire a lease and
    // rehydrate the entry from ArtifactStore in the gap.
    pass.artifact_store.remove_batch(&keys);
    pass.dep_graph
        .invalidate_artifact_keys(&removed_keys.iter().cloned().collect());
    for key in &removed_keys {
        if let Some((_, artifact)) = pass.artifacts.remove(key) {
            retired_artifacts.push(artifact);
        }
    }
    if let Some(tx) = pass.index_writer_tx {
        let _ = tx.send(IndexWriterCommand::Remove(removed_keys.clone()));
    }
    Ok(RemovalCommit {
        keys: removed_keys,
        trash: detached.trash,
    })
}

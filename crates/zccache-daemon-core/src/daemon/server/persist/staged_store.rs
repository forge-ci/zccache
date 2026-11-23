//! Immutable artifact generations for the staged-output rollout (#1056).
//!
//! Opted-in outputs enter private staging; persisted generations use true-COW
//! reflinks or copies, and `ZCCACHE_STAGED_ARTIFACTS=off` remains the kill switch.

use super::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use crate::core::config::MaterializationMode;

mod clear_detach;
mod retirement;
#[cfg(test)]
pub(in crate::daemon::server) use retirement::verify_then_retire_blob_for_test;
pub(in crate::daemon::server) use retirement::{
    has_pending_retirements, maintain_pending_retirements, queue_corrupt_blob,
    queue_digest_rollback, retirement_wake, verified_corruption, CorruptBlobError, PinnedName,
};
mod immediate_children;
mod maintenance;
#[cfg(test)]
pub(in crate::daemon::server) use crate::core::scan_entry::listed_entry_with;
pub(in crate::daemon::server) use crate::core::scan_entry::{entry_if_present, listed_entry};
pub(in crate::daemon::server) use clear_detach::detach_clear_artifact_paths_for;
pub(in crate::daemon::server) use maintenance::read_generation_pointer_for as read_staged_generation_pointer_for;
pub(in crate::daemon::server) use pointer_path as staged_generation_pointer_path;
mod publish;
mod trash;
#[cfg(test)]
pub(in crate::daemon::server) use maintenance::clear_staged_artifacts;
pub(in crate::daemon::server) use maintenance::detach_staged_artifacts_for_clear;
#[cfg(test)]
pub(crate) use maintenance::evict_staged_artifact_keys;
#[cfg(test)]
pub(crate) use maintenance::evict_staged_artifact_keys_if_unchanged;
pub(crate) use maintenance::{
    detach_orphaned_staged_paths_for, detach_staged_artifact_keys_if_unchanged,
    scan_staged_disk_artifacts, DetachedStagedEviction, StagedDiskArtifact,
};
use publish::persist_staged_generation;
pub(crate) use trash::{sweep_staged_trash_for, DetachedStagedTrash};
mod materialize;
#[cfg(test)]
pub(in crate::daemon::server) use materialize::materialize_independent_with_mode;
pub(in crate::daemon::server) use materialize::{
    materialization_error, materialization_error_progress,
    materialize_independent_with_mode_scoped, StagedMaterializationStats, StagedSource,
};
mod read_guard;
use read_guard::validate_key;
#[cfg(test)]
pub(in crate::daemon::server) use read_guard::{
    acquire_staged_materialization_guard_for_cached_path,
    acquire_staged_materialization_guard_if_present,
};
pub(in crate::daemon::server) use read_guard::{
    acquire_staged_materialization_guard_for_state,
    acquire_staged_materialization_guard_if_present_for_state, is_staged_artifact_path,
    staged_key_supported, StagedMaterializationGuard, StagedMaterializationLock,
};
#[cfg(test)]
pub(in crate::daemon::server) use read_guard::{
    reset_test_shared_lock_acquisitions, test_shared_lock_acquisition_count,
};
mod root_safety;
pub(in crate::daemon::server) use root_safety::validate_staged_artifact_root;
use root_safety::{
    is_staged_link_or_reparse, remove_staged_link_or_reparse, staged_root, StagedCommitGuard,
    StagedReadGuard,
};
#[cfg(test)]
mod fault;
#[cfg(test)]
pub(in crate::daemon::server) use fault::{
    inject as inject_staged_fault, StagedFaultGuard, StagedFaultPoint,
};
#[cfg(test)]
mod hook;
#[cfg(test)]
pub(in crate::daemon::server) use hook::{
    pause as staged_hook_pause, StagedHookGuard, StagedHookPoint,
};

pub(in crate::daemon::server) const STAGED_ARTIFACTS_ENV: &str = "ZCCACHE_STAGED_ARTIFACTS";

// The staged root and store-lock names are owned by `zccache-artifact` and
// imported rather than redeclared: `zccache warm` runs in the CLI process and
// locks the same file to exclude this daemon's GC. Two independent string
// constants would keep compiling while silently ceasing to exclude each other.
use zccache_artifact::staged_lock::{STAGED_ROOT, STORE_LOCK};

const STAGED_MANIFEST_VERSION: u32 = 1;
const PUBLISH_LOCK: &str = ".publish.lock";

static STAGED_ARTIFACT_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn write_staged_lifecycle_event(artifact_dir: &Path, event_name: &str, extra: serde_json::Value) {
    if let Some(cache_root) = artifact_dir.parent() {
        crate::core::lifecycle::write_event_in_cache_root(cache_root, event_name, extra);
    } else {
        crate::core::lifecycle::write_event(event_name, extra);
    }
}

fn exclusive_publication_ns(total_ns: u64, hashing_ns: u64) -> u64 {
    total_ns.saturating_sub(hashing_ns)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::daemon::server) enum StagedPublishFailure {
    StoreSetup,
    OutputCopy,
    OutputDurability,
    Hash,
    DurableDigest,
    Manifest,
    GenerationPublish,
    PointerCommit,
    IndexCommit,
    /// Two complete, internally valid generations disagree for one key.
    ///
    /// Since #1244 this outcome also **evicts** the key: the prior generation
    /// and its pointer are removed rather than left as the authoritative
    /// answer. See the conflict branch in `publish_staged_generation`.
    Conflict,
}

impl StagedPublishFailure {
    pub(in crate::daemon::server) const fn id(self) -> &'static str {
        match self {
            Self::StoreSetup => "publication",
            Self::OutputCopy => "publication_output_copy",
            Self::OutputDurability => "publication_output_durability",
            Self::Hash => "hashing",
            Self::DurableDigest => "durable_digest",
            Self::Manifest => "manifest",
            Self::GenerationPublish => "generation_publish",
            Self::PointerCommit => "pointer_commit",
            Self::IndexCommit => "index_commit",
            Self::Conflict => "publication_conflict",
        }
    }

    pub(in crate::daemon::server) const fn failure(
        self,
    ) -> crate::daemon::staged_stats::StagedFailure {
        use crate::daemon::staged_stats::StagedFailure;
        match self {
            Self::StoreSetup => StagedFailure::Publication,
            Self::OutputCopy => StagedFailure::PublicationOutputCopy,
            Self::OutputDurability => StagedFailure::PublicationOutputDurability,
            Self::Hash => StagedFailure::Hashing,
            Self::DurableDigest => StagedFailure::DurableDigest,
            Self::Manifest => StagedFailure::Manifest,
            Self::GenerationPublish => StagedFailure::GenerationPublish,
            Self::PointerCommit => StagedFailure::PointerCommit,
            Self::IndexCommit => StagedFailure::IndexCommit,
            Self::Conflict => StagedFailure::PublicationConflict,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
struct StagedPublishError {
    reason: StagedPublishFailure,
    source: io::Error,
}

fn publish_error(reason: StagedPublishFailure, source: io::Error) -> io::Error {
    io::Error::new(source.kind(), StagedPublishError { reason, source })
}

pub(in crate::daemon::server) fn staged_publish_failure(
    error: &io::Error,
) -> Option<StagedPublishFailure> {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<StagedPublishError>())
        .map(|error| error.reason)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StagedManifest {
    version: u32,
    key_hex: String,
    generation_hex: String,
    outputs: Vec<StagedOutput>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StagedOutput {
    index: usize,
    size: u64,
    digest_hex: String,
}

pub(in crate::daemon::server) fn staged_artifacts_enabled() -> bool {
    staged_artifacts_enabled_for(std::env::var(STAGED_ARTIFACTS_ENV).ok().as_deref())
}

pub(in crate::daemon::server) fn staged_lane_enabled(
    family: crate::compiler::CompilerFamily,
) -> bool {
    staged_lane_enabled_for(std::env::var(STAGED_ARTIFACTS_ENV).ok().as_deref(), family)
}

/// Incremental rustc tracks the remap options in its compiler state. A
/// rotating staging prefix can change metadata bytes after a no-op edit.
pub(super) fn staged_rust_lane_enabled(args: &[String], cwd: &Path) -> bool {
    let mode = std::env::var(STAGED_ARTIFACTS_ENV).ok();
    if mode
        .as_deref()
        .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("rust-nonincremental"))
    {
        return crate::depgraph::parse_rustc_args(args, cwd)
            .incremental_dir
            .is_none();
    }
    staged_lane_enabled_for(mode.as_deref(), crate::compiler::CompilerFamily::Rustc)
}

fn staged_artifacts_enabled_for(value: Option<&str>) -> bool {
    value.is_none_or(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "off" | "no"
        )
    })
}

fn staged_lane_enabled_for(value: Option<&str>, family: crate::compiler::CompilerFamily) -> bool {
    let Some(value) = value else {
        return family == crate::compiler::CompilerFamily::Rustc;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "all" | "1" | "true" | "yes" | "on" => true,
        "rust" | "rust-nonincremental" => family == crate::compiler::CompilerFamily::Rustc,
        "c" | "cc" | "c-cpp" | "cpp" => matches!(
            family,
            crate::compiler::CompilerFamily::Gcc
                | crate::compiler::CompilerFamily::Clang
                | crate::compiler::CompilerFamily::Msvc
        ),
        _ => false,
    }
}

pub(in crate::daemon::server) fn staged_link_lane_enabled() -> bool {
    staged_link_lane_enabled_for(std::env::var(STAGED_ARTIFACTS_ENV).ok().as_deref())
}

pub(in crate::daemon::server) fn staged_archive_lane_enabled() -> bool {
    staged_archive_lane_enabled_for(std::env::var(STAGED_ARTIFACTS_ENV).ok().as_deref())
}

fn staged_archive_lane_enabled_for(value: Option<&str>) -> bool {
    let Some(value) = value else {
        return true;
    };
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "all" | "1" | "true" | "yes" | "on" | "c" | "cc" | "c-cpp" | "cpp"
    )
}

fn staged_link_lane_enabled_for(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "all" | "1" | "true" | "yes" | "on"
        )
    })
}

pub(in crate::daemon::server) fn staged_exec_lane_enabled() -> bool {
    staged_exec_lane_enabled_for(std::env::var(STAGED_ARTIFACTS_ENV).ok().as_deref())
}

fn staged_exec_lane_enabled_for(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "all" | "1" | "true" | "yes" | "on" | "exec"
        )
    })
}

fn validate_generation(generation_hex: &str) -> io::Result<()> {
    if generation_hex.len() != 64 || !generation_hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged artifact generation is not a blake3 digest",
        ));
    }
    Ok(())
}

pub(in crate::daemon::server) fn pointer_path(
    artifact_dir: &Path,
    key_hex: &str,
) -> NormalizedPath {
    staged_root(artifact_dir).join(format!("{key_hex}.current"))
}

fn generation_dir(artifact_dir: &Path, key_hex: &str, generation_hex: &str) -> NormalizedPath {
    staged_root(artifact_dir).join(key_hex).join(generation_hex)
}

fn output_path(generation_dir: &Path, index: usize) -> NormalizedPath {
    generation_dir.join(format!("output-{index}")).into()
}

fn manifest_path(generation_dir: &Path) -> NormalizedPath {
    generation_dir.join("manifest.bin").into()
}

pub(super) fn temporary_path(path: &Path, suffix: &str) -> NormalizedPath {
    let nonce = STAGED_ARTIFACT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        ".{}.{}.{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        nonce,
        suffix
    ))
    .into()
}

#[cfg(test)]
pub(in crate::daemon::server) mod perf_counters;

/// Syncs file *content* only (`fdatasync`/`sync_data`), not metadata: the
/// staged pipeline never depends on an output or manifest file's own mtime or
/// permission bits surviving a crash independent of its bytes, so the
/// cheaper data-only sync suffices (#1774).
fn sync_file(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    perf_counters::record_file_sync();
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_data()
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    perf_counters::record_dir_sync();
    crate::platform::fs::durability::sync_directory(path)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("atomic write has no parent"))?;
    // Preserve OpenOptions' normal creation mode while owning error cleanup.
    let mut temporary = tempfile::Builder::new().make_in(parent, |path| {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
    })?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    let temporary = temporary.into_temp_path();
    replace_staged_path(&temporary, path)
}

fn replace_staged_path(source: &Path, destination: &Path) -> io::Result<()> {
    crate::platform::fs::replace::atomic_replace(source, destination)
}

fn rename_staged_generation(source: &Path, destination: &Path) -> io::Result<()> {
    crate::platform::fs::replace::rename_without_replace(source, destination)
}

fn remove_uncommitted_generation(
    artifact_dir: &Path,
    pointer: &Path,
    generation_hex: &str,
    generation: &Path,
) {
    let pointer_committed = fs::read_to_string(pointer)
        .ok()
        .is_some_and(|value| value.trim() == generation_hex);
    if !pointer_committed {
        if let Err(error) = trash::defer_staged_tree(artifact_dir, generation) {
            tracing::warn!(
                path = %generation.display(),
                %error,
                "failed to remove staged generation after pointer commit failure"
            );
        }
    }
}

/// Hashes `path` once and returns its size, hex digest, and raw digest bytes.
/// The raw bytes let the caller feed the `.cowhash` sidecar writer directly
/// (see [`write_authoritative_blob_digest_for_precomputed`]) instead of
/// re-hashing the same file a second time (#1774).
fn digest_file(path: &Path) -> io::Result<(u64, String, [u8; 32])> {
    #[cfg(test)]
    perf_counters::record_hash();
    let mut file = File::open(path)?;
    let mut hasher = kernal_api::hash::Blake3Hasher::new();
    // This can run inside the compiler request's existing Tokio stack.
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut size = 0_u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size = size.saturating_add(read as u64);
    }
    let finalized = hasher.finalize();
    let digest = *finalized.as_bytes();
    Ok((size, finalized.to_hex().to_string(), digest))
}

fn generation_digest(key_hex: &str, outputs: &[StagedOutput]) -> String {
    let mut hasher = kernal_api::hash::Blake3Hasher::new();
    hasher.update(key_hex.as_bytes());
    for output in outputs {
        hasher.update(&output.index.to_le_bytes());
        hasher.update(&output.size.to_le_bytes());
        hasher.update(output.digest_hex.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn load_manifest(
    path: &Path,
    expected_key: &str,
    expected_generation: &str,
) -> io::Result<StagedManifest> {
    let manifest: StagedManifest = bincode::deserialize(&fs::read(path)?).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid staged manifest: {error}"),
        )
    })?;
    if manifest.version != STAGED_MANIFEST_VERSION
        || manifest.key_hex != expected_key
        || manifest.generation_hex != expected_generation
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged manifest identity/version mismatch",
        ));
    }
    Ok(manifest)
}

fn validate_staged_generation(
    artifact_dir: &Path,
    key_hex: &str,
    generation_hex: &str,
) -> io::Result<()> {
    validate_generation(generation_hex)?;
    let generation = generation_dir(artifact_dir, key_hex, generation_hex);
    let manifest = load_manifest(&manifest_path(&generation), key_hex, generation_hex)?;
    if generation_digest(key_hex, &manifest.outputs) != generation_hex {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged generation digest does not match its manifest",
        ));
    }
    let mut seen = vec![false; manifest.outputs.len()];
    for output in &manifest.outputs {
        if output.index >= seen.len() || seen[output.index] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged manifest has a duplicate or invalid output index",
            ));
        }
        seen[output.index] = true;
        let path = output_path(&generation, output.index);
        if fs::metadata(&path)?.len() != output.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged output size does not match its manifest",
            ));
        }
        let (_, digest_hex, _) = digest_file(&path)?;
        if digest_hex != output.digest_hex {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged output digest does not match its manifest",
            ));
        }
    }
    if seen.iter().any(|was_seen| !was_seen) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "staged manifest has a missing output index",
        ));
    }
    Ok(())
}

// Production code always goes through `persist_staged_artifact_paths_with_mode`
// (an explicit `ZCCACHE_MODE`) or, for in-memory payloads,
// `persist_staged_artifact_payloads`. This `Auto`-mode convenience wrapper is
// only reached by tests now that #1774 routes payload publication straight
// into `persist_staged_generation` instead of through this function.
#[cfg(test)]
pub(in crate::daemon::server) fn persist_staged_artifact_paths(
    artifact_dir: &Path,
    key_hex: &str,
    sources: &[NormalizedPath],
) -> io::Result<PersistArtifactFileStats> {
    persist_staged_artifact_paths_with_mode(
        artifact_dir,
        key_hex,
        sources,
        MaterializationMode::Auto,
    )
}

/// [`persist_staged_artifact_paths`] under an explicit `ZCCACHE_MODE`: the
/// generation copy of each compiler output follows the mode's copy tiers,
/// so COPY stores bytes the build output does not share (#1683).
pub(in crate::daemon::server) fn persist_staged_artifact_paths_with_mode(
    artifact_dir: &Path,
    key_hex: &str,
    sources: &[NormalizedPath],
    mode: MaterializationMode,
) -> io::Result<PersistArtifactFileStats> {
    let sources: Vec<StagedSource<'_>> = sources
        .iter()
        .map(|source| StagedSource::Path(source.as_path()))
        .collect();
    persist_staged_generation(artifact_dir, key_hex, &sources, mode)
}

pub(in crate::daemon::server) fn persist_staged_artifact_payloads(
    artifact_dir: &Path,
    key_hex: &str,
    payloads: &[Arc<Vec<u8>>],
) -> io::Result<PersistArtifactFileStats> {
    if payloads.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot publish an empty staged artifact",
        ));
    }
    // #1774: write each in-memory payload straight into the temporary
    // generation instead of staging it to a `.staged-payloads-*` scratch
    // file first and copying it again from there — a payload already held
    // in memory has nowhere else useful to live before publication.
    let sources: Vec<StagedSource<'_>> = payloads
        .iter()
        .map(|payload| StagedSource::Bytes(payload.as_slice()))
        .collect();
    persist_staged_generation(artifact_dir, key_hex, &sources, MaterializationMode::Auto)
}

#[cfg(test)]
pub(in crate::daemon::server) fn load_staged_artifact_paths(
    artifact_dir: &Path,
    key_hex: &str,
    expected_sizes: &[u64],
) -> io::Result<Option<Vec<NormalizedPath>>> {
    crate::artifact::resolve_staged_artifact_files(artifact_dir, key_hex, expected_sizes)
}

pub(in crate::daemon::server) fn cleanup_staged_artifact_temps(
    artifact_dir: &Path,
) -> io::Result<usize> {
    let (removed, trash) =
        maintenance::detach_orphaned_staged_paths_for(artifact_dir, crate::core::wait::PROBE)?;
    trash.sweep_for(crate::core::wait::PROBE)?;
    sweep_staged_trash_for(artifact_dir, crate::core::wait::PROBE)?;
    Ok(removed)
}

#[cfg(test)]
#[path = "staged_store_tests.rs"]
mod tests;

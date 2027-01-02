//! Compiler executable hash memoization.
//!
//! Caches executable stat signatures and content hashes for compiler binaries to skip
//! the per-request blake3 over multi-MB executables.
//!
//! ## On-disk persistence (issue #517)
//!
//! Hashing a 150 MB rustc binary on the cold path costs ~50-60 ms (Linux,
//! blake3 ~3 GB/s), dominating the `rust-workspace-link Cold` overhead
//! measured in `benchmark-stats/latest.json`. The cache is persisted to
//! disk alongside `metadata.bin` so a daemon restart (CI runner restart,
//! Stop hook tear-down, soldr-driven daemon recycle) does not refill it
//! from zero. The stored `(path, stat, hash)` record is exactly the
//! in-memory shape; correctness on load relies on the same stat-verify
//! that the in-memory `get_or_hash_with` already enforces — a stat-signature
//! mismatch silently downgrades the loaded entry to a re-hash, so a stale
//! snapshot cannot poison the cache key.

use super::*;
use serde::{Deserialize, Serialize};
use std::io::Write as _;

/// On-disk format version for the persisted compiler-hash cache.
///
/// Bump on any layout change to the `Persisted*` types so the loader
/// rejects older / newer snapshots instead of mis-decoding them. Bump it too
/// when an identity is computed differently: a stored hash is reused for as
/// long as the compiler file does not change.
pub(super) const FORMAT_VERSION: u32 = 4;

/// Default `<compiler> -vV` probe timeout (ms). The probe is a ~10 ms cold-path
/// optimization; no legitimate `-vV` runs anywhere near this. A generous bound
/// is fine here (unlike a compile/link, `-vV` is tiny and fixed-cost) and stops
/// a hung compiler wrapper (a soldr shim, a ccache-style front-end, a stuck
/// rustc wrapper) from blocking cache-key computation forever (issue #972).
const RUSTC_PROBE_TIMEOUT_DEFAULT_MS: u64 = 30_000;

/// Resolve the `-vV` probe timeout from the environment.
fn rustc_probe_timeout() -> std::time::Duration {
    zccache_core::config::EnvKey::ZccacheRustcProbeTimeoutMs
        .var()
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
        .unwrap_or(std::time::Duration::from_millis(
            RUSTC_PROBE_TIMEOUT_DEFAULT_MS,
        ))
}

/// Loud + durable diagnostics when a `-vV` probe times out (forensics rule):
/// the probe is abandoned and the caller falls back to the file-content hash,
/// so the cache key stays well-defined — but the stall is recorded.
fn warn_probe_timeout(path: &Path, timeout: std::time::Duration) {
    tracing::warn!(
        event = "rustc_identity_probe_timeout",
        compiler = %path.display(),
        timeout_ms = timeout.as_millis() as u64,
        "`<compiler> -vV` identity probe exceeded its timeout — the compiler may be \
         a wrapper that hangs; abandoning the probe and falling back to hashing the \
         binary so cache-key computation is not blocked (issue #972)"
    );
    crate::core::lifecycle::write_event(
        crate::core::lifecycle::EVENT_RUSTC_IDENTITY_PROBE_TIMEOUT,
        serde_json::json!({
            "compiler": path.display().to_string(),
            "timeout_ms": timeout.as_millis() as u64,
            "reason": "-vV probe timed out; fell back to file-content hash",
        }),
    );
}

/// Outcome of a bounded `-vV` probe — distinguishes a genuine timeout (log it)
/// from a spawn failure (expected for stub binaries in unit tests; don't log).
enum ProbeOutcome {
    Completed(ProbeOutput),
    TimedOut,
    SpawnFailed,
}

struct ProbeOutput {
    success: bool,
    stdout: Vec<u8>,
}

/// Spawn `cmd` and wait up to `timeout`, killing the child on timeout. Used to
/// bound the sync `-vV` probe. Capture, descendant containment, reader
/// cancellation, and the aggregate byte limit all belong to kernal-api.
fn output_within(
    tool: &Path,
    cmd: kernal_api::SpawnSpec,
    timeout: std::time::Duration,
) -> ProbeOutcome {
    // Never hold spawn admission while waiting for a child (soldr#3836).
    // A queued materializer blocks the actor's later read acquisition, which
    // prevents it from answering this probe. await_publishable covers foreign
    // spawners' inherited writable descriptors after publication.
    match zccache_core::small_tool::output_for_recorded(&tool.display().to_string(), cmd, timeout) {
        Ok(output) => ProbeOutcome::Completed(ProbeOutput {
            success: output.exit.raw_code() == 0,
            stdout: output.stdout,
        }),
        Err(kernal_api::BoundedProcessError::TimedOut) => ProbeOutcome::TimedOut,
        Err(_) => ProbeOutcome::SpawnFailed,
    }
}

async fn output_within_async(
    tool: &Path,
    cmd: kernal_api::SpawnSpec,
    timeout: std::time::Duration,
) -> ProbeOutcome {
    // The canonical session acquires admission on the process actor only
    // around native spawn, then releases it before waiting for the child.
    // Erase the future type to keep the compile pipeline's Send check finite.
    let probe: std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<std::process::Output>> + Send>,
    > = Box::pin(
        crate::daemon::process::async_builder_output_with_priority_timeout(
            cmd,
            crate::daemon::process::CompilePriority::Normal,
            timeout,
            "compiler identity probe".to_string(),
            crate::daemon::process::ProcessLiveness::configured(),
        ),
    );
    let started = std::time::Instant::now();
    let result = probe.await;
    let tool = tool.display().to_string();
    let diagnostic = match &result {
        Ok(output) => zccache_core::small_tool::SmallToolDiagnostic::completed(
            &tool,
            output.status.code(),
            started.elapsed(),
            &output.stderr,
        ),
        Err(error) => zccache_core::small_tool::SmallToolDiagnostic::failed_to_run(
            &tool,
            started.elapsed(),
            &error.to_string(),
        ),
    };
    diagnostic.record();
    match result {
        Ok(output) => ProbeOutcome::Completed(ProbeOutput {
            success: output.status.success(),
            stdout: output.stdout,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => ProbeOutcome::TimedOut,
        Err(_) => ProbeOutcome::SpawnFailed,
    }
}

/// Each probe mode has its own cache entry, even when it uses the same executable.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) enum CompilerIdentityFlavor {
    Generic,
    RustcVv,
    RustcLinker,
    /// A `-Zcodegen-backend` plugin, identified by its bytes (soldr#5172).
    CodegenBackend,
}

type CompilerHashKey = (NormalizedPath, CompilerIdentityFlavor);
type ScopedCompilerHashKey = (
    NormalizedPath,
    CompilerIdentityFlavor,
    Vec<(String, String)>,
);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CompilerFileStamp {
    mtime: std::time::SystemTime,
    size: u64,
    file_identity: zccache_fscache::FileIdentity,
}

impl CompilerFileStamp {
    pub(super) fn read(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            mtime: metadata.modified().ok()?,
            size: metadata.len(),
            file_identity: zccache_fscache::FileIdentity::from_metadata(&metadata),
        })
    }

    pub(super) fn hash_request(self, hash: &mut crate::hash::StreamHasher) {
        let modified = self.mtime.duration_since(std::time::UNIX_EPOCH);
        hash.update(b"zccache-request-tool\0");
        hash.update(&self.size.to_le_bytes());
        hash.update(&self.file_identity.file_id.to_le_bytes());
        hash.update(&self.file_identity.change_ns.to_le_bytes());
        hash.update(&[u8::from(modified.is_err())]);
        hash.update(
            &modified
                .unwrap_or_else(|err| err.duration())
                .as_nanos()
                .to_le_bytes(),
        );
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct CompilerHashEntry {
    pub(super) stamp: CompilerFileStamp,
    pub(super) hash: ContentHash,
    // Failed version probes yield a file hash for this request. A later
    // request retries the probe so a transient failure cannot pin a key.
    pub(super) reusable: bool,
}

#[derive(Serialize, Deserialize)]
struct PersistedCompilerHashes {
    version: u32,
    entries: Vec<(CompilerHashKey, CompilerHashEntry)>,
}

#[derive(Default)]
pub(super) struct CompilerHashCache {
    pub(super) entries: DashMap<CompilerHashKey, CompilerHashEntry>,
    /// In-memory entries for rustup-proxy invocations whose toolchain depends
    /// on client `RUSTUP_TOOLCHAIN` / `RUSTUP_HOME` / `CARGO_HOME` env vars.
    scoped_entries: DashMap<ScopedCompilerHashKey, CompilerHashEntry>,
    /// Single-flight gates for the async identity probe (FastLED/fbuild#1466).
    probes: KeyedLocks,
    /// Set by every successful hash insert; cleared by [`Self::take_dirty`].
    /// Lets a shutdown save skip re-serializing and re-fsyncing the snapshot
    /// when nothing new was hashed since the last save (zccache#1775).
    /// `merge_from` (background disk load) deliberately does not set this —
    /// the merged content already matches what's on disk.
    dirty: AtomicBool,
}

impl CompilerHashCache {
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache has gained entries since the last [`Self::take_dirty`].
    ///
    /// Test-only: production code only ever needs the atomic check-and-clear
    /// in [`Self::take_dirty`].
    #[cfg(test)]
    #[must_use]
    pub(super) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    /// Clear the dirty flag, returning whether it was set.
    pub(super) fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Drain entries from a freshly loaded `CompilerHashCache` into `self`
    /// using `DashMap::insert` (which is `&self`).
    ///
    /// Issue #784: lets a background `spawn_blocking` task load the on-disk
    /// snapshot AFTER the daemon has written its readiness lockfile, then
    /// populate the live cache without holding up bind. Readers during the
    /// merge window either see no entry (cold-path miss — safe; the next
    /// call to `get_or_hash_with` re-hashes) or a loaded entry (stat-verify
    /// at the call site rejects stale (mtime, size) before trusting the
    /// hash, so a partially-loaded snapshot cannot poison cache keys).
    pub(super) fn merge_from(&self, other: Self) {
        for (k, v) in other.entries {
            self.entries.insert(k, v);
        }
    }

    pub(super) fn get_or_hash_with<F>(&self, path: &Path, hasher: F) -> Option<ContentHash>
    where
        F: FnOnce(&Path) -> Option<ContentHash>,
    {
        let stamp = CompilerFileStamp::read(path)?;
        let key = (NormalizedPath::new(path), CompilerIdentityFlavor::Generic);

        let previous = self.entries.get(&key).map(|entry| *entry);
        if let Some(entry) = &previous {
            if entry.stamp == stamp {
                return Some(entry.hash);
            }
        }

        let hash = hasher(path)?;
        if previous.is_some_and(|entry| entry.hash != hash) {
            crate::daemon::compile_journal::record_miss_reason(
                crate::daemon::compile_journal::miss_reason::VERSION_SKEW,
            );
        }
        if CompilerFileStamp::read(path)? != stamp {
            return Some(hash);
        }

        self.entries.insert(
            key,
            CompilerHashEntry {
                stamp,
                hash,
                reusable: true,
            },
        );
        self.mark_dirty();
        Some(hash)
    }

    pub(super) async fn get_or_hash_with_async<F, Fut>(
        &self,
        path: &Path,
        hasher: F,
    ) -> Option<ContentHash>
    where
        F: FnOnce(NormalizedPath) -> Fut,
        Fut: std::future::Future<Output = Option<ContentHash>>,
    {
        let stamp = CompilerFileStamp::read(path)?;
        let key = (NormalizedPath::new(path), CompilerIdentityFlavor::Generic);

        let previous = self.entries.get(&key).map(|entry| *entry);
        if let Some(entry) = &previous {
            if entry.stamp == stamp {
                return Some(entry.hash);
            }
        }

        // FastLED/fbuild#1466: single-flight the `--version` probe per path
        // so a cold burst of compiles spawns it once; waiters re-check.
        let probe_gate = self.probes.get(&key.0);
        let _probe_guard = probe_gate.acquire_for(OPERATION_TIMEOUT).await;
        let stamp = CompilerFileStamp::read(path)?;
        let previous = self.entries.get(&key).map(|entry| *entry);
        if let Some(entry) = &previous {
            if entry.stamp == stamp {
                return Some(entry.hash);
            }
        }

        let hash = hasher(NormalizedPath::new(path)).await?;
        if previous.is_some_and(|entry| entry.hash != hash) {
            crate::daemon::compile_journal::record_miss_reason(
                crate::daemon::compile_journal::miss_reason::VERSION_SKEW,
            );
        }
        if CompilerFileStamp::read(path)? != stamp {
            return Some(hash);
        }

        self.entries.insert(
            key,
            CompilerHashEntry {
                stamp,
                hash,
                reusable: true,
            },
        );
        self.mark_dirty();
        Some(hash)
    }

    /// Content identity of a `-Zcodegen-backend` plugin (soldr#5172).
    ///
    /// The plugin is loaded into rustc and generates the code, so its bytes,
    /// not its install path, select the output. The hash is cached per
    /// path and file stamp like a compiler identity, so the plugin is read
    /// once per daemon (and persisted across restarts), not per unit.
    pub(super) fn get_or_hash_codegen_backend(&self, path: &Path) -> Option<ContentHash> {
        let stamp = CompilerFileStamp::read(path)?;
        if let Some(hash) = self.cached_codegen_backend(path, stamp) {
            return Some(hash);
        }
        let hash = crate::hash::hash_file(path).ok()?;
        self.store_codegen_backend(path, stamp, hash)
    }

    /// Async sibling of [`Self::get_or_hash_codegen_backend`]: the first
    /// read of a plugin runs off the async worker.
    pub(super) async fn get_or_hash_codegen_backend_async(
        &self,
        path: &Path,
    ) -> Option<ContentHash> {
        let stamp = CompilerFileStamp::read(path)?;
        if let Some(hash) = self.cached_codegen_backend(path, stamp) {
            return Some(hash);
        }
        let owned = NormalizedPath::new(path);
        let hash = tokio::task::spawn_blocking(move || crate::hash::hash_file(&owned).ok())
            .await
            .ok()
            .flatten()?;
        self.store_codegen_backend(path, stamp, hash)
    }

    fn cached_codegen_backend(&self, path: &Path, stamp: CompilerFileStamp) -> Option<ContentHash> {
        let key = (
            NormalizedPath::new(path),
            CompilerIdentityFlavor::CodegenBackend,
        );
        self.entries
            .get(&key)
            .filter(|entry| entry.stamp == stamp)
            .map(|entry| entry.hash)
    }

    fn store_codegen_backend(
        &self,
        path: &Path,
        stamp: CompilerFileStamp,
        hash: ContentHash,
    ) -> Option<ContentHash> {
        // A plugin replaced while it was read keys only this request.
        if CompilerFileStamp::read(path)? != stamp {
            return Some(hash);
        }
        self.entries.insert(
            (
                NormalizedPath::new(path),
                CompilerIdentityFlavor::CodegenBackend,
            ),
            CompilerHashEntry {
                stamp,
                hash,
                reusable: true,
            },
        );
        self.mark_dirty();
        Some(hash)
    }

    /// Resolve a rustc identity while only caching a confirmed `-vV` result.
    ///
    /// A file hash is safe for the request that observed a failed or timed-out
    /// probe, but caching it would make that transient outcome a durable cache
    /// split. The persisted `RustcVv` flavor is therefore also a preference:
    /// once a binary has produced a valid `-vV` result, restarts reuse that
    /// result; a fallback is always retried on the next request.
    fn get_or_hash_versioned<F>(
        &self,
        path: &Path,
        flavor: CompilerIdentityFlavor,
        hasher: F,
    ) -> Option<ContentHash>
    where
        F: FnOnce(&Path) -> Option<RustcIdentity>,
    {
        let stamp = CompilerFileStamp::read(path)?;
        let key = (NormalizedPath::new(path), flavor);

        let previous = self.entries.get(&key).map(|entry| *entry);
        if let Some(entry) = &previous {
            if entry.stamp == stamp && entry.reusable {
                return Some(entry.hash);
            }
        }

        let identity = hasher(path)?;
        let hash = identity.hash();
        if previous.is_some_and(|entry| entry.reusable && entry.hash != hash) {
            crate::daemon::compile_journal::record_miss_reason(
                crate::daemon::compile_journal::miss_reason::VERSION_SKEW,
            );
        }
        if CompilerFileStamp::read(path)? != stamp {
            return None;
        }

        self.entries.insert(
            key,
            CompilerHashEntry {
                stamp,
                hash,
                reusable: identity.is_verified_version(),
            },
        );
        self.mark_dirty();
        Some(hash)
    }

    #[cfg(test)]
    pub(super) fn get_or_hash_rustc_with<F>(&self, path: &Path, hasher: F) -> Option<ContentHash>
    where
        F: FnOnce(&Path) -> Option<RustcIdentity>,
    {
        self.get_or_hash_versioned(path, CompilerIdentityFlavor::RustcVv, hasher)
    }

    pub(super) fn get_or_hash_rustc_identity(&self, path: &Path) -> Option<ContentHash> {
        self.get_or_hash_versioned(path, CompilerIdentityFlavor::RustcVv, |path| {
            versioned_identity(path, "-vV")
        })
    }

    pub(super) fn get_or_hash_rustc_identity_with_env(
        &self,
        path: &Path,
        client_env: &[(String, String)],
    ) -> Option<ContentHash> {
        let rustup_env = super::compiler_spawn::rustup_probe_env(client_env);
        if rustup_env.is_empty() {
            return self.get_or_hash_rustc_identity(path);
        }
        let stamp = CompilerFileStamp::read(path)?;
        let key = (
            NormalizedPath::new(path),
            CompilerIdentityFlavor::RustcVv,
            rustup_env,
        );
        if let Some(entry) = self.scoped_entries.get(&key) {
            if entry.stamp == stamp && entry.reusable {
                return Some(entry.hash);
            }
        }
        let identity = versioned_identity_with_env(path, "-vV", &key.2)?;
        let hash = identity.hash();
        if CompilerFileStamp::read(path)? != stamp {
            return None;
        }
        self.scoped_entries.insert(
            key,
            CompilerHashEntry {
                stamp,
                hash,
                reusable: identity.is_verified_version(),
            },
        );
        Some(hash)
    }

    pub(super) fn get_or_hash_rustc_linker(&self, path: &Path) -> Option<ContentHash> {
        self.get_or_hash_versioned(path, CompilerIdentityFlavor::RustcLinker, |path| {
            versioned_identity(path, "--version")
        })
    }

    pub(super) async fn get_or_hash_rustc_identity_async(
        &self,
        path: &Path,
    ) -> Option<ContentHash> {
        self.get_or_hash_versioned_async(path, CompilerIdentityFlavor::RustcVv, "-vV")
            .await
    }

    pub(super) async fn get_or_hash_rustc_identity_with_env_async(
        &self,
        path: &Path,
        client_env: &[(String, String)],
    ) -> Option<ContentHash> {
        let rustup_env = super::compiler_spawn::rustup_probe_env(client_env);
        if rustup_env.is_empty() {
            return self.get_or_hash_rustc_identity_async(path).await;
        }
        let stamp = CompilerFileStamp::read(path)?;
        let key = (
            NormalizedPath::new(path),
            CompilerIdentityFlavor::RustcVv,
            rustup_env,
        );
        if let Some(entry) = self.scoped_entries.get(&key) {
            if entry.stamp == stamp && entry.reusable {
                return Some(entry.hash);
            }
        }
        let gate = self.probes.get(&key.0);
        let _guard = gate.acquire_for(OPERATION_TIMEOUT).await;
        let stamp = CompilerFileStamp::read(path)?;
        if let Some(entry) = self.scoped_entries.get(&key) {
            if entry.stamp == stamp && entry.reusable {
                return Some(entry.hash);
            }
        }
        let identity =
            versioned_identity_with_env_async(NormalizedPath::new(path), "-vV", key.2.clone())
                .await?;
        let hash = identity.hash();
        if CompilerFileStamp::read(path)? != stamp {
            return None;
        }
        self.scoped_entries.insert(
            key,
            CompilerHashEntry {
                stamp,
                hash,
                reusable: identity.is_verified_version(),
            },
        );
        Some(hash)
    }

    pub(super) async fn get_or_hash_rustc_linker_async(&self, path: &Path) -> Option<ContentHash> {
        self.get_or_hash_versioned_async(path, CompilerIdentityFlavor::RustcLinker, "--version")
            .await
    }

    async fn get_or_hash_versioned_async(
        &self,
        path: &Path,
        flavor: CompilerIdentityFlavor,
        version_flag: &'static str,
    ) -> Option<ContentHash> {
        let stamp = CompilerFileStamp::read(path)?;
        let key = (NormalizedPath::new(path), flavor);

        let previous = self.entries.get(&key).map(|entry| *entry);
        if let Some(entry) = &previous {
            if entry.stamp == stamp && entry.reusable {
                return Some(entry.hash);
            }
        }

        let gate = self.probes.get(&key.0);
        let _guard = gate.acquire_for(OPERATION_TIMEOUT).await;
        let stamp = CompilerFileStamp::read(path)?;
        let previous = self.entries.get(&key).map(|entry| *entry);
        if let Some(entry) = &previous {
            if entry.stamp == stamp && entry.reusable {
                return Some(entry.hash);
            }
        }

        let identity = versioned_identity_async(NormalizedPath::new(path), version_flag).await?;
        let hash = identity.hash();
        if previous.is_some_and(|entry| entry.reusable && entry.hash != hash) {
            crate::daemon::compile_journal::record_miss_reason(
                crate::daemon::compile_journal::miss_reason::VERSION_SKEW,
            );
        }
        if CompilerFileStamp::read(path)? != stamp {
            return None;
        }

        self.entries.insert(
            key,
            CompilerHashEntry {
                stamp,
                hash,
                reusable: identity.is_verified_version(),
            },
        );
        self.mark_dirty();
        Some(hash)
    }

    /// Persist the cache to `path` as a versioned bincode snapshot.
    ///
    /// Atomic on success: writes to a uniquely owned sibling temporary, then renames over
    /// `path`. Empty snapshots short-circuit without touching disk. Stale
    /// entries on disk are harmless: `get_or_hash_with` re-stats every key
    /// before trusting the hash, so a mismatch silently downgrades to a
    /// re-hash. See module-level doc.
    ///
    /// # Errors
    ///
    /// Returns I/O errors from `create_dir_all`, `write`, `rename`, or
    /// bincode serialization.
    pub(super) fn encode_snapshot_bytes(&self) -> std::io::Result<Option<Vec<u8>>> {
        let entries: Vec<(CompilerHashKey, CompilerHashEntry)> = self
            .entries
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();
        if entries.is_empty() {
            return Ok(None);
        }
        let snapshot = PersistedCompilerHashes {
            version: FORMAT_VERSION,
            entries,
        };
        bincode::serialize(&snapshot)
            .map(Some)
            .map_err(|e| std::io::Error::other(format!("bincode serialize: {e}")))
    }

    pub(super) fn decode_snapshot_bytes(bytes: &[u8]) -> std::io::Result<Self> {
        let snapshot: PersistedCompilerHashes = bincode::deserialize(bytes)
            .map_err(|e| std::io::Error::other(format!("bincode deserialize: {e}")))?;
        if snapshot.version != FORMAT_VERSION {
            return Err(std::io::Error::other(format!(
                "compiler hash cache version mismatch: file={}, expected={}",
                snapshot.version, FORMAT_VERSION
            )));
        }
        let entries = DashMap::with_capacity(snapshot.entries.len());
        for (key, value) in snapshot.entries {
            entries.insert(key, value);
        }
        Ok(Self {
            entries,
            scoped_entries: DashMap::new(),
            probes: KeyedLocks::default(),
            dirty: AtomicBool::new(false),
        })
    }

    pub(super) fn save_to_disk(&self, path: &Path) -> std::io::Result<()> {
        let entries: Vec<(CompilerHashKey, CompilerHashEntry)> = self
            .entries
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();

        if entries.is_empty() {
            tracing::debug!(
                path = %path.display(),
                "compiler hash cache flush: 0 entries, skipping write"
            );
            return Ok(());
        }

        let entry_count = entries.len();
        let snapshot = PersistedCompilerHashes {
            version: FORMAT_VERSION,
            entries,
        };
        let bytes = bincode::serialize(&snapshot)
            .map_err(|e| std::io::Error::other(format!("bincode serialize: {e}")))?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A NamedTempFile owns only its newly created private file. Failed
        // persistence cannot unlink a caller-supplied or live cache pathname.
        let result = write_atomic(path, &bytes);
        if result.is_ok() {
            tracing::info!(
                path = %path.display(),
                entries = entry_count,
                bytes = bytes.len(),
                "compiler hash cache flushed to disk"
            );
        }
        result
    }

    /// Load a previously persisted snapshot from `path`.
    ///
    /// Returns an empty cache when the file is absent (first run). Any
    /// other I/O error, bincode decode failure, or version mismatch is
    /// surfaced as `Err`; the daemon caller is expected to log and start
    /// empty. Stat-verification at the `get_or_hash_with` call site re-checks
    /// every loaded entry before use, so a stale on-disk snapshot cannot
    /// produce an incorrect cache key.
    ///
    /// # Errors
    ///
    /// Any I/O error other than `NotFound`, any bincode decode failure,
    /// or any version mismatch.
    pub(super) fn load_from_disk(path: &Path) -> std::io::Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    path = %path.display(),
                    "compiler hash cache file not found, starting empty"
                );
                return Ok(Self::new());
            }
            Err(e) => return Err(e),
        };

        let snapshot: PersistedCompilerHashes = bincode::deserialize(&bytes)
            .map_err(|e| std::io::Error::other(format!("bincode deserialize: {e}")))?;
        if snapshot.version != FORMAT_VERSION {
            return Err(std::io::Error::other(format!(
                "compiler hash cache version mismatch: file={}, expected={}",
                snapshot.version, FORMAT_VERSION
            )));
        }

        let entries = DashMap::with_capacity(snapshot.entries.len());
        let entry_count = snapshot.entries.len();
        for (key, value) in snapshot.entries {
            entries.insert(key, value);
        }
        tracing::info!(
            path = %path.display(),
            entries = entry_count,
            "compiler hash cache restored from disk"
        );
        Ok(Self {
            entries,
            scoped_entries: DashMap::new(),
            probes: KeyedLocks::default(),
            dirty: AtomicBool::new(false),
        })
    }
}

fn write_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary
        .into_temp_path()
        .persist(target)
        .map_err(|error| error.error)
}

/// A tool identity together with whether its version probe succeeded.
#[derive(Clone, Copy)]
pub(super) enum RustcIdentity {
    VerifiedVersion(ContentHash),
    FileFallback(ContentHash),
}

impl RustcIdentity {
    fn hash(self) -> ContentHash {
        match self {
            Self::VerifiedVersion(hash) | Self::FileFallback(hash) => hash,
        }
    }

    fn is_verified_version(self) -> bool {
        matches!(self, Self::VerifiedVersion(_))
    }
}

fn warn_rustc_identity_fallback(path: &Path, reason: &'static str) {
    tracing::warn!(
        event = "compiler_identity_fallback_flavor",
        compiler = %path.display(),
        compiler_family = "rustc",
        reason,
        "rustc identity probe did not yield `-vV`; using an uncached file-hash fallback for this request"
    );
    crate::core::lifecycle::write_event(
        crate::core::lifecycle::EVENT_COMPILER_IDENTITY_FALLBACK_FLAVOR,
        serde_json::json!({
            "compiler": path.display().to_string(),
            "compiler_family": "rustc",
            "reason": reason,
        }),
    );
}

fn versioned_identity_from_probe(
    path: &Path,
    version_flag: &str,
    timeout: Duration,
    probe: ProbeOutcome,
    binary: ContentHash,
) -> RustcIdentity {
    let reason = match probe {
        ProbeOutcome::Completed(output) if output.success && !output.stdout.is_empty() => {
            return RustcIdentity::VerifiedVersion(version_and_binary(&output.stdout, binary));
        }
        ProbeOutcome::TimedOut => {
            warn_probe_timeout(path, timeout);
            "probe_timeout"
        }
        ProbeOutcome::SpawnFailed => "probe_spawn_failed",
        ProbeOutcome::Completed(_) => "probe_degenerate_output",
    };
    if version_flag == "-vV" {
        warn_rustc_identity_fallback(path, reason);
    }
    RustcIdentity::FileFallback(binary)
}

pub(super) fn version_and_binary(version: &[u8], binary: ContentHash) -> ContentHash {
    let mut hash = crate::hash::StreamHasher::new();
    hash.update(b"zccache-versioned-tool-v1\0");
    hash.update(binary.as_bytes());
    hash.update(version);
    hash.finalize()
}

fn versioned_identity(path: &Path, version_flag: &str) -> Option<RustcIdentity> {
    versioned_identity_with_env(path, version_flag, &[])
}

fn versioned_identity_with_env(
    path: &Path,
    version_flag: &str,
    client_env: &[(String, String)],
) -> Option<RustcIdentity> {
    let binary = crate::hash::hash_file(path).ok()?;
    let cmd = super::compiler_spawn::apply_rustup_probe_env(
        super::compiler_spawn::compiler_identity_probe_spawn(path, version_flag),
        client_env,
    );
    let timeout = rustc_probe_timeout();
    let probe = output_within(path, cmd, timeout);
    Some(versioned_identity_from_probe(
        path,
        version_flag,
        timeout,
        probe,
        binary,
    ))
}

async fn versioned_identity_async(
    path: NormalizedPath,
    version_flag: &'static str,
) -> Option<RustcIdentity> {
    versioned_identity_with_env_async(path, version_flag, Vec::new()).await
}

async fn versioned_identity_with_env_async(
    path: NormalizedPath,
    version_flag: &'static str,
    client_env: Vec<(String, String)>,
) -> Option<RustcIdentity> {
    let cmd = super::compiler_spawn::apply_rustup_probe_env(
        super::compiler_spawn::compiler_identity_probe_spawn(&path, version_flag),
        &client_env,
    );
    let timeout = rustc_probe_timeout();
    let probe = output_within_async(&path, cmd, timeout).await;
    kernal_api::async_engine::launch_blocking(move || {
        let binary = crate::hash::hash_file(&path).ok()?;
        Some(versioned_identity_from_probe(
            &path,
            version_flag,
            timeout,
            probe,
            binary,
        ))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
pub(super) fn hash_rustc_identity(path: &Path) -> Option<ContentHash> {
    versioned_identity(path, "-vV").map(RustcIdentity::hash)
}

/// The identity of a C/C++ compiler whose `--version` succeeded.
///
/// The version text alone is not enough: a cc driver script with other baked-in
/// flags (`/MD` or `/MT`, another SDK include path) reports the same text and
/// writes another object. The result is memoized per file stamp, so the bytes
/// are read once per compiler.
fn cc_version_identity(path: &Path, version: &[u8]) -> Option<ContentHash> {
    let binary = crate::hash::hash_file(path).ok()?;
    let mut hash = crate::hash::StreamHasher::new();
    hash.update(b"zccache-cc-identity-v1\0");
    hash.update(binary.as_bytes());
    hash.update(version);
    Some(hash.finalize())
}

/// Compute a content hash that uniquely identifies a C/C++ compiler build
/// (clang, gcc, MSVC `cl.exe`), mirroring [`hash_rustc_identity`] for issue
/// #1166: the C/C++ compile cache key did not previously vary on compiler
/// binary identity, so an in-place toolchain upgrade (same path, new
/// binary content) could serve stale object files from cache.
///
/// Combines the `<compiler> --version` output with the file's content hash
/// (see [`cc_version_identity`]). Uses the content hash alone on spawn
/// failure, non-zero exit, or empty stdout so cache keys are still well-defined for
/// stubbed binaries (unit tests) and broken toolchains, or for compilers
/// (e.g. some `cl.exe` invocations) that only print version info to
/// stderr — see the TODO below.
pub(super) fn hash_cc_identity(path: &Path) -> Option<ContentHash> {
    let cmd = super::compiler_spawn::compiler_identity_probe_spawn(path, "--version");
    let timeout = rustc_probe_timeout();
    match output_within(path, cmd, timeout) {
        ProbeOutcome::Completed(output) if output.success && !output.stdout.is_empty() => {
            cc_version_identity(path, &output.stdout)
        }
        ProbeOutcome::TimedOut => {
            warn_probe_timeout(path, timeout);
            crate::hash::hash_file(path).ok()
        }
        // Spawn failure (stub binaries in unit tests), non-zero exit, or
        // empty stdout (e.g. MSVC `cl.exe`, which prints its banner to
        // stderr and errors without input) — fall through to the
        // file-content hash so keys stay well-defined.
        //
        // TODO(#1167): this degenerate-probe fallback reuses
        // `hash_rustc_identity`'s existing shape as-is. Issue #1167 will
        // define stricter fallback/degenerate-result policy (e.g.
        // distinguishing "compiler present but --version unsupported"
        // from "compiler missing entirely"); do not add new policy here.
        ProbeOutcome::Completed(_) | ProbeOutcome::SpawnFailed => crate::hash::hash_file(path).ok(),
    }
}

/// Async sibling of [`hash_cc_identity`]. See that function's doc comment
/// for the rationale (issue #1166).
pub(super) async fn hash_cc_identity_async(path: NormalizedPath) -> Option<ContentHash> {
    let cmd = super::compiler_spawn::compiler_identity_probe_spawn(&path, "--version");
    let timeout = rustc_probe_timeout();
    match output_within_async(&path, cmd, timeout).await {
        ProbeOutcome::Completed(output) if output.success && !output.stdout.is_empty() => {
            cc_version_identity(&path, &output.stdout)
        }
        ProbeOutcome::TimedOut => {
            warn_probe_timeout(&path, timeout);
            crate::hash::hash_file(&path).ok()
        }
        // TODO(#1167): see the sync `hash_cc_identity` fallback arm above.
        ProbeOutcome::Completed(_) | ProbeOutcome::SpawnFailed => {
            crate::hash::hash_file(&path).ok()
        }
    }
}

/// Identify a generated Dylint driver by its semantic version rather than its
/// byte-for-byte executable image.
///
/// Cargo Dylint builds the driver in a fresh temporary package. Equivalent
/// rebuilds can therefore differ in debug paths or linker build IDs even
/// though `dylint-driver -V` and behavior are unchanged. Hashing the complete
/// image prevents cache reuse across those rebuilds. The inner rustc identity
/// and every loaded lint-library content hash are independently included in
/// the Dylint cache-input fingerprint.
pub(super) async fn hash_dylint_driver_identity_async(
    path: NormalizedPath,
    client_env: Vec<(String, String)>,
) -> Option<ContentHash> {
    let cmd = super::client_env::overlay_probe_env(
        super::compiler_spawn::compiler_identity_probe_spawn(&path, "-V"),
        client_env,
    );
    let timeout = rustc_probe_timeout();
    match output_within_async(&path, cmd, timeout).await {
        ProbeOutcome::Completed(output) if output.success && !output.stdout.is_empty() => {
            Some(crate::hash::hash_bytes(&output.stdout))
        }
        ProbeOutcome::TimedOut => {
            warn_probe_timeout(&path, timeout);
            crate::hash::hash_file(&path).ok()
        }
        ProbeOutcome::Completed(_) | ProbeOutcome::SpawnFailed => {
            crate::hash::hash_file(&path).ok()
        }
    }
}

#[cfg(test)]
pub(super) async fn hash_rustc_identity_async(path: NormalizedPath) -> Option<ContentHash> {
    versioned_identity_async(path, "-vV")
        .await
        .map(RustcIdentity::hash)
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "#2027: test fixtures spawn helper processes, not compilers"
)]
mod probe_timeout_tests {
    //! Issue #972: the `<compiler> -vV` identity probe must be bounded so a
    //! hung wrapper compiler cannot block cache-key computation.
    use super::{output_within, ProbeOutcome};
    use std::path::Path;
    use std::time::Duration;

    fn slow_cmd() -> kernal_api::SpawnSpec {
        if crate::platform::host::is_windows() {
            // ~30 s: 31 pings ~1 s apart.
            kernal_api::SpawnSpec::new("cmd")
                .arg("/c")
                .arg("ping -n 31 127.0.0.1 >nul")
        } else {
            kernal_api::SpawnSpec::new("sh").arg("-c").arg("sleep 30")
        }
    }

    fn fast_cmd() -> kernal_api::SpawnSpec {
        if crate::platform::host::is_windows() {
            kernal_api::SpawnSpec::new("cmd").arg("/c").arg("echo hi")
        } else {
            kernal_api::SpawnSpec::new("sh").arg("-c").arg("echo hi")
        }
    }

    #[test]
    fn times_out_on_hung_compiler() {
        // A probe that would run ~30 s is abandoned in ~200 ms.
        let start = std::time::Instant::now();
        let outcome = output_within(
            Path::new("probe-test"),
            slow_cmd(),
            Duration::from_millis(200),
        );
        assert!(
            matches!(outcome, ProbeOutcome::TimedOut),
            "a slow probe must time out"
        );
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timeout did not bound the wait (took {:?})",
            start.elapsed()
        );
    }

    #[test]
    fn completes_fast_command() {
        match output_within(Path::new("probe-test"), fast_cmd(), Duration::from_secs(30)) {
            ProbeOutcome::Completed(output) => assert!(output.success),
            other @ (ProbeOutcome::TimedOut | ProbeOutcome::SpawnFailed) => panic!(
                "expected Completed, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn spawn_failed_for_missing_binary() {
        let cmd = kernal_api::SpawnSpec::new("zzz-nonexistent-compiler-xyz-972");
        assert!(matches!(
            output_within(Path::new("probe-test"), cmd, Duration::from_secs(5)),
            ProbeOutcome::SpawnFailed
        ));
    }

    #[test]
    fn timeout_is_not_held_open_by_escaped_descendant_pipes() {
        if !crate::platform::host::is_linux() {
            return;
        }
        let cmd = kernal_api::SpawnSpec::new("sh")
            .arg("-c")
            .arg("setsid sh -c 'sleep 3' & sleep 30");

        let start = std::time::Instant::now();
        let outcome = output_within(Path::new("probe-test"), cmd, Duration::from_millis(100));

        assert!(
            matches!(outcome, ProbeOutcome::TimedOut),
            "the outer probe must time out"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "an escaped descendant retained a reader thread for {:?}",
            start.elapsed()
        );
    }
}

#[cfg(test)]
mod dirty_flag_tests {
    //! zccache#1775: the shutdown save path skips a clean cache entirely.
    use super::CompilerHashCache;
    use crate::hash::ContentHash;

    #[test]
    fn starts_clean_and_take_dirty_resets_it() {
        let cache = CompilerHashCache::new();
        assert!(!cache.is_dirty());
        assert!(!cache.take_dirty(), "nothing to clear on a fresh cache");
    }

    #[test]
    fn caching_a_hash_marks_dirty_until_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let compiler = tmp.path().join("cc");
        std::fs::write(&compiler, b"fake compiler").unwrap();
        let cache = CompilerHashCache::new();

        cache.get_or_hash_with(&compiler, |_| Some(ContentHash::from_bytes([1; 32])));
        assert!(cache.is_dirty());
        assert!(cache.take_dirty());
        assert!(
            !cache.is_dirty(),
            "take_dirty must clear the flag for the next caller"
        );
        assert!(!cache.take_dirty(), "already clear, second take is a no-op");
    }

    #[test]
    fn merge_from_does_not_mark_dirty() {
        let loaded = CompilerHashCache::new();
        let tmp = tempfile::tempdir().unwrap();
        let compiler = tmp.path().join("cc");
        std::fs::write(&compiler, b"fake compiler").unwrap();
        loaded.get_or_hash_with(&compiler, |_| Some(ContentHash::from_bytes([2; 32])));

        let live = CompilerHashCache::new();
        live.merge_from(loaded);

        assert!(
            !live.is_dirty(),
            "a background disk load must not require an immediate re-save"
        );
    }
}

#[cfg(test)]
#[path = "tests/compiler_probe_spawn_guard.rs"]
mod probe_spawn_guard_tests;

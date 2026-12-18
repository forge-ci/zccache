//! Daemon-exclusive per-repo Fjall KV metadata store for zccache (soldr#4705).
//!
//! Replaces whole-file rewrites (`depgraph.bin` + `depgraph.entries/`,
//! `index.bin` + `index.entries/`, `metadata.bin`, `compiler_hash.bin`,
//! `system_includes.bin`) and loose-file metadata (`rust-library-metadata-v1/`)
//! with one bounded `zackees/fjall` (`upstream/correctness-20261017`, 3.1.12)
//! database partitioned into per-repo keyspaces + `portable_deps` + singleton
//! metadata keyspaces, while preserving `.staged-v2/` compiler output blobs on
//! the filesystem (WiscKey blob separation).
//!
//! Key invariants enforced by construction:
//! - `index_block_pinning_policy = PinningPolicy::all(false)` and
//!   `filter_block_pinning_policy = PinningPolicy::all(false)` (`datalake-core#396`)
//!   so all index/bloom memory stays strictly inside `cache_size`.
//! - Hot-path writes use `PersistMode::Buffer` (0 hot-path `fsync`). The full
//!   durable checkpoint (memtable rotation + `PersistMode::SyncAll`) runs when
//!   `inflight_compiles == 0` or on explicit checkpoint/snapshot export. A host
//!   that never goes idle still gets a journal-only `SyncAll` once the last
//!   durable point is older than [`FjallStoreConfig::max_durable_lag`]
//!   (zccache#2443), so its power-loss window is bounded.
//! - Per-repo resident RAM shards keep active compiling repos 100% resident in
//!   RAM while PSI pressure evicts the coldest non-active repo shard whole.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use fjall::config::PinningPolicy;
use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use serde::{Deserialize, Serialize};

use crate::NormalizedPath;

/// Canonical namespace for `$CARGO_HOME/registry` portable dependency crates.
pub const PORTABLE_DEPS_NAMESPACE: &str = "portable_deps";

/// Keyspace folding `metadata.bin`.
pub const KS_META_FSCACHE: &str = "meta_fscache";
/// Keyspace folding `compiler_hash.bin`.
pub const KS_META_COMPILER_HASH: &str = "meta_compiler_hash";
/// Keyspace folding `system_includes.bin`.
pub const KS_META_SYSTEM_INCLUDES: &str = "meta_system_includes";
/// Keyspace folding `rust-library-metadata-v1/` (eliminating thousands of loose `.ls` files).
pub const KS_RUST_LIB_META_V1: &str = "rust_lib_meta_v1";
/// Keyspace tracking registered repo namespaces and LRU recency.
pub const KS_REPO_REGISTRY: &str = "repo_registry";

const PREFIX_DEPGRAPH: &[u8] = b"dg:";
const PREFIX_ARTIFACT_INDEX: &[u8] = b"idx:";

/// Default block-cache capacity (64 MiB).
pub const DEFAULT_CACHE_SIZE_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum single journal value size (16 MiB, `zackees/fjall#4`).
pub const DEFAULT_MAX_JOURNAL_VALUE_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum hot resident repos in daemon RAM.
pub const DEFAULT_MAX_RESIDENT_REPOS: usize = 8;
/// Default maximum hot resident bytes across per-repo RAM shards (64 MiB).
pub const DEFAULT_MAX_RESIDENT_BYTES: u64 = 64 * 1024 * 1024;
/// Default bound on how long buffered writes may wait for an `fsync` while
/// compiles are continuously in flight (zccache#2443).
pub const DEFAULT_MAX_DURABLE_LAG: Duration = Duration::from_secs(60);

/// Configuration for [`FjallMetadataStore`].
#[derive(Debug, Clone, Copy)]
pub struct FjallStoreConfig {
    pub cache_size_bytes: u64,
    pub max_journal_value_bytes: usize,
    pub max_resident_repos: usize,
    pub max_resident_bytes: u64,
    /// Oldest a durable point may get before a busy checkpoint syncs the
    /// journal anyway. `Duration::ZERO` syncs on every dirty busy checkpoint.
    pub max_durable_lag: Duration,
}

impl Default for FjallStoreConfig {
    fn default() -> Self {
        Self {
            cache_size_bytes: DEFAULT_CACHE_SIZE_BYTES,
            max_journal_value_bytes: DEFAULT_MAX_JOURNAL_VALUE_BYTES,
            max_resident_repos: DEFAULT_MAX_RESIDENT_REPOS,
            max_resident_bytes: DEFAULT_MAX_RESIDENT_BYTES,
            max_durable_lag: DEFAULT_MAX_DURABLE_LAG,
        }
    }
}

/// Singleton metadata blobs folded into dedicated Fjall keyspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SingletonMetaKind {
    FscacheMetadata,
    CompilerHash,
    SystemIncludes,
}

impl SingletonMetaKind {
    const fn keyspace_name(self) -> &'static str {
        match self {
            Self::FscacheMetadata => KS_META_FSCACHE,
            Self::CompilerHash => KS_META_COMPILER_HASH,
            Self::SystemIncludes => KS_META_SYSTEM_INCLUDES,
        }
    }
}

/// Portable single-repo snapshot payload exported from [`FjallMetadataStore`].
///
/// Contains ONLY the target repository's depgraph + artifact-index keys plus
/// ONLY the caller-referenced `portable_deps` keys — never unrelated repos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoKvSnapshot {
    pub schema_version: u32,
    pub repo_id: String,
    pub depgraph_entries: Vec<(Vec<u8>, Vec<u8>)>,
    pub artifact_index_entries: Vec<(Vec<u8>, Vec<u8>)>,
    pub portable_depgraph_entries: Vec<(Vec<u8>, Vec<u8>)>,
    pub portable_artifact_index_entries: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Receipt returned by [`FjallMetadataStore::import_repo_snapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepoKvImportReceipt {
    pub repo_depgraph_entries: usize,
    pub repo_artifact_entries: usize,
    pub portable_depgraph_entries: usize,
    pub portable_artifact_entries: usize,
}

/// Per-repo metadata stored in `repo_registry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoShardInfo {
    pub repo_id: String,
    pub keyspace_name: String,
    pub last_accessed_unix_ms: u64,
}

#[derive(Default)]
struct RepoResidentShard {
    depgraph: BTreeMap<Vec<u8>, Vec<u8>>,
    artifact_index: BTreeMap<Vec<u8>, Vec<u8>>,
    approx_bytes: u64,
    last_accessed_unix_ms: u64,
}

/// Build the strictly-bounded `KeyspaceCreateOptions` required by #4705:
/// both index and filter block pinning disabled (`PinningPolicy::all(false)`)
/// and `manual_journal_persist = true`.
#[must_use]
pub fn bounded_keyspace_options() -> KeyspaceCreateOptions {
    let mut opts = KeyspaceCreateOptions::default();
    opts.index_block_pinning_policy = PinningPolicy::all(false);
    opts.filter_block_pinning_policy = PinningPolicy::all(false);
    opts.data_block_compression_policy =
        fjall::config::CompressionPolicy::all(fjall::CompressionType::Lz4);
    opts
}

/// Map a canonical repository identity (e.g. `github.com/forge-ci/soldr` or
/// `https://github.com/forge-ci/soldr.git`) to a deterministic Fjall keyspace
/// name (`portable_deps` or `repo_<16-hex>`).
#[must_use]
pub fn repo_keyspace_name(repo_id: &str) -> String {
    let normalized = canonical_repo_identity(repo_id);
    if normalized == PORTABLE_DEPS_NAMESPACE {
        return PORTABLE_DEPS_NAMESPACE.to_string();
    }
    let digest = kernal_api::hash::blake3_bytes(normalized.as_bytes()).to_hex();
    format!("repo_{}", &digest.as_str()[..16])
}

/// Normalize a Git origin URL or canonical repo path into a stable namespace
/// string (`github.com/<org>/<repo>`).
#[must_use]
pub fn canonical_repo_identity(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed == PORTABLE_DEPS_NAMESPACE {
        return PORTABLE_DEPS_NAMESPACE.to_string();
    }
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("ssh://"))
        .unwrap_or(trimmed);
    let stripped = stripped.strip_suffix(".git").unwrap_or(stripped);
    stripped.trim_end_matches('/').to_ascii_lowercase()
}

/// Daemon-exclusive Fjall KV metadata store with per-repo keyspace isolation
/// and bounded hot-repo RAM residency.
pub struct FjallMetadataStore {
    root: NormalizedPath,
    config: FjallStoreConfig,
    db: Database,
    keyspaces: DashMap<String, Keyspace>,
    resident_shards: DashMap<String, RepoResidentShard>,
    buffered_flushes: AtomicU64,
    sync_flushes: AtomicU64,
    dirty: AtomicBool,
    /// Reference point for `last_durable_ns`; opening counts as durable
    /// because recovery replays only what reached disk.
    opened_at: Instant,
    /// Nanoseconds after `opened_at` of the last `PersistMode::SyncAll`.
    last_durable_ns: AtomicU64,
}

impl FjallMetadataStore {
    /// Open or create a daemon-exclusive Fjall store at `dir` with default
    /// bounded settings (`64 MiB` cache, `PinningPolicy::all(false)`,
    /// `PersistMode::Buffer`).
    pub fn open_default(dir: &Path) -> io::Result<Self> {
        Self::open(dir, FjallStoreConfig::default())
    }

    /// Open or create a daemon-exclusive Fjall store at `dir` with explicit
    /// configuration.
    pub fn open(dir: &Path, config: FjallStoreConfig) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let db = Database::builder(dir)
            .cache_size(config.cache_size_bytes)
            .worker_threads(1)
            .max_journal_value_bytes(Some(config.max_journal_value_bytes))
            .manual_journal_persist(true)
            .open()
            .map_err(fjall_err)?;

        Ok(Self {
            root: NormalizedPath::new(dir),
            config,
            db,
            keyspaces: DashMap::new(),
            resident_shards: DashMap::new(),
            buffered_flushes: AtomicU64::new(0),
            sync_flushes: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            opened_at: Instant::now(),
            last_durable_ns: AtomicU64::new(0),
        })
    }

    /// Root directory of this Fjall store on disk.
    #[must_use]
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// Configured block-cache capacity in bytes.
    #[must_use]
    pub fn cache_capacity_bytes(&self) -> u64 {
        self.db.cache_capacity()
    }

    /// Current resident block-cache usage reported by Fjall.
    #[must_use]
    pub fn cache_usage_bytes(&self) -> u64 {
        self.db.cache_size()
    }

    /// Number of hot-path `PersistMode::Buffer` flushes performed.
    #[must_use]
    pub fn buffered_flush_count(&self) -> u64 {
        self.buffered_flushes.load(Ordering::Relaxed)
    }

    /// Number of durable `PersistMode::SyncAll` checkpoints performed.
    #[must_use]
    pub fn sync_flush_count(&self) -> u64 {
        self.sync_flushes.load(Ordering::Relaxed)
    }

    /// Total disk usage reported by Fjall (keyspaces + active journal).
    pub fn disk_usage_bytes(&self) -> io::Result<u64> {
        self.db.disk_space().map_err(fjall_err)
    }

    /// Disk space occupied by persisted LSM keyspace SSTables (excluding the
    /// fixed sparse pre-allocated active journal placeholder).
    #[must_use]
    pub fn keyspaces_disk_space_bytes(&self) -> u64 {
        self.keyspaces.iter().fold(0u64, |acc, entry| {
            acc.saturating_add(entry.value().disk_space())
        })
    }

    /// Number of active/retained journal files in Fjall.
    #[must_use]
    pub fn journal_count(&self) -> usize {
        self.db.journal_count()
    }

    /// Bytes used by the active journal plus sealed journals awaiting flush.
    pub fn journal_disk_space_bytes(&self) -> io::Result<u64> {
        self.db.journal_disk_space().map_err(fjall_err)
    }

    /// Memtable flushes queued or running on fjall's worker.
    #[must_use]
    pub fn outstanding_flushes(&self) -> usize {
        self.db.outstanding_flushes()
    }

    /// Time since the last durable `PersistMode::SyncAll` (or since open).
    #[must_use]
    pub fn durable_lag(&self) -> Duration {
        let since_durable_ns = self
            .elapsed_ns()
            .saturating_sub(self.last_durable_ns.load(Ordering::Acquire));
        Duration::from_nanos(since_durable_ns)
    }

    fn elapsed_ns(&self) -> u64 {
        u64::try_from(self.opened_at.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn mark_durable(&self) {
        self.last_durable_ns
            .fetch_max(self.elapsed_ns(), Ordering::AcqRel);
        self.sync_flushes.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether `repo_id`'s hot shard is currently resident in daemon RAM.
    #[must_use]
    pub fn is_repo_resident(&self, repo_id: &str) -> bool {
        let canonical = canonical_repo_identity(repo_id);
        self.resident_shards.contains_key(&canonical)
    }

    /// Number of currently resident per-repo RAM shards.
    #[must_use]
    pub fn resident_repo_count(&self) -> usize {
        self.resident_shards.len()
    }

    /// Total approximate resident RAM bytes across per-repo shards.
    #[must_use]
    pub fn resident_bytes(&self) -> u64 {
        self.resident_shards
            .iter()
            .fold(0u64, |acc, entry| acc.saturating_add(entry.approx_bytes))
    }

    /// Insert or update a single depgraph context entry for `repo_id` (hot path:
    /// zero `fsync`).
    pub fn put_depgraph_entry(&self, repo_id: &str, key: &[u8], value: &[u8]) -> io::Result<()> {
        let canonical = canonical_repo_identity(repo_id);
        let ks = self.repo_keyspace(&canonical)?;
        let prefixed = prefix_key(PREFIX_DEPGRAPH, key);
        ks.insert(prefixed, value).map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        self.record_resident_depgraph(&canonical, key, value);
        Ok(())
    }

    /// Atomically insert a batch of depgraph entries for `repo_id` with
    /// `PersistMode::Buffer` (zero hot-path `fsync`).
    pub fn put_depgraph_batch<K, V>(&self, repo_id: &str, entries: &[(K, V)]) -> io::Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        if entries.is_empty() {
            return Ok(());
        }
        let canonical = canonical_repo_identity(repo_id);
        let ks = self.repo_keyspace(&canonical)?;
        let mut batch = self.db.batch().durability(Some(PersistMode::Buffer));
        for (k, v) in entries {
            batch.insert(&ks, prefix_key(PREFIX_DEPGRAPH, k.as_ref()), v.as_ref());
        }
        batch.commit().map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        self.buffered_flushes.fetch_add(1, Ordering::Relaxed);
        for (k, v) in entries {
            self.record_resident_depgraph(&canonical, k.as_ref(), v.as_ref());
        }
        Ok(())
    }

    /// Look up a depgraph entry for `repo_id` (checks 100%-resident hot RAM
    /// shard first, then Fjall keyspace).
    pub fn get_depgraph_entry(&self, repo_id: &str, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let canonical = canonical_repo_identity(repo_id);
        if let Some(mut shard) = self.resident_shards.get_mut(&canonical) {
            shard.last_accessed_unix_ms = now_unix_ms();
            if let Some(val) = shard.depgraph.get(key) {
                return Ok(Some(val.clone()));
            }
        }
        let ks_name = repo_keyspace_name(&canonical);
        let Some(ks) = self.existing_keyspace(&ks_name)? else {
            return Ok(None);
        };
        let found = ks
            .get(prefix_key(PREFIX_DEPGRAPH, key))
            .map_err(fjall_err)?
            .map(|slice| slice.to_vec());
        if let Some(ref bytes) = found {
            self.record_resident_depgraph(&canonical, key, bytes);
        }
        Ok(found)
    }

    /// Insert or update an artifact index entry for `repo_id` (metadata only;
    /// `.staged-v2/` blobs remain untouched on disk).
    pub fn put_artifact_index(&self, repo_id: &str, key: &[u8], value: &[u8]) -> io::Result<()> {
        let canonical = canonical_repo_identity(repo_id);
        let ks = self.repo_keyspace(&canonical)?;
        ks.insert(prefix_key(PREFIX_ARTIFACT_INDEX, key), value)
            .map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        self.record_resident_index(&canonical, key, value);
        Ok(())
    }

    /// Atomically commit a batch of artifact index entries for `repo_id` with
    /// `PersistMode::Buffer` (zero hot-path `fsync`).
    pub fn put_artifact_index_batch<K, V>(
        &self,
        repo_id: &str,
        entries: &[(K, V)],
    ) -> io::Result<()>
    where
        K: AsRef<[u8]>,
        V: AsRef<[u8]>,
    {
        if entries.is_empty() {
            return Ok(());
        }
        let canonical = canonical_repo_identity(repo_id);
        let ks = self.repo_keyspace(&canonical)?;
        let mut batch = self.db.batch().durability(Some(PersistMode::Buffer));
        for (k, v) in entries {
            batch.insert(
                &ks,
                prefix_key(PREFIX_ARTIFACT_INDEX, k.as_ref()),
                v.as_ref(),
            );
        }
        batch.commit().map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        self.buffered_flushes.fetch_add(1, Ordering::Relaxed);
        for (k, v) in entries {
            self.record_resident_index(&canonical, k.as_ref(), v.as_ref());
        }
        Ok(())
    }

    /// Remove a batch of artifact index keys for `repo_id` with `PersistMode::Buffer`.
    pub fn remove_artifact_index_batch(&self, repo_id: &str, keys: &[&str]) -> io::Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let canonical = canonical_repo_identity(repo_id);
        let ks = self.repo_keyspace(&canonical)?;
        let mut batch = self.db.batch().durability(Some(PersistMode::Buffer));
        for key in keys {
            batch.remove(&ks, prefix_key(PREFIX_ARTIFACT_INDEX, key.as_bytes()));
        }
        batch.commit().map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        self.buffered_flushes.fetch_add(1, Ordering::Relaxed);
        if let Some(mut shard) = self.resident_shards.get_mut(&canonical) {
            for key in keys {
                if let Some(prev) = shard.artifact_index.remove(key.as_bytes()) {
                    let delta = (key.len() + prev.len()) as u64;
                    shard.approx_bytes = shard.approx_bytes.saturating_sub(delta);
                }
            }
        }
        Ok(())
    }

    /// Remove every artifact index entry for `repo_id` with `PersistMode::Buffer`.
    pub fn clear_artifact_index(&self, repo_id: &str) -> io::Result<()> {
        let canonical = canonical_repo_identity(repo_id);
        let ks = self.repo_keyspace(&canonical)?;
        let existing = collect_prefixed(&ks, PREFIX_ARTIFACT_INDEX)?;
        if !existing.is_empty() {
            let mut batch = self.db.batch().durability(Some(PersistMode::Buffer));
            for (k, _) in &existing {
                batch.remove(&ks, prefix_key(PREFIX_ARTIFACT_INDEX, k));
            }
            batch.commit().map_err(fjall_err)?;
            self.dirty.store(true, Ordering::Release);
            self.buffered_flushes.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(mut shard) = self.resident_shards.get_mut(&canonical) {
            shard.artifact_index.clear();
            shard.approx_bytes = shard.depgraph.iter().fold(0u64, |acc, (k, v)| {
                acc.saturating_add((k.len() + v.len()) as u64)
            });
        }
        Ok(())
    }

    /// Look up an artifact index entry for `repo_id`.
    pub fn get_artifact_index(&self, repo_id: &str, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        let canonical = canonical_repo_identity(repo_id);
        if let Some(mut shard) = self.resident_shards.get_mut(&canonical) {
            shard.last_accessed_unix_ms = now_unix_ms();
            if let Some(val) = shard.artifact_index.get(key) {
                return Ok(Some(val.clone()));
            }
        }
        let ks_name = repo_keyspace_name(&canonical);
        let Some(ks) = self.existing_keyspace(&ks_name)? else {
            return Ok(None);
        };
        let found = ks
            .get(prefix_key(PREFIX_ARTIFACT_INDEX, key))
            .map_err(fjall_err)?
            .map(|slice| slice.to_vec());
        if let Some(ref bytes) = found {
            self.record_resident_index(&canonical, key, bytes);
        }
        Ok(found)
    }

    /// Read all depgraph entries for a single `repo_id`.
    pub fn list_depgraph_entries(&self, repo_id: &str) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let canonical = canonical_repo_identity(repo_id);
        let ks_name = repo_keyspace_name(&canonical);
        let Some(ks) = self.existing_keyspace(&ks_name)? else {
            return Ok(Vec::new());
        };
        collect_prefixed(&ks, PREFIX_DEPGRAPH)
    }

    /// Read all artifact index entries for a single `repo_id`.
    pub fn list_artifact_index_entries(
        &self,
        repo_id: &str,
    ) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let canonical = canonical_repo_identity(repo_id);
        let ks_name = repo_keyspace_name(&canonical);
        let Some(ks) = self.existing_keyspace(&ks_name)? else {
            return Ok(Vec::new());
        };
        collect_prefixed(&ks, PREFIX_ARTIFACT_INDEX)
    }

    /// Store a `rust-library-metadata-v1` probe result in the `rust_lib_meta_v1`
    /// keyspace (replacing loose `.ls` files).
    pub fn put_rust_lib_meta(&self, key: &str, text: &str) -> io::Result<()> {
        let ks = self.ensure_keyspace(KS_RUST_LIB_META_V1)?;
        ks.insert(key.as_bytes(), text.as_bytes())
            .map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        self.flush_buffered()
    }

    /// Fetch a `rust-library-metadata-v1` probe result from `rust_lib_meta_v1`.
    pub fn get_rust_lib_meta(&self, key: &str) -> io::Result<Option<String>> {
        let Some(ks) = self.existing_keyspace(KS_RUST_LIB_META_V1)? else {
            return Ok(None);
        };
        let Some(bytes) = ks.get(key.as_bytes()).map_err(fjall_err)? else {
            return Ok(None);
        };
        Ok(String::from_utf8(bytes.to_vec()).ok())
    }

    /// Store a singleton metadata blob (`metadata.bin`, `compiler_hash.bin`, or
    /// `system_includes.bin`) under its dedicated keyspace.
    pub fn put_singleton_meta(
        &self,
        kind: SingletonMetaKind,
        key: &[u8],
        value: &[u8],
    ) -> io::Result<()> {
        let ks = self.ensure_keyspace(kind.keyspace_name())?;
        ks.insert(key, value).map_err(fjall_err)?;
        self.dirty.store(true, Ordering::Release);
        Ok(())
    }

    /// Read a singleton metadata blob from its dedicated keyspace.
    pub fn get_singleton_meta(
        &self,
        kind: SingletonMetaKind,
        key: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(ks) = self.existing_keyspace(kind.keyspace_name())? else {
            return Ok(None);
        };
        Ok(ks.get(key).map_err(fjall_err)?.map(|slice| slice.to_vec()))
    }

    /// Group-commit buffered writes to the OS page cache with ZERO hot-path
    /// `fsync` (`PersistMode::Buffer`).
    pub fn flush_buffered(&self) -> io::Result<()> {
        self.db.persist(PersistMode::Buffer).map_err(fjall_err)?;
        self.buffered_flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Idle-gated checkpoint. Returns whether a durable `SyncAll` ran.
    ///
    /// When idle (`inflight_compiles == 0`) it rotates memtables into
    /// compressed LZ4 SSTables and syncs cleanly. While compiles are in flight
    /// it flushes to the OS page cache (`PersistMode::Buffer`) and, once the
    /// last durable point is older than `max_durable_lag`, also syncs the
    /// journal (zccache#2443). That busy sync skips the rotation, which can wait
    /// seconds for fjall's flush worker; the store stays dirty so the next idle
    /// checkpoint still rotates.
    pub fn checkpoint_idle(&self, inflight_compiles: usize) -> io::Result<bool> {
        if !self.dirty.load(Ordering::Acquire) {
            return Ok(false);
        }
        if inflight_compiles == 0 {
            self.sync_durable()?;
            return Ok(true);
        }
        self.flush_buffered()?;
        if self.durable_lag() < self.config.max_durable_lag {
            return Ok(false);
        }
        self.sync_journal()?;
        Ok(true)
    }

    /// Journal-only durable point: `PersistMode::SyncAll` without memtable
    /// rotation. fjall holds its journal writer lock for the `fsync`, so
    /// concurrent inserts wait for it; `max_durable_lag` bounds how often.
    fn sync_journal(&self) -> io::Result<()> {
        self.db.persist(PersistMode::SyncAll).map_err(fjall_err)?;
        self.mark_durable();
        Ok(())
    }

    /// Explicit durable checkpoint for shutdown or snapshot export: rotates
    /// open keyspace memtables into compressed SSTables and calls
    /// `PersistMode::SyncAll`.
    pub fn sync_durable(&self) -> io::Result<()> {
        if !self.root.as_path().exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("fjall kv store directory missing: {}", self.root.display()),
            ));
        }
        let keyspaces: Vec<Keyspace> = self
            .keyspaces
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        let mut rotated = Vec::new();
        for ks in keyspaces {
            if ks.rotate_memtable().map_err(fjall_err)? {
                rotated.push(ks);
            }
        }
        if !rotated.is_empty() {
            let started = std::time::Instant::now();
            let budget = std::time::Duration::from_secs(5);
            while self.db.outstanding_flushes() > 0
                || self.db.journal_count() > 1
                || rotated.iter().any(|ks| ks.sealed_memtable_count() > 0)
            {
                if !self.root.as_path().exists() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "fjall kv store directory removed during flush: {}",
                            self.root.display()
                        ),
                    ));
                }
                if started.elapsed() >= budget {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        self.db.persist(PersistMode::SyncAll).map_err(fjall_err)?;
        self.dirty.store(false, Ordering::Release);
        self.mark_durable();
        Ok(())
    }

    /// Evict the coldest non-active repo shard whole from daemon RAM (called
    /// under Linux PSI / cgroup `memory.high` pressure or resident budget cap).
    pub fn evict_coldest_repo_shard(&self, active_repo: Option<&str>) -> Option<String> {
        let active_canon = active_repo.map(canonical_repo_identity);
        let victim = self
            .resident_shards
            .iter()
            .filter(|entry| {
                entry.key() != PORTABLE_DEPS_NAMESPACE
                    && active_canon.as_deref() != Some(entry.key().as_str())
            })
            .min_by_key(|entry| entry.last_accessed_unix_ms)
            .map(|entry| entry.key().clone())?;
        self.resident_shards.remove(&victim);
        let _ = self.flush_buffered();
        Some(victim)
    }

    /// Export ONLY `repo_id`'s keyspace entries plus ONLY the caller-referenced
    /// keys from `portable_deps` (single-repo snapshot, never leaking other
    /// repos' metadata).
    pub fn export_repo_snapshot(
        &self,
        repo_id: &str,
        referenced_portable_depgraph_keys: &[&[u8]],
        referenced_portable_artifact_keys: &[&[u8]],
    ) -> io::Result<RepoKvSnapshot> {
        let canonical = canonical_repo_identity(repo_id);
        let depgraph_entries = self.list_depgraph_entries(&canonical)?;
        let artifact_index_entries = self.list_artifact_index_entries(&canonical)?;

        let portable_ks = self.ensure_keyspace(PORTABLE_DEPS_NAMESPACE)?;
        let mut portable_depgraph_entries = Vec::new();
        for key in referenced_portable_depgraph_keys {
            if let Some(val) = portable_ks
                .get(prefix_key(PREFIX_DEPGRAPH, key))
                .map_err(fjall_err)?
            {
                portable_depgraph_entries.push((key.to_vec(), val.to_vec()));
            }
        }
        let mut portable_artifact_index_entries = Vec::new();
        for key in referenced_portable_artifact_keys {
            if let Some(val) = portable_ks
                .get(prefix_key(PREFIX_ARTIFACT_INDEX, key))
                .map_err(fjall_err)?
            {
                portable_artifact_index_entries.push((key.to_vec(), val.to_vec()));
            }
        }

        Ok(RepoKvSnapshot {
            schema_version: 1,
            repo_id: canonical,
            depgraph_entries,
            artifact_index_entries,
            portable_depgraph_entries,
            portable_artifact_index_entries,
        })
    }

    /// Import a single-repo [`RepoKvSnapshot`] into this store with
    /// `PersistMode::Buffer`.
    pub fn import_repo_snapshot(
        &self,
        snapshot: &RepoKvSnapshot,
    ) -> io::Result<RepoKvImportReceipt> {
        self.put_depgraph_batch(&snapshot.repo_id, &snapshot.depgraph_entries)?;
        self.put_artifact_index_batch(&snapshot.repo_id, &snapshot.artifact_index_entries)?;
        self.put_depgraph_batch(PORTABLE_DEPS_NAMESPACE, &snapshot.portable_depgraph_entries)?;
        self.put_artifact_index_batch(
            PORTABLE_DEPS_NAMESPACE,
            &snapshot.portable_artifact_index_entries,
        )?;
        Ok(RepoKvImportReceipt {
            repo_depgraph_entries: snapshot.depgraph_entries.len(),
            repo_artifact_entries: snapshot.artifact_index_entries.len(),
            portable_depgraph_entries: snapshot.portable_depgraph_entries.len(),
            portable_artifact_entries: snapshot.portable_artifact_index_entries.len(),
        })
    }

    /// List all registered repositories in `repo_registry`.
    pub fn list_repos(&self) -> io::Result<Vec<RepoShardInfo>> {
        let Some(reg) = self.existing_keyspace(KS_REPO_REGISTRY)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for guard in reg.iter() {
            let (_k, v) = guard.into_inner().map_err(fjall_err)?;
            if let Ok(info) = serde_json::from_slice::<RepoShardInfo>(&v) {
                out.push(info);
            }
        }
        Ok(out)
    }

    fn repo_keyspace(&self, canonical_repo: &str) -> io::Result<Keyspace> {
        let ks_name = repo_keyspace_name(canonical_repo);
        let existed = self.keyspaces.contains_key(&ks_name);
        let ks = self.ensure_keyspace(&ks_name)?;
        if !existed && canonical_repo != PORTABLE_DEPS_NAMESPACE {
            let reg = self.ensure_keyspace(KS_REPO_REGISTRY)?;
            let info = RepoShardInfo {
                repo_id: canonical_repo.to_string(),
                keyspace_name: ks_name,
                last_accessed_unix_ms: now_unix_ms(),
            };
            if let Ok(bytes) = serde_json::to_vec(&info) {
                let _ = reg.insert(canonical_repo.as_bytes(), bytes);
            }
        }
        Ok(ks)
    }

    fn existing_keyspace(&self, name: &str) -> io::Result<Option<Keyspace>> {
        if let Some(existing) = self.keyspaces.get(name) {
            return Ok(Some(existing.value().clone()));
        }
        if !self.db.keyspace_exists(name) {
            return Ok(None);
        }
        Ok(Some(self.ensure_keyspace(name)?))
    }

    fn ensure_keyspace(&self, name: &str) -> io::Result<Keyspace> {
        if let Some(existing) = self.keyspaces.get(name) {
            return Ok(existing.value().clone());
        }
        let ks = self
            .db
            .keyspace(name, bounded_keyspace_options)
            .map_err(fjall_err)?;
        self.keyspaces.insert(name.to_string(), ks.clone());
        Ok(ks)
    }

    fn record_resident_depgraph(&self, canonical: &str, key: &[u8], value: &[u8]) {
        self.evict_if_over_resident_budget(canonical);
        let mut shard = self
            .resident_shards
            .entry(canonical.to_string())
            .or_default();
        let added = (key.len() + value.len()) as u64;
        if let Some(prev) = shard.depgraph.insert(key.to_vec(), value.to_vec()) {
            shard.approx_bytes = shard
                .approx_bytes
                .saturating_sub((key.len() + prev.len()) as u64);
        }
        shard.approx_bytes = shard.approx_bytes.saturating_add(added);
        shard.last_accessed_unix_ms = now_unix_ms();
    }

    fn record_resident_index(&self, canonical: &str, key: &[u8], value: &[u8]) {
        self.evict_if_over_resident_budget(canonical);
        let mut shard = self
            .resident_shards
            .entry(canonical.to_string())
            .or_default();
        let added = (key.len() + value.len()) as u64;
        if let Some(prev) = shard.artifact_index.insert(key.to_vec(), value.to_vec()) {
            shard.approx_bytes = shard
                .approx_bytes
                .saturating_sub((key.len() + prev.len()) as u64);
        }
        shard.approx_bytes = shard.approx_bytes.saturating_add(added);
        shard.last_accessed_unix_ms = now_unix_ms();
    }

    fn evict_if_over_resident_budget(&self, active_canonical: &str) {
        while (self.resident_shards.len() > self.config.max_resident_repos
            || self.resident_bytes() > self.config.max_resident_bytes)
            && self
                .evict_coldest_repo_shard(Some(active_canonical))
                .is_some()
        {}
    }
}

fn collect_prefixed(ks: &Keyspace, prefix: &[u8]) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    for guard in ks.prefix(prefix) {
        let (k, v) = guard.into_inner().map_err(fjall_err)?;
        if let Some(stripped) = k.strip_prefix(prefix) {
            out.push((stripped.to_vec(), v.to_vec()));
        }
    }
    Ok(out)
}

fn prefix_key(prefix: &[u8], key: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(prefix.len() + key.len());
    buf.extend_from_slice(prefix);
    buf.extend_from_slice(key);
    buf
}

fn fjall_err(err: fjall::Error) -> io::Error {
    io::Error::other(format!("fjall kv store error: {err}"))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "kv_store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "kv_store_durability_tests.rs"]
mod durability_tests;

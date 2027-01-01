//! Unit tests for `server/` submodules. Originally a single 2.3K-LOC
//! `tests.rs`; split per domain so each file stays well under 1,000 LOC.
//! Each module owns whatever fixture / helper code its tests use, except
//! for the crate-wide `CacheDirEnvGuard` defined below.

use std::path::Path;

mod artifact_store_deferred;
mod cache_trim;
mod clear_handler;
mod client_env;
mod compiler_hash;
mod compiler_probe_diagnostics;
mod connection_disconnect;
mod connection_self_profile;
#[cfg(target_os = "linux")]
mod cross_target_cc;
#[cfg(target_os = "linux")]
mod cross_target_proc_macro;
#[cfg(target_os = "linux")]
mod cross_worktree_depfile;
#[cfg(target_os = "linux")]
mod cross_worktree_embedded_env;
mod deferred_cold_path;
mod depfile_dir_claim;
#[cfg(unix)]
mod depfile_edge_2091;
#[cfg(unix)]
mod depfile_followups_2103;
#[cfg(unix)]
mod depfile_hit_1992;
mod depgraph_reset_reachability;
mod depgraph_save_failure;
mod disk_maintenance;
mod embedded_bringup;
mod embedded_flush;
mod empty_system_includes;
mod env_lock_bound;
mod env_precision_1806;
mod exec_probe;
mod external_out_dir_remap;
mod fingerprint;
mod fingerprint_encoding;
mod fs_matrix;
mod ignored_input_freshness;
mod index_writer_gone;
mod input_freshness;
mod kv_cutover;
mod link_cache;
mod link_env_1806;
mod metadata_deferred;
mod miss_overhead_budget;
mod multi_context_salts;
mod multi_restart_context_key;
mod pack;
mod path_remap;
mod pch;
mod pending_cache_writes;
mod post_link_hook;
mod release_worktree_handles;
mod rsp_cache;
mod rustc_codegen_backend_key;
mod rustc_depinfo;
mod rustc_link_key;
mod server_ipc;
#[cfg(target_os = "linux")]
mod session_cold_skip_origin;
mod session_errors;
mod session_staged_attribution;
mod shutdown_dirty_state;
mod staged_compiler_sets;
pub(crate) mod staged_env;
mod stop_persistence;
mod store_mode;
mod system_includes_deferred;
mod watch_registration_rollback;
mod watcher_lifecycle;
mod wrapperless_rustc_rebuild;
mod write_cached;
mod write_cached_mode;
mod write_seal;

/// Bind a daemon server on a fresh endpoint, rooted at a cache directory
/// under `cache_root` that no other test can reach.
///
/// Prefer this over [`super::DaemonServer::bind`] in tests. `bind` resolves
/// its cache directory from the process-global `ZCCACHE_CACHE_DIR`, so a test
/// that calls it without holding [`CacheDirEnvGuard`]'s lock reads whatever
/// root a *concurrently running* guarded test has installed. Two daemons then
/// share one cache root and the loser fails to acquire it — surfacing as
/// `bind(..).unwrap()` panicking with an `Endpoint` error rather than as any
/// assertion in the test that happened to lose (issues #1254, #1261).
pub(super) fn bind_isolated_server(cache_root: &Path) -> super::DaemonServer {
    bind_isolated_server_at(&crate::ipc::unique_test_endpoint(), cache_root)
}

/// As [`bind_isolated_server`], for tests that need the endpoint themselves
/// (to connect a client) and so must mint it before binding.
pub(super) fn bind_isolated_server_at(endpoint: &str, cache_root: &Path) -> super::DaemonServer {
    let cache_dir: crate::core::NormalizedPath = cache_root.join("zccache-cache").into();
    super::DaemonServer::bind_with_cache_dir(endpoint, &cache_dir)
        .expect("bind daemon on an isolated cache root")
}

/// RAII guard that overrides `ZCCACHE_CACHE_DIR` for the duration of a
/// single test, restoring the previous value on drop. This is the one owner
/// for process-global cache-dir test mutations across the daemon crate. It
/// also clears the daemon namespace while installed and restores it on drop,
/// so a fixture cannot inherit another test's daemon identity.
pub(crate) struct CacheDirEnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous_cache_dir: Option<std::ffi::OsString>,
    previous_namespace: Option<std::ffi::OsString>,
}

static CACHE_DIR_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Budget for one wait on [`CACHE_DIR_ENV_LOCK`] (#2098).
///
/// A waiter can only be queued behind the tests of its own binary. The whole
/// daemon-core lib binary, about 1,150 tests, takes 145 s on Linux CI and 201 s
/// on Windows CI, so 20 minutes is six times the worst case of waiting for the
/// entire binary. It also outlasts one holder running two fixture compiles to
/// their 5 minute limit, so such a compile reports itself first, and it is
/// under the 45 minute Test job limit, so this message appears before CI kills
/// the job. A false timeout is worse than a slow failure.
const CACHE_DIR_ENV_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// Acquires `lock` within `bound`, panicking with the wait's name on expiry.
///
/// `blocking_sync::Mutex::lock_for` does not fit: expiry aborts the process,
/// losing every sibling result in a shared `cargo test` binary, and its holder
/// watchdog aborts on holds that span a whole test. Poison is recovered, since
/// the guarded value is `()` and one failed test must not fail its neighbours.
fn lock_env_within(
    lock: &std::sync::Mutex<()>,
    bound: std::time::Duration,
) -> std::sync::MutexGuard<'_, ()> {
    let started = std::time::Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return guard,
            Err(std::sync::TryLockError::Poisoned(error)) => return error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let remaining = bound.saturating_sub(started.elapsed());
        assert!(
            !remaining.is_zero(),
            "timed out after {bound:?} waiting for the test env lock \
             (CacheDirEnvGuard); another test is holding it, likely wedged"
        );
        std::thread::sleep(std::time::Duration::from_millis(1).min(remaining));
    }
}

impl CacheDirEnvGuard {
    /// Serializes tests that read or mutate daemon process environment without
    /// changing any variables itself. Tests with explicit cache roots use
    /// this when they must remain immune to concurrent staged-policy changes.
    pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
        lock_env_within(&CACHE_DIR_ENV_LOCK, CACHE_DIR_ENV_LOCK_WAIT)
    }

    pub(crate) fn set(path: &Path) -> Self {
        let lock = Self::lock();
        Self::set_with_lock(path, lock)
    }

    /// Attempts to override the cache directory without waiting for another
    /// test that owns the process-global environment. Used by regression tests
    /// to prove their fixture shares this guard rather than a private lock.
    pub(crate) fn try_set(path: &Path) -> Option<Self> {
        let lock = match CACHE_DIR_ENV_LOCK.try_lock() {
            Ok(lock) => lock,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(Self::set_with_lock(path, lock))
    }

    fn set_with_lock(path: &Path, lock: std::sync::MutexGuard<'static, ()>) -> Self {
        let previous_cache_dir = zccache_core::config::EnvKey::ZccacheCacheDir.get_os();
        let previous_namespace = zccache_core::config::EnvKey::ZccacheDaemonNamespace.get_os();
        zccache_core::config::EnvKey::ZccacheCacheDir.set_var(path);
        zccache_core::config::EnvKey::ZccacheDaemonNamespace.remove_var();
        Self {
            _lock: lock,
            previous_cache_dir,
            previous_namespace,
        }
    }

    pub(super) fn set_with_namespace(path: &Path, namespace: &str) -> Self {
        let lock = Self::lock();
        let previous_cache_dir = zccache_core::config::EnvKey::ZccacheCacheDir.get_os();
        let previous_namespace = zccache_core::config::EnvKey::ZccacheDaemonNamespace.get_os();
        zccache_core::config::EnvKey::ZccacheCacheDir.set_var(path);
        zccache_core::config::EnvKey::ZccacheDaemonNamespace.set_var(namespace);
        Self {
            _lock: lock,
            previous_cache_dir,
            previous_namespace,
        }
    }
}

impl Drop for CacheDirEnvGuard {
    fn drop(&mut self) {
        match &self.previous_cache_dir {
            Some(previous) => zccache_core::config::EnvKey::ZccacheCacheDir.set_var(previous),
            None => zccache_core::config::EnvKey::ZccacheCacheDir.remove_var(),
        }
        match &self.previous_namespace {
            Some(previous) => {
                zccache_core::config::EnvKey::ZccacheDaemonNamespace.set_var(previous);
            }
            None => zccache_core::config::EnvKey::ZccacheDaemonNamespace.remove_var(),
        }
    }
}

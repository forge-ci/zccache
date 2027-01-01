//! Shared daemon-management utilities used by both the download client and
//! the download daemon binary (lock-file helpers, default endpoint, etc.).

use zccache_core::NormalizedPath;

/// Return the default IPC endpoint for the download daemon.
pub fn default_endpoint() -> String {
    // The daemon state directory includes the cache protocol version and
    // namespace for both the default root and an explicit cache override.
    // Deriving IPC identity from it prevents a freshly upgraded client from
    // connecting to an older download daemon before it can self-deploy the
    // matching multicall executable.
    endpoint_for_cache_dir(zccache_core::config::daemon_state_dir().as_path())
}

fn endpoint_for_cache_dir(cache_dir: &std::path::Path) -> String {
    let suffix = zccache_core::stable_path_id(cache_dir);
    let mut file_path = NormalizedPath::new(cache_dir)
        .join("download-daemon.sock")
        .to_string_lossy()
        .into_owned();
    // The daemon cannot bind a longer Unix socket path (#2460).
    if file_path.len() > zccache_core::PORTABLE_SOCKET_PATH_MAX {
        file_path = format!("/tmp/zccache-{suffix}-download.sock");
    }
    select_endpoint(file_path, format!("zccache-download-{suffix}"))
}

/// Apply the download daemon's frozen product endpoint spelling policy.
///
/// The Unix file path and Windows pipe leaf are deliberately selected here,
/// beside the protocol that persists and consumes them. kernal-api supplies
/// only the canonical compile-target predicate; it does not choose product
/// endpoint names or add the Windows pipe prefix on zccache's behalf.
fn select_endpoint(file_path: String, pipe_name: String) -> String {
    if kernal_api::platform::host::target_is_windows() {
        format!(r"\\.\pipe\{pipe_name}")
    } else {
        file_path
    }
}

/// Path to the default endpoint's daemon PID lock file.
pub fn lock_file_path() -> NormalizedPath {
    lock_file_path_for(&default_endpoint())
}

/// Path to the PID lock file of the daemon serving `endpoint` (#2090). The
/// default endpoint keeps the historical name. A shared name let a custom-endpoint
/// daemon overwrite, and on exit delete, the default daemon's record.
pub fn lock_file_path_for(endpoint: &str) -> NormalizedPath {
    let name = if endpoint == default_endpoint() {
        "download-daemon.lock".to_owned()
    } else {
        let scope = zccache_core::stable_path_id(std::path::Path::new(endpoint));
        format!("download-daemon-{scope}.lock")
    };
    zccache_core::config::daemon_state_dir().join(name)
}

/// Write the default endpoint's daemon PID to its lock file.
pub fn write_lock_file(pid: u32) -> Result<(), std::io::Error> {
    write_lock_file_for(&default_endpoint(), pid)
}

/// Endpoint-scoped counterpart of [`write_lock_file`] (#2090).
pub fn write_lock_file_for(endpoint: &str, pid: u32) -> Result<(), std::io::Error> {
    let path = lock_file_path_for(endpoint);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, pid.to_string())
}

/// Remove the default endpoint's lock file (best-effort).
pub fn remove_lock_file() {
    remove_lock_file_for(&default_endpoint());
}

/// Endpoint-scoped counterpart of [`remove_lock_file`] (#2090).
pub fn remove_lock_file_for(endpoint: &str) {
    let _ = std::fs::remove_file(lock_file_path_for(endpoint));
}

/// Read the PID in the default endpoint's lock file, if present and valid.
pub fn read_lock_file_pid() -> Option<u32> {
    read_lock_file_pid_for(&default_endpoint())
}

/// Endpoint-scoped counterpart of [`read_lock_file_pid`] (#2090).
pub fn read_lock_file_pid_for(endpoint: &str) -> Option<u32> {
    std::fs::read_to_string(lock_file_path_for(endpoint))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::{Mutex, MutexGuard};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set_cache_dir(value: &std::path::Path) -> Self {
            let lock = ENV_LOCK.lock().unwrap();
            let previous = zccache_core::config::EnvKey::ZccacheCacheDir.get_os();
            zccache_core::config::EnvKey::ZccacheCacheDir.set_var(value);
            Self {
                _lock: lock,
                previous,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => zccache_core::config::EnvKey::ZccacheCacheDir.set_var(value),
                None => zccache_core::config::EnvKey::ZccacheCacheDir.remove_var(),
            }
        }
    }

    #[test]
    fn cache_dir_override_moves_download_endpoint_and_lock_file() {
        let root = tempfile::tempdir().unwrap();
        let cache_dir = root.path().join("zc");
        let _env = EnvGuard::set_cache_dir(&cache_dir);

        // Issue #761 / #762 Phase 0: the env var pins the *top-level* root;
        // every state file (including this lock file) lives under
        // `<top-level>/v<VERSION>/`.
        let versioned = cache_dir.join(zccache_core::config::versioned_subdir());

        let endpoint = default_endpoint();
        let suffix = zccache_core::stable_path_id(&versioned);
        let direct = versioned
            .join("download-daemon.sock")
            .to_string_lossy()
            .into_owned();
        let file_path = if direct.len() <= zccache_core::PORTABLE_SOCKET_PATH_MAX {
            direct
        } else {
            format!("/tmp/zccache-{suffix}-download.sock")
        };
        let expected = select_endpoint(file_path, format!("zccache-download-{suffix}"));
        assert_eq!(endpoint, expected);

        assert_eq!(lock_file_path(), versioned.join("download-daemon.lock"));
    }

    #[test]
    fn different_version_roots_have_different_download_endpoints() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join("v1.0.0");
        let new = root.path().join("v2.0.0");

        assert_ne!(endpoint_for_cache_dir(&old), endpoint_for_cache_dir(&new));
    }

    /// A Unix socket path is limited to about 100 bytes, and runner cache roots
    /// are longer than that (#2460).
    #[test]
    fn an_overlong_cache_root_still_gets_a_short_endpoint_of_its_own() {
        if kernal_api::platform::host::target_is_windows() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let first = endpoint_for_cache_dir(&root.path().join("a".repeat(120)));
        let second = endpoint_for_cache_dir(&root.path().join("b".repeat(120)));

        assert!(first.len() <= 100, "cannot bind {first}");
        assert_ne!(first, second);
    }

    #[test]
    fn endpoint_selection_preserves_the_platform_crate_spelling_contract() {
        let selected = select_endpoint(
            "/tmp/zccache-download.sock".to_owned(),
            "zccache-download-hash".to_owned(),
        );
        if kernal_api::platform::host::target_is_windows() {
            assert_eq!(selected, r"\\.\pipe\zccache-download-hash");
        } else {
            assert_eq!(selected, "/tmp/zccache-download.sock");
        }
    }
}

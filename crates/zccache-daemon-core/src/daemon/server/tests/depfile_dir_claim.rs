//! A live daemon's depfile directory survives the stale-directory sweep (#2510).

use super::super::*;

fn test_state(cache_dir: &crate::core::NormalizedPath) -> Arc<SharedState> {
    let endpoint = crate::ipc::unique_test_endpoint();
    let identity = crate::ipc::current_backend_identity(&endpoint).expect("backend identity");
    let (state, _index_writer_rx) =
        new_shared_state(&endpoint, cache_dir, None, identity, None, None).expect("shared state");
    state
}

/// The directory is made once, at daemon start, and compiles write into it
/// without recreating it. An idle week must not get it deleted under the
/// daemon that owns it.
#[tokio::test]
async fn an_idle_live_daemon_keeps_its_depfile_dir() {
    let root = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(root.path());
    let state = test_state(&cache_dir);
    let own = state.depfile_tmpdir.clone();
    let idle_since = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    let idle_since = kernal_api::platform::fs::FileTime::from_system_time(idle_since);
    kernal_api::platform::fs::set_file_mtime(own.as_path(), idle_since).unwrap();

    crate::core::config::cleanup_stale_depfile_dirs_in(
        crate::core::config::depfile_dir_from_cache_dir(&cache_dir).as_path(),
        |_| true,
    );

    std::fs::write(own.join("injected.d"), "out: in\n")
        .expect("the next compile writes its depfile here");
}

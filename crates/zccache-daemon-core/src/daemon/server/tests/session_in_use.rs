//! The reaper leaves a session alone while somebody is using it (#2510).

use super::*;

/// A client that is still running has not finished its session, however long
/// it has gone without a request.
#[tokio::test]
async fn an_idle_session_of_a_live_client_is_not_closed() {
    let root = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(root.path());
    let endpoint = crate::ipc::unique_test_endpoint();
    let identity = crate::ipc::current_backend_identity(&endpoint).expect("backend identity");
    let (state, _index_writer_rx) =
        new_shared_state(&endpoint, &cache_dir, None, identity, None, None).expect("shared state");
    let session = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: root.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    });
    let ten_minutes_ago = std::time::Instant::now()
        .checked_sub(Duration::from_secs(600))
        .expect("host has been up for ten minutes");
    state
        .sessions
        .mutate(&session, |entry| entry.last_activity = ten_minutes_ago);

    reap_finished_sessions_with(&state, |_| true);

    assert!(state.sessions.exists(&session), "the client is still there");
}

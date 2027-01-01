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

/// The CLI's client is `session-start`, which exits at once: the owner is the
/// process that is still using the session. Both reapers of one pass see it.
#[tokio::test]
async fn an_idle_session_of_a_live_owner_survives_the_whole_reap_pass() {
    let root = tempfile::tempdir().unwrap();
    let cache_dir = crate::core::NormalizedPath::new(root.path());
    let endpoint = crate::ipc::unique_test_endpoint();
    let identity = crate::ipc::current_backend_identity(&endpoint).expect("backend identity");
    let (state, _index_writer_rx) =
        new_shared_state(&endpoint, &cache_dir, None, identity, None, None).expect("shared state");
    let (client, owner) = (999_999, std::process::id());
    let session = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: client,
        working_dir: root.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: vec![owner],
    });
    let ten_minutes_ago = std::time::Instant::now()
        .checked_sub(Duration::from_secs(600))
        .expect("host has been up for ten minutes");
    state
        .sessions
        .mutate(&session, |entry| entry.last_activity = ten_minutes_ago);

    reap_finished_sessions_with_grace(&state, |pid| pid == owner, Duration::ZERO);
    assert!(state.sessions.exists(&session), "the owner is still there");

    reap_finished_sessions_with_grace(&state, |_| false, Duration::ZERO);
    assert!(!state.sessions.exists(&session), "nobody is left");
}

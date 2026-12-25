//! #2462: a session tells new contexts from ones it found in the depgraph.

use super::super::*;
use crate::protocol::{DepgraphStart, LookupOutcomes};

/// One session that compiles `source`; returns what `SessionEnd` reports.
async fn session_outcomes(
    client: &mut crate::ipc::IpcConnection,
    compiler: &Path,
    cwd: &Path,
    source: &str,
) -> LookupOutcomes {
    client
        .send(&Request::SessionStart {
            client_pid: std::process::id(),
            working_dir: cwd.into(),
            log_file: None,
            track_stats: true,
            journal_path: None,
            profile: false,
            private_daemon: None,
        })
        .await
        .unwrap();
    let session_id = match client.recv().await.unwrap() {
        Some(Response::SessionStarted { session_id, .. }) => session_id,
        other => panic!("expected SessionStarted, got {other:?}"),
    };
    client
        .send(&Request::Compile {
            session_id: session_id.clone(),
            args: vec!["-c".into(), source.into(), "-o".into(), "unit.o".into()],
            cwd: cwd.into(),
            compiler: compiler.into(),
            env: None,
            stdin: Vec::new(),
        })
        .await
        .unwrap();
    loop {
        match client.recv().await.unwrap() {
            Some(Response::CompileResult { .. }) => break,
            Some(Response::CompileProgress { .. }) => {}
            other => panic!("expected CompileResult, got {other:?}"),
        }
    }
    client
        .send(&Request::SessionEnd { session_id })
        .await
        .unwrap();
    match client.recv().await.unwrap() {
        Some(Response::SessionEnded { stats: Some(stats) }) => stats.lookup_outcomes,
        other => panic!("expected SessionEnded stats, got {other:?}"),
    }
}

#[tokio::test]
async fn only_contexts_from_an_earlier_session_count_as_known_cold_skips() {
    let Some(compiler) = crate::test_support::find_on_path("gcc") else {
        eprintln!("skipping: gcc is not on PATH");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    // A failed compile leaves its context registered and cold.
    std::fs::write(temp.path().join("broken.c"), "int broken( {\n").unwrap();
    let endpoint = crate::ipc::unique_test_endpoint();
    let mut server = super::bind_isolated_server_at(&endpoint, temp.path());
    let shutdown = server.shutdown_handle();
    let server_task = tokio::spawn(async move { server.run(0).await.unwrap() });
    let mut client = crate::ipc::connect(&endpoint).await.unwrap();

    let first = session_outcomes(&mut client, compiler.as_ref(), temp.path(), "broken.c").await;
    assert_eq!(first.depgraph_start, DepgraphStart::Empty);
    assert_eq!(first.depgraph_cold_skip, 1);
    assert_eq!(first.depgraph_cold_skip_known, 0);

    let second = session_outcomes(&mut client, compiler.as_ref(), temp.path(), "broken.c").await;
    assert_eq!(second.depgraph_start, DepgraphStart::Populated);
    assert_eq!(second.depgraph_cold_skip, 1);
    assert_eq!(second.depgraph_cold_skip_known, 1);

    shutdown.notify_one();
    server_task.await.unwrap();
}

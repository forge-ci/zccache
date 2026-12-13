//! Per-scope stores (#2267): two daemons on one cache dir with
//! `ZCCACHE_SCOPE=A` and `ZCCACHE_SCOPE=B` must not share entries, artifact
//! directories or writer locks.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use zccache_core::config::CommandEnvExt as _;

use zccache::core::{config, NormalizedPath};
use zccache::protocol::{ExecCachePolicy, ExecOutputStreams, Request, Response};
use zccache_test_support::test_child::{Readiness, TestChild};

const READY_BOUND: Duration = Duration::from_secs(60);

fn spawn_scoped_daemon(cache_dir: &Path, scope: &str) -> (TestChild, String) {
    let endpoint = zccache::ipc::unique_test_endpoint();
    let mut command = Command::new(env!("CARGO_BIN_EXE_zccache-daemon"));
    command
        .args([
            "--foreground",
            "--endpoint",
            &endpoint,
            "--idle-timeout",
            "0",
        ])
        .arg("--log-file")
        .arg(daemon_log(cache_dir, scope))
        .env_key(zccache_core::config::EnvKey::ZccacheCacheDir, cache_dir)
        .env_key(zccache_core::config::EnvKey::ZccacheScope, scope)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheDaemonNamespace)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheDaemonStateDir)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheSharedDir)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheColocate)
        .env_key(zccache_core::config::EnvKey::ZccacheNoUnlock, "1");
    let mut child = TestChild::spawn(command).expect("spawn scoped daemon");
    let socket = endpoint.clone();
    let readiness = child
        .wait_until(READY_BOUND, || Path::new(&socket).exists())
        .expect("poll daemon readiness");
    assert!(
        matches!(readiness, Readiness::Ready),
        "scope {scope} daemon not ready: {readiness:?}"
    );
    (child, endpoint)
}

fn daemon_log(cache_dir: &Path, scope: &str) -> std::path::PathBuf {
    cache_dir.with_file_name(format!("daemon-{scope}.log"))
}

fn exec_request(work: &Path) -> Request {
    Request::GenericToolExec {
        tool: NormalizedPath::from(Path::new(env!("CARGO_BIN_EXE_zccache-daemon"))),
        args: vec!["--version".into()],
        cwd: NormalizedPath::from(work),
        env: Vec::new(),
        input_files: Vec::new(),
        input_extra: Arc::new(Vec::new()),
        output_streams: ExecOutputStreams::default(),
        output_files: Vec::new(),
        tool_hash: None,
        cache_policy: ExecCachePolicy::Normal,
        cwd_in_key: true,
        include_scan_files: Vec::new(),
        include_dirs: Vec::new(),
        system_include_dirs: Vec::new(),
        iquote_dirs: Vec::new(),
        depfile: None,
        non_deterministic: false,
        key_args_filter: Vec::new(),
    }
}

/// Returns `(cached, key_hex)`.
async fn exec(endpoint: &str, work: &Path) -> (bool, String) {
    let mut client = zccache::ipc::connect(endpoint).await.expect("connect");
    client.send(&exec_request(work)).await.expect("send");
    let response = client.recv::<Response>().await;
    let Ok(response) = response else {
        let logs: Vec<String> = ["A", "B"]
            .iter()
            .map(|scope| {
                let path = daemon_log(&work.with_file_name("cache"), scope);
                std::fs::read_to_string(&path).unwrap_or_default()
            })
            .collect();
        panic!("daemon at {endpoint} dropped the request: {response:?}\nlogs:\n{logs:#?}");
    };
    match response {
        Some(Response::GenericToolExecResult {
            exit_code,
            cached,
            cache_key_hex,
            ..
        }) => {
            assert_eq!(exit_code, 0, "fixture tool must succeed");
            (cached, cache_key_hex)
        }
        other => panic!("unexpected response: {other:?}"),
    }
}

fn scope_root(cache_dir: &Path, scope: &str) -> NormalizedPath {
    config::effective_cache_root_from_top_level(&NormalizedPath::from(cache_dir))
        .join("scopes")
        .join(scope)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_daemons_do_not_share_entries_dirs_or_writer_locks() {
    zccache::test_support::test_timeout(async {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache");
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        let (daemon_a, endpoint_a) = spawn_scoped_daemon(&cache_dir, "A");
        let (cold_a, key_a) = exec(&endpoint_a, &work).await;
        assert!(!cold_a, "first scope-A run is a miss");
        let (warm_a, warm_key_a) = exec(&endpoint_a, &work).await;
        assert!(warm_a, "second scope-A run hits scope A's entry");
        assert_eq!(key_a, warm_key_a);

        let (daemon_b, endpoint_b) = spawn_scoped_daemon(&cache_dir, "B");
        let (cold_b, key_b) = exec(&endpoint_b, &work).await;
        assert!(!cold_b, "scope B must miss on scope A's entry");
        assert_ne!(key_a, key_b, "the scope id is mixed into the key");

        let root_a = scope_root(&cache_dir, "A");
        let root_b = scope_root(&cache_dir, "B");
        // Daemon state (and artifacts) nest under the scope-derived namespace.
        let artifacts_a =
            config::daemon_state_dir_from_cache_dir_with_namespace(&root_a, Some("A".into()))
                .join("artifacts");
        let artifacts_b =
            config::daemon_state_dir_from_cache_dir_with_namespace(&root_b, Some("B".into()))
                .join("artifacts");
        let tree = |root: &Path| -> Vec<String> {
            let mut out = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let path = entry.path();
                    out.push(path.display().to_string());
                    if path.is_dir() && out.len() < 200 {
                        stack.push(path);
                    }
                }
            }
            out
        };
        assert!(
            artifacts_a.as_path().is_dir(),
            "{} missing; tree: {:#?}",
            artifacts_a.display(),
            tree(&cache_dir)
        );
        assert!(artifacts_b.as_path().is_dir(), "{}", artifacts_b.display());
        assert!(!artifacts_a.as_path().starts_with(artifacts_b.as_path()));
        assert!(!artifacts_b.as_path().starts_with(artifacts_a.as_path()));

        let lock_a = root_a.join(".writer.lock");
        let lock_b = root_b.join(".writer.lock");
        assert!(lock_a.as_path().exists(), "{}", lock_a.display());
        assert!(lock_b.as_path().exists(), "{}", lock_b.display());
        assert_ne!(lock_a, lock_b);

        drop(daemon_a);
        drop(daemon_b);
    })
    .await;
}

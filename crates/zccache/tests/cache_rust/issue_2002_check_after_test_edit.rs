//! #2002: a normal, size-changing source edit after a warm `cargo test`
//! build must not let the next `cargo check` replay an old success.
//!
//! The reported sequence (through Soldr's embedded daemon): `cargo test` on a
//! one-test crate passed, `src/lib.rs` was replaced by a larger source calling
//! an undefined function, and `cargo check` printed a cache HIT and exit 0.
//! A wrapper-less control produced E0425 and exit 101.
//!
//! This drives the same rustc invocations Cargo issues (lib build, `--test`
//! build, check) against an isolated daemon, edits the source immediately
//! with no wait for the watcher to deliver the change, and compares the
//! wrapped check's status and diagnostic with a direct rustc control. After
//! the source is restored, an unchanged check must hit again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::path::Path;
use std::time::Duration;
use zccache::core::wait::{BoundedCommand, CommandSpec, ProcessOutput};
use zccache::daemon::DaemonServer;
use zccache::protocol::{Request, Response};

#[cfg(unix)]
type ClientConn = zccache::ipc::IpcConnection;
#[cfg(windows)]
type ClientConn = zccache::ipc::IpcClientConnection;

const PASSING: &str = "#[test] fn ok() {}\n";
const BROKEN: &str = "pub fn broken() { missing_agent_fixture_symbol(); }\n";

struct Outcome {
    exit_code: i32,
    cached: bool,
    stderr: String,
}

async fn start_session(client: &mut ClientConn, cwd: &Path) -> String {
    client
        .send(&Request::SessionStart {
            client_pid: std::process::id(),
            working_dir: cwd.to_string_lossy().into_owned().into(),
            log_file: None,
            track_stats: false,
            journal_path: None,
            profile: false,
            private_daemon: None,
        })
        .await
        .unwrap();
    match client.recv().await.unwrap() {
        Some(Response::SessionStarted { session_id, .. }) => session_id,
        other => panic!("expected SessionStarted, got: {other:?}"),
    }
}

async fn compile(
    client: &mut ClientConn,
    session_id: &str,
    rustc: &str,
    args: &[String],
    cwd: &Path,
) -> Outcome {
    client
        .send(&Request::Compile {
            session_id: session_id.to_string(),
            args: args.to_vec(),
            cwd: cwd.to_string_lossy().into_owned().into(),
            compiler: rustc.to_string().into(),
            env: None,
            stdin: Vec::new(),
        })
        .await
        .unwrap();
    loop {
        match client.recv().await.unwrap() {
            Some(Response::CompileProgress { .. }) => continue,
            Some(Response::CompileResult {
                exit_code,
                cached,
                stderr,
                ..
            }) => {
                break Outcome {
                    exit_code,
                    cached,
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                }
            }
            Some(Response::Error { message }) => panic!("compile error: {message}"),
            other => panic!("expected CompileResult, got: {other:?}"),
        }
    }
}

/// rustc arguments for one Cargo unit of the fixture crate.
fn unit_args(src: &Path, out_dir: &Path, unit: &str, emit: &str, test: bool) -> Vec<String> {
    let mut args = vec![
        "--edition".to_string(),
        "2021".to_string(),
        "--crate-name".to_string(),
        "agent_mutation_repro".to_string(),
    ];
    if test {
        args.push("--test".to_string());
    } else {
        args.extend(["--crate-type".to_string(), "lib".to_string()]);
    }
    args.extend([
        format!("--emit={emit}"),
        "-C".to_string(),
        "embed-bitcode=no".to_string(),
        "-C".to_string(),
        format!("metadata={unit}"),
        "-C".to_string(),
        format!("extra-filename=-{unit}"),
        "--out-dir".to_string(),
        out_dir.to_string_lossy().into_owned(),
        src.to_string_lossy().into_owned(),
    ]);
    args
}

/// Run the independent compiler on the blocking lane, with owned inputs and
/// a bounded child lifetime as well as a bounded task join.
async fn control_compile(rustc: &Path, cwd: &Path, args: Vec<String>) -> ProcessOutput {
    // These paths must outlive this async frame if the observation expires.
    let compiler = rustc.to_path_buf();
    let cwd = cwd.to_path_buf();
    let mut task = kernal_api::async_engine::launch_blocking(move || {
        // Only this independent control bypasses caching, including when
        // PATH resolves a managed compiler shim. The daemon stays enabled.
        CommandSpec::new(compiler)
            .env("SOLDR_RUSTC_WRAPPER", "none")
            .env("ZCCACHE_DISABLE", "1")
            .args(args)
            .current_dir(cwd)
            .output_for(Duration::from_secs(30))
    });
    task.join_within(Duration::from_secs(35))
        .await
        .expect("control worker deadline")
        .expect("control worker")
        .expect("control rustc must finish within its deadline")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn size_changing_edit_after_test_build_fails_check_like_control() {
    let rustc = zccache::test_support::find_rustc()
        .expect("isolated correctness regression requires the managed Rust compiler");

    zccache::test_support::test_timeout(async move {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src").join("lib.rs");
        let out_dir = tmp.path().join("deps");
        let control_dir = tmp.path().join("control");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::create_dir_all(&control_dir).unwrap();
        std::fs::write(&src, PASSING).unwrap();

        let endpoint = zccache::ipc::unique_test_endpoint();
        let cache_root = tempfile::tempdir().unwrap();
        let cache_dir: zccache::core::NormalizedPath =
            cache_root.path().join("zccache-cache").into();
        let mut server = DaemonServer::bind_with_cache_dir(&endpoint, &cache_dir).unwrap();
        let shutdown = server.shutdown_handle();
        // Task aborts on drop if an assertion or the outer deadline fails.
        // Keep the cache root inside it until the daemon future is dropped.
        let mut server_handle = kernal_api::async_engine::launch(async move {
            let _cache_root = cache_root;
            server.run(0).await.unwrap();
        });
        let mut client = zccache::ipc::connect(&endpoint).await.unwrap();
        let session = start_session(&mut client, tmp.path()).await;
        let rc = rustc.to_string_lossy().into_owned();

        let lib = unit_args(&src, &out_dir, "lib1", "dep-info,metadata,link", false);
        let test = unit_args(&src, &out_dir, "test1", "dep-info,link", true);
        let check = unit_args(&src, &out_dir, "check1", "dep-info,metadata", false);

        // Warm: `cargo test` (lib + test harness), then a passing check.
        for args in [&lib, &test, &check] {
            let r = compile(&mut client, &session, &rc, args, tmp.path()).await;
            assert_eq!(r.exit_code, 0, "warm unit must pass: {}", r.stderr);
        }
        let warm = compile(&mut client, &session, &rc, &check, tmp.path()).await;
        assert_eq!(warm.exit_code, 0);
        assert!(warm.cached, "an unchanged check must hit");

        // A normal size-changing edit, compiled at once: no wait for the
        // watcher, no timestamp games.
        std::fs::write(&src, BROKEN).unwrap();
        let broken = compile(&mut client, &session, &rc, &check, tmp.path()).await;

        let control_args = unit_args(&src, &control_dir, "check1", "dep-info,metadata", false);
        let control = control_compile(&rustc, tmp.path(), control_args).await;
        let control_exit = control.exit.raw_code();
        let control_stderr = String::from_utf8_lossy(&control.stderr);
        assert_ne!(control_exit, 0, "control must fail: {control_stderr}");
        assert!(control_stderr.contains("E0425"), "{control_stderr}");

        assert!(!broken.cached, "edited source replayed a cached result");
        assert_eq!(
            broken.exit_code, control_exit,
            "wrapped check status differs from control: {}",
            broken.stderr
        );
        assert!(
            broken.stderr.contains("E0425")
                && broken.stderr.contains("missing_agent_fixture_symbol"),
            "wrapped check lost the diagnostic: {}",
            broken.stderr
        );

        // The broken result must not poison the key either.
        let again = compile(&mut client, &session, &rc, &check, tmp.path()).await;
        assert_eq!(again.exit_code, control_exit, "{}", again.stderr);

        // Restoring the original bytes restores a valid hit.
        std::fs::write(&src, PASSING).unwrap();
        let restored = compile(&mut client, &session, &rc, &check, tmp.path()).await;
        assert_eq!(restored.exit_code, 0, "{}", restored.stderr);
        assert!(
            restored.cached,
            "restored source must hit the original entry"
        );

        shutdown.notify_one();
        server_handle
            .join_within(Duration::from_secs(10))
            .await
            .expect("daemon shutdown deadline")
            .expect("daemon task");
    })
    .await;
}

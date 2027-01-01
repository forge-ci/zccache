//! `clippy-driver` reads `clippy.toml` outside rustc's dependency graph.
//! Adding, editing or removing it must never replay an older verdict.

#![cfg(unix)]
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_used
)]

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use zccache::core::NormalizedPath;
use zccache::daemon::DaemonServer;
use zccache::protocol::{Request, Response};

struct Harness {
    client: zccache::ipc::IpcConnection,
    session_id: String,
    driver: NormalizedPath,
    args: Vec<String>,
    root: NormalizedPath,
}

struct Server {
    shutdown: Arc<kernal_api::async_engine::Notify>,
    handle: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn stop(self) {
        self.shutdown.notify_one();
        self.handle.await.unwrap();
    }
}

impl Harness {
    async fn start(
        root: &std::path::Path,
        driver: NormalizedPath,
        args: Vec<String>,
    ) -> (Self, Server) {
        let endpoint = zccache::ipc::unique_test_endpoint();
        let mut server = DaemonServer::bind(&endpoint).unwrap();
        let shutdown = server.shutdown_handle();
        let handle = tokio::spawn(async move {
            server.run(0).await.unwrap();
        });
        let mut client = zccache::ipc::connect(&endpoint).await.unwrap();
        client
            .send(&Request::SessionStart {
                client_pid: std::process::id(),
                working_dir: NormalizedPath::new(root),
                log_file: Some(NormalizedPath::new(root.join("session.log"))),
                track_stats: false,
                journal_path: None,
                profile: false,
                private_daemon: None,
            })
            .await
            .unwrap();
        let session_id = match client.recv().await.unwrap() {
            Some(Response::SessionStarted { session_id, .. }) => session_id,
            other => panic!("expected SessionStarted, got: {other:?}"),
        };
        let harness = Self {
            client,
            session_id,
            driver,
            args,
            root: NormalizedPath::new(root),
        };
        (harness, Server { shutdown, handle })
    }

    /// Compile once with an empty output directory: `(exit, cached, stderr)`.
    async fn lint(&mut self, extra_env: &[(&str, &str)]) -> (i32, bool, String) {
        let _ = std::fs::remove_file(self.root.join("libchecked.rmeta"));
        let mut env: Vec<(String, String)> = zccache_core::config::snapshot_vars().collect();
        env.retain(|(name, _)| name != "CARGO_MANIFEST_DIR" && name != "CLIPPY_CONF_DIR");
        env.push((
            "CARGO_MANIFEST_DIR".to_string(),
            self.root.join("member").display().to_string(),
        ));
        env.extend(
            extra_env
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        self.client
            .send(&Request::Compile {
                session_id: self.session_id.clone(),
                args: self.args.clone(),
                cwd: NormalizedPath::new(&self.root),
                compiler: NormalizedPath::new(&self.driver),
                env: Some(env),
                stdin: Vec::new(),
            })
            .await
            .unwrap();
        loop {
            match self.client.recv().await.unwrap() {
                Some(Response::CompileProgress { .. }) => {}
                Some(Response::CompileResult {
                    exit_code,
                    cached,
                    stderr,
                    ..
                }) => {
                    let stderr = Arc::unwrap_or_clone(stderr);
                    return (
                        exit_code,
                        cached,
                        String::from_utf8_lossy(&stderr).into_owned(),
                    );
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }
    }
}

/// A stand-in that, like clippy, reads its configuration from
/// `CLIPPY_CONF_DIR` or the manifest directory and its ancestors.
fn write_clippy_driver(path: &std::path::Path, rustc: &std::path::Path) {
    std::fs::write(
        path,
        r#"#!/bin/sh
dir="${CLIPPY_CONF_DIR:-$CARGO_MANIFEST_DIR}"
# An edit that lands while this compile runs, after it was keyed.
if [ -f "$dir/pending-edit" ]; then mv "$dir/pending-edit" "$dir/clippy.toml"; fi
while [ "$dir" != / ]; do
    for name in .clippy.toml clippy.toml; do
        if [ -f "$dir/$name" ]; then
            if grep -q deny "$dir/$name"; then echo "denied by $name" >&2; exit 1; fi
            exec "@RUSTC@" "$@"
        fi
    done
    dir=$(dirname "$dir")
done
exec "@RUSTC@" "$@"
"#
        .replace("@RUSTC@", &rustc.display().to_string()),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "integration-level: starts a real daemon and rustc"]
async fn clippy_configuration_changes_never_replay_an_old_verdict() {
    let Some(rustc) = zccache::test_support::find_rustc() else {
        eprintln!("skipping test: rustc not found");
        return;
    };

    zccache::test_support::build_test_timeout(async move {
        let tmp = tempfile::tempdir().unwrap();
        let root = NormalizedPath::new(tmp.path());
        std::fs::create_dir_all(root.join("member")).unwrap();
        std::fs::create_dir_all(root.join("conf")).unwrap();
        let _cache_env =
            super::daemon_dylint_cache_test::CacheDirEnvGuard::set(&root.join("cache"));
        let driver = root.join("clippy-driver");
        write_clippy_driver(&driver, rustc.as_ref());
        std::fs::write(root.join("member/lib.rs"), "pub fn checked() {}\n").unwrap();
        let args = vec![
            "--edition=2021".to_string(),
            "--crate-type=lib".to_string(),
            "--crate-name=checked".to_string(),
            "--emit=dep-info,metadata".to_string(),
            format!("--out-dir={}", root.display()),
            root.join("member/lib.rs").display().to_string(),
        ];

        let (mut h, server) = Harness::start(&root, driver, args).await;

        assert!(!h.lint(&[]).await.1, "cold");
        let warm = h.lint(&[]).await;
        assert!(
            warm.1,
            "identical input must hit: {warm:?}\n{}",
            std::fs::read_to_string(root.join("session.log")).unwrap_or_default()
        );

        // Added, in an ancestor of the manifest directory.
        std::fs::write(root.join("clippy.toml"), "deny\n").unwrap();
        let added = h.lint(&[]).await;
        assert_eq!((added.0, added.1), (1, false), "{}", added.2);
        assert!(added.2.contains("denied by clippy.toml"), "{}", added.2);
        // A replayed verdict is the same verdict.
        let again = h.lint(&[]).await;
        assert_eq!(again.0, 1);
        assert!(again.2.contains("denied by clippy.toml"), "{}", again.2);

        // Edited.
        std::fs::write(root.join("clippy.toml"), "allow\n").unwrap();
        let edited = h.lint(&[]).await;
        assert_eq!((edited.0, edited.1), (0, false), "{}", edited.2);
        assert!(h.lint(&[]).await.1);

        // A nearer `.clippy.toml` shadows it.
        std::fs::write(root.join("member/.clippy.toml"), "deny\n").unwrap();
        assert_eq!(h.lint(&[]).await.0, 1);
        // Removed again: the allowed verdict is still valid.
        std::fs::remove_file(root.join("member/.clippy.toml")).unwrap();
        assert_eq!(h.lint(&[]).await.0, 0);

        // `CLIPPY_CONF_DIR` redirects the search.
        std::fs::write(root.join("conf/clippy.toml"), "deny\n").unwrap();
        let conf = root.join("conf").display().to_string();
        assert_eq!(h.lint(&[("CLIPPY_CONF_DIR", &conf)]).await.0, 1);

        server.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "integration-level: starts a real daemon and clippy-driver"]
async fn adding_clippy_toml_reruns_the_real_clippy_driver() {
    let Some(rustc) = zccache::test_support::find_rustc() else {
        eprintln!("skipping test: rustc not found");
        return;
    };
    let rustc: &std::path::Path = rustc.as_ref();
    let clippy = NormalizedPath::new(rustc.with_file_name("clippy-driver"));
    if !clippy.is_file() {
        eprintln!("skipping test: clippy-driver not found");
        return;
    }

    zccache::test_support::build_test_timeout(async move {
        let tmp = tempfile::tempdir().unwrap();
        let root = NormalizedPath::new(tmp.path());
        std::fs::create_dir_all(root.join("member")).unwrap();
        let _cache_env =
            super::daemon_dylint_cache_test::CacheDirEnvGuard::set(&root.join("cache"));
        std::fs::write(
            root.join("member/lib.rs"),
            "pub fn checked(v: u8) -> u8 {\n    v\n}\n",
        )
        .unwrap();
        let args = vec![
            "--edition=2021".to_string(),
            "--crate-type=lib".to_string(),
            "--crate-name=checked".to_string(),
            "--emit=dep-info,metadata".to_string(),
            format!("--out-dir={}", root.display()),
            "-Dclippy::disallowed_names".to_string(),
            root.join("member/lib.rs").display().to_string(),
        ];
        let (mut h, server) = Harness::start(&root, clippy, args).await;

        let cold = h.lint(&[]).await;
        assert_eq!((cold.0, cold.1), (0, false), "{}", cold.2);
        assert!(h.lint(&[]).await.1, "identical input must hit");
        std::fs::write(root.join("clippy.toml"), "disallowed-names = [\"v\"]\n").unwrap();
        let added = h.lint(&[]).await;
        assert_ne!(added.0, 0, "cached={} {}", added.1, added.2);
        assert!(added.2.contains("disallowed"), "{}", added.2);
        let again = h.lint(&[]).await;
        assert_eq!((again.0, &again.2), (added.0, &added.2));

        server.stop().await;
    })
    .await;
}

/// The key was taken before the compiler ran, so a verdict reached under a
/// configuration written meanwhile must not be stored under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "integration-level: starts a real daemon and rustc"]
async fn a_config_edited_during_its_compile_is_not_cached() {
    let Some(rustc) = zccache::test_support::find_rustc() else {
        eprintln!("skipping test: rustc not found");
        return;
    };

    zccache::test_support::build_test_timeout(async move {
        let tmp = tempfile::tempdir().unwrap();
        let root = NormalizedPath::new(tmp.path());
        std::fs::create_dir_all(root.join("member")).unwrap();
        let _cache_env =
            super::daemon_dylint_cache_test::CacheDirEnvGuard::set(&root.join("cache"));
        let driver = root.join("clippy-driver");
        write_clippy_driver(&driver, rustc.as_ref());
        std::fs::write(root.join("member/lib.rs"), "pub fn checked() {}\n").unwrap();
        let args = vec![
            "--edition=2021".to_string(),
            "--crate-type=lib".to_string(),
            "--crate-name=checked".to_string(),
            "--emit=dep-info,metadata".to_string(),
            format!("--out-dir={}", root.display()),
            root.join("member/lib.rs").display().to_string(),
        ];
        let (mut h, server) = Harness::start(&root, driver, args).await;
        let conf = root.join("member/clippy.toml");
        let pending = root.join("member/pending-edit");

        // Keyed as allowed, judged as denied, then reverted.
        for (before, during, first, then) in
            [("allow 1", "deny 1", 1, 0), ("deny 2", "allow 2", 0, 1)]
        {
            std::fs::write(&conf, before).unwrap();
            std::fs::write(&pending, during).unwrap();
            assert_eq!(h.lint(&[]).await.0, first, "{during}");
            std::fs::write(&conf, before).unwrap();
            let reverted = h.lint(&[]).await;
            assert_eq!((reverted.0, reverted.1), (then, false), "{}", reverted.2);
        }

        server.stop().await;
    })
    .await;
}

/// soldr's Dylint driver runs Clippy in the same compile when
/// `DYLINT_SOLDR_CLIPPY=1`, and only then reads its configuration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "integration-level: starts a real daemon and rustc"]
async fn a_dylint_driver_follows_clippy_configuration_only_while_it_runs_clippy() {
    let Some(rustc) = zccache::test_support::find_rustc() else {
        eprintln!("skipping test: rustc not found");
        return;
    };

    zccache::test_support::build_test_timeout(async move {
        let tmp = tempfile::tempdir().unwrap();
        let root = NormalizedPath::new(tmp.path());
        std::fs::create_dir_all(root.join("member")).unwrap();
        std::fs::create_dir_all(root.join("conf")).unwrap();
        let _cache_env =
            super::daemon_dylint_cache_test::CacheDirEnvGuard::set(&root.join("cache"));
        let clippy = root.join("clippy-half");
        write_clippy_driver(&clippy, rustc.as_ref());
        let driver = root.join("dylint-driver");
        write_combined_driver(&driver, &clippy);
        let library = root.join("libworkspace_lint.so");
        std::fs::write(&library, b"lint-library").unwrap();
        std::fs::write(root.join("member/lib.rs"), "pub fn checked() {}\n").unwrap();
        let args = vec![
            rustc.display().to_string(),
            "--edition=2021".to_string(),
            "--crate-type=lib".to_string(),
            "--crate-name=checked".to_string(),
            "--emit=dep-info,metadata".to_string(),
            format!("--out-dir={}", root.display()),
            root.join("member/lib.rs").display().to_string(),
        ];
        let libraries = serde_json::to_string(&[library.display().to_string()]).unwrap();
        let conf_dir = root.join("conf").display().to_string();
        let plain = [("DYLINT_LIBS", libraries.as_str())];
        let on = [plain[0], ("DYLINT_SOLDR_CLIPPY", "1")];
        let redirected = [on[0], on[1], ("CLIPPY_CONF_DIR", conf_dir.as_str())];
        let (mut h, server) = Harness::start(&root, driver, args).await;
        let config = root.join("clippy.toml");

        assert!(!h.lint(&plain).await.1, "cold without Clippy");
        assert!(h.lint(&plain).await.1, "warm without Clippy");
        assert!(!h.lint(&on).await.1, "cold with Clippy");
        assert!(h.lint(&on).await.1, "warm with Clippy");
        std::fs::write(root.join("unrelated.toml"), "deny\n").unwrap();
        assert!(h.lint(&on).await.1, "an unrelated file changes nothing");

        // Added.
        std::fs::write(&config, "deny\n").unwrap();
        let added = h.lint(&on).await;
        assert_eq!((added.0, added.1), (1, false), "{}", added.2);
        assert!(added.2.contains("denied by clippy.toml"), "{}", added.2);
        assert!(h.lint(&plain).await.1, "Clippy is off: still a hit");

        // Edited.
        std::fs::write(&config, "allow\n").unwrap();
        let edited = h.lint(&on).await;
        assert_eq!((edited.0, edited.1), (0, false), "{}", edited.2);
        assert!(h.lint(&on).await.1);

        // Removed: must not replay a verdict of either configuration.
        std::fs::write(&config, "deny\n").unwrap();
        assert_eq!(h.lint(&on).await.0, 1);
        std::fs::remove_file(&config).unwrap();
        assert_eq!(h.lint(&on).await.0, 0);

        // Redirected, before and after the file appears there.
        assert_eq!(h.lint(&redirected).await.0, 0);
        std::fs::write(root.join("conf/clippy.toml"), "deny\n").unwrap();
        assert_eq!(h.lint(&redirected).await.0, 1);
        assert_eq!(h.lint(&on).await.0, 0);

        // Keyed as allowed, judged as denied, then reverted.
        let member = root.join("member/clippy.toml");
        std::fs::write(&member, "allow 1").unwrap();
        std::fs::write(root.join("member/pending-edit"), "deny 1").unwrap();
        assert_eq!(h.lint(&on).await.0, 1);
        std::fs::write(&member, "allow 1").unwrap();
        let reverted = h.lint(&on).await;
        assert_eq!((reverted.0, reverted.1), (0, false), "{}", reverted.2);

        server.stop().await;
    })
    .await;
}

/// Dylint passes the inner rustc first; `clippy` is the half that reads
/// `clippy.toml`.
fn write_combined_driver(path: &std::path::Path, clippy: &std::path::Path) {
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\nif [ \"$DYLINT_SOLDR_CLIPPY\" = 1 ]; then shift; exec \"{}\" \"$@\"; fi\nexec \"$@\"\n",
            clippy.display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

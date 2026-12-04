#![allow(
    clippy::disallowed_methods,
    reason = "#2027: test fixtures spawn helper processes, not compilers"
)]

use super::*;

#[cfg(target_os = "linux")]
struct ChildKillGuard(Option<std::process::Child>);

#[cfg(target_os = "linux")]
impl ChildKillGuard {
    fn child_mut(&mut self) -> &mut std::process::Child {
        self.0.as_mut().expect("child guard still armed")
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

/// Regression proof for forge-ci/zccache#2268:
///
/// Installing a `Command::pre_exec` hook forces Rust's `std::process::Command`
/// off `posix_spawn` onto `fork()` + `exec()`, which invokes glibc's
/// `__run_prefork_handlers` lock on every spawn. This test installs a
/// `pthread_atfork` prepare hook in an isolated subprocess, proves that a raw
/// `kill_when_owner_dies(true)` spawn triggers it (control), and proves that
/// every daemon compiler session path (`Normal`, `Low`, `High`, piped `stdin`,
/// and streaming, with `cwd` and `env`) triggers it ZERO times.
#[cfg(target_os = "linux")]
#[test]
fn compiler_spawns_do_not_invoke_atfork_handlers_on_linux() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SUBPROCESS_ENV: &str = "ZCCACHE_ATFORK_TEST_SUBPROCESS";
    static ATFORK_PREPARE_COUNT: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn record_prefork() {
        ATFORK_PREPARE_COUNT.fetch_add(1, Ordering::SeqCst);
    }

    extern "C" {
        fn pthread_atfork(
            prepare: Option<extern "C" fn()>,
            parent: Option<extern "C" fn()>,
            child: Option<extern "C" fn()>,
        ) -> std::ffi::c_int;
    }

    if std::env::var_os(SUBPROCESS_ENV).is_some() {
        // SAFETY: `record_prefork` performs only a single lock-free atomic add.
        let registered = unsafe { pthread_atfork(Some(record_prefork), None, None) };
        assert_eq!(registered, 0, "pthread_atfork registration must succeed");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("atfork test runtime");

        runtime.block_on(async {
            // Control proof: a raw pre_exec owner-death spawn MUST trigger
            // pthread_atfork (proving our detector catches fork() regressions).
            ATFORK_PREPARE_COUNT.store(0, Ordering::SeqCst);
            let control = kernal_api::SpawnSpec::new("/bin/sh")
                .args(["-c", "exit 0"])
                .kill_when_owner_dies(true)
                .spawn_session(Default::default())
                .await
                .expect("control pre_exec session spawns");
            assert!(control.wait().await.expect("control wait").is_success());
            let control_forks = ATFORK_PREPARE_COUNT.load(Ordering::SeqCst);
            assert!(
                control_forks > 0,
                "control pre_exec spawn must invoke pthread_atfork prepare handlers (got {control_forks})"
            );

            // Warm the persistent Linux owner-death reaper once before measuring.
            assert!(
                crate::platform::process::owner_death::ensure_reaper_ready(),
                "Linux owner-death reaper must start"
            );
            let reaper_pid = crate::platform::process::owner_death::reaper_pid()
                .expect("reaper PID must be recorded");

            // Reset counter and exercise every daemon compiler launch mode.
            ATFORK_PREPARE_COUNT.store(0, Ordering::SeqCst);
            let workdir = tempfile::tempdir().expect("atfork workdir");
            let policy = crate::daemon::process::ProcessLiveness::configured();

            for priority in [
                CompilePriority::Normal,
                CompilePriority::Low,
                CompilePriority::High,
            ] {
                let spec = kernal_api::SpawnSpec::new("/bin/sh")
                    .args(["-c", "printf '%s' \"$ZCCACHE_ATFORK_MARKER\""])
                    .current_dir(workdir.path())
                    .env("ZCCACHE_ATFORK_MARKER", "ok");
                let (output, _) = async_builder_output_with_priority_decision(
                    spec,
                    priority,
                    format!("atfork-{priority:?}"),
                    policy,
                )
                .await;
                let output = output.expect("compiler spawn must succeed");
                assert!(output.status.success());
                assert_eq!(output.stdout, b"ok");
            }

            // Piped stdin launch.
            let stdin_spec = kernal_api::SpawnSpec::new("/bin/sh")
                .args(["-c", "cat"])
                .current_dir(workdir.path())
                .env("ZCCACHE_ATFORK_MARKER", "stdin");
            let stdin_output = async_builder_output_with_priority_stdin(
                stdin_spec,
                CompilePriority::Low,
                Some(b"hello-posix-spawn"),
                None,
                "atfork-stdin".to_owned(),
                policy,
            )
            .await
            .expect("stdin spawn must succeed");
            assert!(stdin_output.status.success());
            assert_eq!(stdin_output.stdout, b"hello-posix-spawn");

            // Streaming launch.
            let (tx, mut rx) = kernal_api::async_engine::channel(8);
            let stream_spec = kernal_api::SpawnSpec::new("/bin/sh")
                .args(["-c", "printf streamed"])
                .current_dir(workdir.path());
            let (stream_output, _) = async_builder_output_streaming_with_priority_decision(
                stream_spec,
                CompilePriority::Low,
                tx,
                "atfork-stream".to_owned(),
                policy,
            )
            .await;
            assert!(stream_output.expect("streaming spawn").status.success());
            let mut streamed = Vec::new();
            while let Ok(chunk) = rx.recv_within(std::time::Duration::from_secs(5)).await {
                if let crate::daemon::compile_output::RawOutputChunk::Stdout(bytes) = chunk {
                    streamed.extend(bytes);
                }
            }
            assert_eq!(streamed, b"streamed");

            let compiler_forks = ATFORK_PREPARE_COUNT.load(Ordering::SeqCst);
            assert_eq!(
                compiler_forks, 0,
                "Linux daemon compiler spawns must use posix_spawn and never invoke fork()/pthread_atfork (got {compiler_forks})"
            );
            assert_eq!(
                crate::platform::process::owner_death::reaper_pid(),
                Some(reaper_pid),
                "a single persistent reaper must be reused across all spawns"
            );
        });
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "daemon::process::owner_death_tests::compiler_spawns_do_not_invoke_atfork_handlers_on_linux",
            "--exact",
            "--nocapture",
        ])
        .env(SUBPROCESS_ENV, "1")
        .output()
        .expect("run atfork subprocess");
    assert!(
        output.status.success(),
        "atfork subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Verify that when the daemon dies via SIGKILL, the Linux external reaper
/// terminates the entire spawned process group — including a child that traps
/// SIGTERM and a grandchild it spawned.
#[cfg(target_os = "linux")]
#[test]
fn daemon_owned_child_process_group_dies_when_helper_owner_is_killed() {
    const HELPER_ENV: &str = "ZCCACHE_PGROUP_OWNER_DEATH_HELPER";
    const PID_FILE_ENV: &str = "ZCCACHE_PGROUP_OWNER_DEATH_PID_FILE";

    if std::env::var_os(HELPER_ENV).is_some() {
        let pid_file = std::env::var_os(PID_FILE_ENV).expect("PID file path");
        let builder = kernal_api::SpawnSpec::new("/bin/sh").args([
            "-c",
            "trap '' TERM; sleep 30 & gc=$!; printf '%s %s\\n' \"$$\" \"$gc\"; wait",
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("owner-death helper runtime");
        // Stream stdout so the helper writes the PID file only after
        // `process_session` has registered the child with the external reaper.
        let (tx, mut rx) = kernal_api::async_engine::channel(8);
        let result = runtime.block_on(async {
            let publish = async move {
                let mut buf = Vec::new();
                while let Ok(chunk) = rx.recv_within(std::time::Duration::from_secs(30)).await {
                    if let crate::daemon::compile_output::RawOutputChunk::Stdout(bytes) = chunk {
                        buf.extend(bytes);
                        if buf.contains(&b'\n') {
                            std::fs::write(&pid_file, &buf).expect("publish PIDs");
                            break;
                        }
                    }
                }
            };
            let run = async_builder_output_streaming_with_priority_decision(
                builder,
                CompilePriority::Normal,
                tx,
                "pgroup-owner-death".to_owned(),
                crate::daemon::process::ProcessLiveness::configured(),
            );
            tokio::join!(run, publish).0
        });
        panic!("process-group owner-death child returned before owner death: {result:?}");
    }

    let temp = tempfile::tempdir().expect("pgroup owner-death tempdir");
    let pid_file = temp.path().join("pids");
    let owner = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "daemon::process::owner_death_tests::daemon_owned_child_process_group_dies_when_helper_owner_is_killed",
            "--exact",
            "--nocapture",
        ])
        .env(HELPER_ENV, "1")
        .env(PID_FILE_ENV, &pid_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn owner-death helper");
    let mut owner = ChildKillGuard(Some(owner));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (child_pid, grandchild_pid) = loop {
        if let Ok(contents) = std::fs::read_to_string(&pid_file) {
            let parts: Vec<u32> = contents
                .split_whitespace()
                .filter_map(|value| value.parse::<u32>().ok())
                .collect();
            if parts.len() == 2 {
                break (parts[0], parts[1]);
            }
        }
        if let Ok(Some(status)) = owner.child_mut().try_wait() {
            panic!("owner helper exited before publishing PIDs: {status}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "owner helper did not publish child and grandchild PIDs"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    use crate::platform::process::inspect::is_alive;
    assert!(is_alive(child_pid), "child {child_pid} must be alive");
    assert!(
        is_alive(grandchild_pid),
        "grandchild {grandchild_pid} must be alive"
    );

    owner.kill_and_wait();

    let kill_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while (is_alive(child_pid) || is_alive(grandchild_pid))
        && std::time::Instant::now() < kill_deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let child_survived = is_alive(child_pid);
    let grandchild_survived = is_alive(grandchild_pid);
    if child_survived {
        crate::platform::process::terminate::force(child_pid);
    }
    if grandchild_survived {
        crate::platform::process::terminate::force(grandchild_pid);
    }
    assert!(
        !child_survived,
        "SIGTERM-trapping child {child_pid} survived owner SIGKILL"
    );
    assert!(
        !grandchild_survived,
        "grandchild {grandchild_pid} survived owner SIGKILL"
    );
}

/// If the external Linux reaper process itself is killed externally, the
/// daemon detects the broken pipe, starts a fresh reaper, and owner-death
/// protection continues to work for subsequent spawns.
#[cfg(target_os = "linux")]
#[test]
fn linux_owner_death_reaper_recovers_after_reaper_death() {
    const HELPER_ENV: &str = "ZCCACHE_REAPER_RECOVERY_HELPER";
    const PID_FILE_ENV: &str = "ZCCACHE_REAPER_RECOVERY_PID_FILE";

    if std::env::var_os(HELPER_ENV).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("recovery runtime");
        runtime.block_on(async {
            let policy = crate::daemon::process::ProcessLiveness::configured();
            let (first, _) = async_builder_output_with_priority_decision(
                kernal_api::SpawnSpec::new("/bin/sh").args(["-c", "exit 0"]),
                CompilePriority::Normal,
                "recovery-warmup".to_owned(),
                policy,
            )
            .await;
            assert!(first.expect("warmup runs").status.success());
            let first_reaper = crate::platform::process::owner_death::reaper_pid()
                .expect("first reaper PID exists");

            // Kill the reaper externally and wait until it is gone.
            crate::platform::process::terminate::force(first_reaper);
            let wait_dead = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while crate::platform::process::inspect::is_alive(first_reaper)
                && std::time::Instant::now() < wait_dead
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            // Next launch must seamlessly spawn a replacement reaper.
            let (second, _) = async_builder_output_with_priority_decision(
                kernal_api::SpawnSpec::new("/bin/sh").args(["-c", "exit 0"]),
                CompilePriority::Normal,
                "recovery-after-death".to_owned(),
                policy,
            )
            .await;
            assert!(second.expect("second launch runs").status.success());
            let second_reaper = crate::platform::process::owner_death::reaper_pid()
                .expect("replacement reaper PID exists");
            assert_ne!(
                first_reaper, second_reaper,
                "replacement reaper must be a new process"
            );

            // Now hold a long-running child under the replacement reaper until
            // the outer test SIGKILLs this helper. Publish the child PID via
            // streamed stdout so the outer test only kills the helper after
            // `process_session` has registered the child with the replacement
            // reaper (no post-spawn race under heavy CPU load).
            let pid_file = std::env::var_os(PID_FILE_ENV).expect("PID file path");
            let (tx, mut rx) = kernal_api::async_engine::channel(8);
            let publish = async move {
                let mut buf = Vec::new();
                while let Ok(chunk) = rx.recv_within(std::time::Duration::from_secs(30)).await {
                    if let crate::daemon::compile_output::RawOutputChunk::Stdout(bytes) = chunk {
                        buf.extend(bytes);
                        if buf.contains(&b'\n') {
                            std::fs::write(&pid_file, &buf).expect("publish child PID");
                            break;
                        }
                    }
                }
            };
            let run = async_builder_output_streaming_with_priority_decision(
                kernal_api::SpawnSpec::new("/bin/sh")
                    .args(["-c", "printf '%s\\n' \"$$\"; exec sleep 30"]),
                CompilePriority::Normal,
                tx,
                "recovery-child".to_owned(),
                policy,
            );
            let _ = tokio::join!(run, publish);
        });
        panic!("recovery helper returned before outer SIGKILL");
    }

    let temp = tempfile::tempdir().expect("reaper recovery tempdir");
    let pid_file = temp.path().join("child.pid");
    let owner = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "daemon::process::owner_death_tests::linux_owner_death_reaper_recovers_after_reaper_death",
            "--exact",
            "--nocapture",
        ])
        .env(HELPER_ENV, "1")
        .env(PID_FILE_ENV, &pid_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn recovery helper");
    let mut owner = ChildKillGuard(Some(owner));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let child_pid = loop {
        if let Ok(contents) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = contents.trim().parse::<u32>() {
                break pid;
            }
        }
        if let Ok(Some(status)) = owner.child_mut().try_wait() {
            panic!("recovery helper exited before publishing child PID: {status}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "recovery helper did not publish child PID"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    };

    assert!(crate::platform::process::inspect::is_alive(child_pid));
    owner.kill_and_wait();

    let kill_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while crate::platform::process::inspect::is_alive(child_pid)
        && std::time::Instant::now() < kill_deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let survived = crate::platform::process::inspect::is_alive(child_pid);
    if survived {
        crate::platform::process::terminate::force(child_pid);
    }
    assert!(
        !survived,
        "child {child_pid} survived owner SIGKILL after reaper recovery"
    );
}

/// Verify exit codes, stdout/stderr, cwd, env, and priority/nice all work
/// identically on the posix_spawn-compatible compiler session path.
#[tokio::test]
async fn compiler_session_preserves_exit_code_stdio_cwd_env_and_nice() {
    let dir = tempfile::tempdir().expect("session contract tempdir");
    let expected_dir = std::fs::canonicalize(dir.path()).expect("canonical tempdir");
    let policy = crate::daemon::process::ProcessLiveness::configured();

    #[cfg(unix)]
    let spec = kernal_api::SpawnSpec::new("/bin/sh")
        .args([
            "-c",
            "printf 'cwd=%s\\nenv=%s\\n' \"$(pwd -P)\" \"$ZCCACHE_TEST_2268_ENV\"; printf 'err-2268' >&2; exit 42",
        ])
        .current_dir(dir.path())
        .env("ZCCACHE_TEST_2268_ENV", "marker-2268");

    #[cfg(windows)]
    let spec = kernal_api::SpawnSpec::new(
        std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join("System32")
            .join("cmd.exe"),
    )
    .args([
        "/D",
        "/C",
        "cd & echo env=%ZCCACHE_TEST_2268_ENV%& 1>&2 <nul set /p =err-2268& exit /b 42",
    ])
    .current_dir(dir.path())
    .env("ZCCACHE_TEST_2268_ENV", "marker-2268");

    let (output, decision) = async_builder_output_with_priority_decision(
        spec,
        CompilePriority::Low,
        "contract-2268".to_owned(),
        policy,
    )
    .await;
    let output = output.expect("contract fixture must execute");
    assert_eq!(output.status.code(), Some(42));
    assert_eq!(decision.effective, CompilePriority::Low);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("env=marker-2268"),
        "expected env marker in stdout, got: {stdout:?}"
    );
    assert_eq!(stderr, "err-2268");
    #[cfg(unix)]
    assert!(
        stdout.contains(&format!("cwd={}", expected_dir.display())),
        "expected cwd {} in stdout, got: {stdout:?}",
        expected_dir.display()
    );
    #[cfg(windows)]
    let _ = expected_dir;

    // On Linux verify post-spawn niceness actually applies without any
    // pre_exec hook, and High still succeeds via best-effort fallback when
    // unprivileged.
    #[cfg(target_os = "linux")]
    {
        let parent_stat = std::fs::read_to_string("/proc/self/stat").expect("read parent stat");
        let parent_nice: i32 = parent_stat
            .rsplit_once(')')
            .and_then(|(_, after)| after.split_whitespace().nth(16))
            .and_then(|value| value.parse().ok())
            .expect("parse parent nice");

        let read_nice = |priority: CompilePriority| async move {
            let spec = kernal_api::SpawnSpec::new("/bin/sh").args([
                "-c",
                // Brief pause so post-spawn `setpriority` completes before reading `/proc/self/stat`.
                "sleep 0.05; IFS= read -r line < /proc/self/stat; after=${line##*\\) }; set -- $after; shift 16; printf '%s' \"$1\"",
            ]);
            let (output, _) = async_builder_output_with_priority_decision(
                spec,
                priority,
                format!("nice-probe-{priority:?}"),
                policy,
            )
            .await;
            let output = output.expect("nice probe runs");
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<i32>()
                .expect("numeric nice value")
        };

        let normal_nice = read_nice(CompilePriority::Normal).await;
        let low_nice = read_nice(CompilePriority::Low).await;
        let idle_nice = read_nice(CompilePriority::Idle).await;
        assert_eq!(
            normal_nice, parent_nice,
            "Normal priority must inherit parent nice ({parent_nice}), got {normal_nice}"
        );
        if parent_nice <= 10 {
            assert_eq!(
                low_nice, 10,
                "Low priority must apply nice 10 (parent was {parent_nice}), got {low_nice}"
            );
        } else {
            assert!(
                low_nice == 10 || low_nice == parent_nice,
                "Low priority must apply nice 10 or fall back to parent nice ({parent_nice}), got {low_nice}"
            );
        }
        assert_eq!(
            idle_nice, 19,
            "Idle priority must apply nice 19, got {idle_nice}"
        );
        assert!(
            idle_nice >= low_nice,
            "Idle priority nice ({idle_nice}) must be >= Low ({low_nice})"
        );
        // Best-effort High must never fail spawn when unprivileged.
        let _high_nice = read_nice(CompilePriority::High).await;
    }
}

/// The external Linux reaper watches the process-wide stdin pipe, not any
/// individual caller thread, so a caller thread exiting while a child is live
/// must not terminate that child.
#[cfg(target_os = "linux")]
#[test]
fn linux_reaper_child_survives_caller_thread_exit() {
    let dir = tempfile::tempdir().expect("thread-exit tempdir");
    let marker = dir.path().join("survived");
    let child_marker = marker.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);

    let spawner = std::thread::spawn(move || {
        assert!(crate::platform::process::owner_death::ensure_reaper_ready());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("spawner runtime");
        let session = runtime
            .block_on(
                kernal_api::SpawnSpec::new("/bin/sh")
                    .args(["-c", "sleep 0.5; printf ok > \"$1\"", "reaper-thread"])
                    .arg(child_marker)
                    .create_process_group(true)
                    .kill_when_owner_dies(false)
                    .spawn_session(kernal_api::ProcessSessionOptions {
                        kill_on_drop: true,
                        ..Default::default()
                    }),
            )
            .expect("child spawns");
        let guard = crate::platform::process::owner_death::register(session.id());
        tx.send((session, guard)).expect("deliver session + guard");
    });

    let (session, guard) = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("receive session");
    spawner.join().expect("caller thread exits");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("wait runtime");
    let exit = runtime
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), session.wait()).await
        })
        .expect("child exit deadline")
        .expect("child exit status");
    drop(session);
    drop(guard);

    assert!(exit.exit_status().success());
    assert_eq!(std::fs::read(marker).expect("marker written"), b"ok");
}

#[cfg(target_os = "linux")]
#[test]
fn parse_proc_stat_starttime_handles_tricky_comm_names() {
    use crate::platform::process::owner_death::parse_proc_stat_starttime;

    let simple =
        "1234 (clang++) S 1 1234 1234 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 98765432 1000 100";
    assert_eq!(parse_proc_stat_starttime(simple), Some(98765432));

    let tricky = "4321 (Web Content (v2) ) S 1 4321 4321 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 11223344 1000 100";
    assert_eq!(parse_proc_stat_starttime(tricky), Some(11223344));

    assert_eq!(parse_proc_stat_starttime("1234 (short) S 1 2 3"), None);
    assert_eq!(parse_proc_stat_starttime("no-parens-at-all"), None);
}

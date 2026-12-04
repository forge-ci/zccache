//! Daemon-owned policy adapters over canonical kernal-api capabilities.
//!
//! This intentionally replaces the former standalone platform crate without
//! recreating substrate-owned types. The two small adapters below are zccache
//! response/materialization compatibility policy; every native operation is a
//! direct kernal-api alias or delegation.

pub(crate) mod executable {
    pub(crate) use kernal_api::platform::executable::{current_image, unlock_for_replacement};
}

#[cfg(feature = "daemon-entry")]
pub(crate) mod signals {
    use kernal_api::async_engine::Notify;
    use std::sync::Arc;

    /// Route SIGTERM into the graceful shutdown path. The task lives for the
    /// daemon process; Windows has no SIGTERM, so this is a no-op there.
    #[cfg(unix)]
    pub(crate) fn drain_on_sigterm(shutdown: Arc<Notify>) {
        kernal_api::async_engine::launch(async move {
            let mut sigterm = match kernal_api::async_engine::TerminationSignal::new() {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!("could not install SIGTERM handler: {error}");
                    return;
                }
            };
            if sigterm.recv().await.is_some() {
                tracing::info!("received SIGTERM — shutting down");
                shutdown.notify_waiters();
            }
        })
        .detach();
    }

    #[cfg(not(unix))]
    pub(crate) fn drain_on_sigterm(_shutdown: Arc<Notify>) {}
}

pub(crate) mod fs {
    pub(crate) use kernal_api::platform::fs::FileChangeMarker as ChangeMarker;

    pub(crate) use identity::FileIdentity;

    pub(crate) mod durability {
        pub(crate) use kernal_api::platform::fs::{
            open_shared_append, sync_directory_if_supported as sync_directory,
        };
    }

    pub(crate) mod identity {
        pub(crate) use kernal_api::platform::fs::{
            file_change_marker as change_marker,
            path_file::{file_identity, same_file, FileIdentity},
        };
    }

    pub(crate) mod links {
        #[cfg(test)]
        pub(crate) use kernal_api::platform::fs::symlink_file;
        pub(crate) use kernal_api::platform::fs::{classify, hard_link_count, LinkKind};
    }

    pub(crate) mod path {
        pub(crate) use zccache_core::path::strip_verbatim_prefix;
    }

    pub(crate) mod writers {
        pub(crate) use kernal_api::platform::fs::{await_no_writers, WriterWait};
    }

    pub(crate) mod permissions {
        #[cfg(test)]
        pub(crate) use kernal_api::platform::fs::make_executable;
        pub(crate) use kernal_api::platform::fs::{
            apply_metadata_mode as apply_mode, metadata_mode as mode, set_readonly,
        };

        const OWNER_WRITE: u32 = 0o200;
        const GROUP_WRITE: u32 = 0o020;
        const ANY_WRITE: u32 = 0o222;

        /// Seal a cache file against in-place writes by its owner (#1039),
        /// without tripping rustc's read-only-output refusal (#1791).
        ///
        /// rustc refuses to replace an output whose `Permissions::readonly()`
        /// is true (`check_file_is_writeable`), and on Unix that is true only
        /// when *no* write bit is set. The kernel applies only the owner bits
        /// to the owner, so `r--rw-r--` (from `0o644`: `0o464`) still refuses
        /// the owner's in-place writes while rustc sees a writable file and
        /// renames over it. The cost is that the file's group may write it;
        /// digest verification still refuses a modified blob before serving.
        /// Windows uses kernal-api's deny-write ACE, leaving `READONLY` unset
        /// and DELETE allowed so rustc can rename over a hardlinked output.
        /// Sealing also upgrades legacy `READONLY` blobs on their next hit.
        pub(crate) fn seal_cache_blob(path: &std::path::Path) -> std::io::Result<()> {
            if kernal_api::platform::host::target_is_windows() {
                // Staged digest generations can exceed MAX_PATH. Rust filesystem
                // calls extend those paths internally; named ACL calls need the
                // facade's native spelling explicitly (#1791).
                let native = kernal_api::platform::fs::native_call_path(path)?;
                return kernal_api::platform::fs::deny_in_place_writes(&native);
            }
            let current = mode(&std::fs::metadata(path)?);
            apply_mode(path, (current & !ANY_WRITE) | GROUP_WRITE)
        }

        /// Seal (`true`) or make writable (`false`); the `ZCCACHE_COW_READONLY`
        /// switch picks which at every blob-sealing call site.
        pub(crate) fn set_cache_blob_sealed(
            path: &std::path::Path,
            sealed: bool,
        ) -> std::io::Result<()> {
            if sealed {
                seal_cache_blob(path)
            } else {
                make_writable(path)
            }
        }

        /// Whether the file's owner cannot write it in place: sealed by
        /// [`seal_cache_blob`], or read-only in the ordinary sense.
        pub(crate) fn is_sealed(path: &std::path::Path) -> std::io::Result<bool> {
            if kernal_api::platform::host::target_is_windows() {
                let native = kernal_api::platform::fs::native_call_path(path)?;
                return kernal_api::platform::fs::in_place_writes_denied(&native);
            }
            Ok(mode(&std::fs::metadata(path)?) & OWNER_WRITE == 0)
        }

        /// zccache materialization policy: a dangling link is removable, and
        /// a missing Windows destination is historically a no-op. A file
        /// carrying [`seal_cache_blob`]'s pattern (owner write clear, group
        /// write set) gets its original `rw-r--r--`-style mode back instead
        /// of keeping the group write the seal added.
        pub(crate) fn make_writable(path: &std::path::Path) -> std::io::Result<()> {
            if !kernal_api::platform::host::target_is_windows() {
                if let Ok(metadata) = std::fs::symlink_metadata(path) {
                    let current = mode(&metadata);
                    if !metadata.file_type().is_symlink()
                        && current & OWNER_WRITE == 0
                        && current & GROUP_WRITE != 0
                    {
                        return apply_mode(path, (current | OWNER_WRITE) & !GROUP_WRITE);
                    }
                }
            }
            let result = if kernal_api::platform::host::target_is_windows() {
                kernal_api::platform::fs::native_call_path(path)
                    .and_then(|native| kernal_api::platform::fs::allow_in_place_writes(&native))
            } else {
                set_readonly(path, false)
            };
            match result {
                Ok(()) => Ok(()),
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && (kernal_api::platform::host::target_is_windows()
                            || std::fs::symlink_metadata(path)
                                .map(|metadata| metadata.file_type().is_symlink())
                                .unwrap_or(false)) =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
    }

    pub(crate) mod replace {
        #[cfg(not(windows))]
        pub(crate) use kernal_api::platform::fs::replacement::{
            atomic_replace, replace_with_delete_fallback,
        };
        pub(crate) use kernal_api::platform::fs::replacement::{
            install_directory, rename_generation as rename_without_replace,
        };

        /// Keep the native write-through fast path. Rust's Windows rename
        /// additionally supports replacing an open destination using POSIX
        /// semantics; try that before deleting any existing cache name.
        #[cfg(windows)]
        pub(crate) fn atomic_replace(
            source: &std::path::Path,
            destination: &std::path::Path,
        ) -> std::io::Result<()> {
            kernal_api::platform::fs::replacement::atomic_replace(source, destination).or_else(
                |error| {
                    if error.kind() == std::io::ErrorKind::PermissionDenied {
                        kernal_api::platform::fs::rename(source, destination)
                    } else {
                        Err(error)
                    }
                },
            )
        }

        #[cfg(windows)]
        pub(crate) fn replace_with_delete_fallback(
            source: &std::path::Path,
            destination: &std::path::Path,
        ) -> std::io::Result<()> {
            // A legacy delete can leave an open destination delete-pending,
            // preventing publication until its identity pins close.
            atomic_replace(source, destination).or_else(|_| {
                kernal_api::platform::fs::replacement::replace_with_delete_fallback(
                    source,
                    destination,
                )
            })
        }
    }

    /// Windows antivirus/indexer scan windows (#490, #1757): an access-denied
    /// (5) or sharing-violation (32) failure that may clear when retried.
    /// Always `false` on Linux and macOS.
    pub(crate) use kernal_api::platform::fs::replacement::is_transient_share_error;

    pub(crate) mod volume {
        pub(crate) use kernal_api::platform::fs::{
            allocated_bytes, file_id_width, volume_identity_u128,
        };
    }

    /// Nanosecond inode-change time for an already-stat'd file, or `0` when the
    /// platform exposes none.
    ///
    /// Unix `ctime` advances on every content or metadata write and cannot be put
    /// back by `utimensat`/`File::set_times`, so it is the only stat-level signal
    /// that catches an in-place edit whose mtime was restored. Windows has no
    /// equivalent in the stable `std::fs::Metadata` surface, so it reports `0` and
    /// callers fall back to file identity alone. This reads std `MetadataExt`, not a
    /// native API, so it needs no kernal-api delegation (precedent:
    /// `crates/zccache/src/dev_daemon_identity.rs`).
    pub(crate) fn inode_change_ns(metadata: &std::fs::Metadata) -> u64 {
        #[cfg(unix)]
        let change_ns = {
            use std::os::unix::fs::MetadataExt;
            metadata.ctime() as u64 * 1_000_000_000 + metadata.ctime_nsec() as u64
        };
        #[cfg(not(unix))]
        let change_ns = {
            let _ = metadata;
            0
        };
        change_ns
    }
}

pub(crate) mod host {
    pub(crate) use zccache_core::host::{
        arch, available_parallelism, home_dir, is_linux, is_macos, is_windows, os,
    };
}

pub(crate) mod process {
    pub(crate) mod exit {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) struct ExitOutcome {
            pub(crate) exit_code: i32,
            pub(crate) termination_signal: Option<i32>,
        }

        pub(crate) fn outcome(status: &std::process::ExitStatus) -> ExitOutcome {
            let trampoline_code = kernal_api::platform::process::trampoline_exit_code(*status);
            let termination_signal = (!kernal_api::platform::host::target_is_windows())
                .then(|| {
                    trampoline_code
                        .checked_sub(128)
                        .filter(|signal| (1..=127).contains(signal))
                })
                .flatten();
            ExitOutcome {
                exit_code: termination_signal.map_or(trampoline_code, |signal| -128 - signal),
                termination_signal,
            }
        }

        pub(crate) fn termination_signal_from_exit_code(exit_code: i32) -> Option<i32> {
            (!kernal_api::platform::host::target_is_windows())
                .then(|| exit_code.checked_neg()?.checked_sub(128))
                .flatten()
                .filter(|signal| (1..=127).contains(signal))
        }
    }

    pub(crate) mod inspect {
        pub(crate) use kernal_api::platform::process::PEAK_RSS_READABLE_AFTER_EXIT;

        #[cfg(test)]
        pub(crate) fn is_alive(pid: u32) -> bool {
            kernal_api::platform::process::ProcessLiveness::open(pid)
                .is_ok_and(|handle| handle.is_alive())
        }

        pub(crate) fn cpu_ticks(pid: u32) -> Option<u64> {
            kernal_api::platform::process::cpu_ticks_for_pid(pid)
        }

        /// Resident-memory high-water mark of `pid` (zccache#1586).
        pub(crate) fn peak_rss_bytes(pid: u32) -> Option<u64> {
            kernal_api::platform::process::peak_rss_bytes_for_pid(pid)
        }

        /// Current resident bytes of `pid` and its live descendants
        /// (zccache#1588), bounded by
        /// `kernal_api::platform::process::MAX_TREE_RSS_PROCESSES`.
        pub(crate) fn tree_rss_bytes(pid: u32) -> Option<u64> {
            kernal_api::platform::process::tree_rss_bytes_for_pid(pid)
        }

        /// CPU ticks burned by the live descendants of `pid`, not by `pid`
        /// itself. A compiler driver such as gcc waits while its `cc1plus`
        /// child does the work, so only the tree shows that progress.
        /// `None` where descendants cannot be enumerated.
        #[cfg(target_os = "linux")]
        pub(crate) fn descendant_cpu_ticks(pid: u32) -> Option<u64> {
            let mut total = 0u64;
            let mut seen = std::collections::HashSet::from([pid]);
            let mut stack = vec![pid];
            while let Some(parent) = stack.pop() {
                let Ok(tasks) = std::fs::read_dir(format!("/proc/{parent}/task")) else {
                    continue;
                };
                for task in tasks.flatten() {
                    let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                        continue;
                    };
                    for child in children
                        .split_whitespace()
                        .filter_map(|value| value.parse::<u32>().ok())
                    {
                        if seen.len() >= kernal_api::platform::process::MAX_TREE_RSS_PROCESSES
                            || !seen.insert(child)
                        {
                            continue;
                        }
                        if let Some(ticks) = kernal_api::platform::process::cpu_ticks_for_pid(child)
                        {
                            total = total.wrapping_add(ticks);
                        }
                        stack.push(child);
                    }
                }
            }
            std::path::Path::new(&format!("/proc/{pid}"))
                .exists()
                .then_some(total)
        }

        #[cfg(not(target_os = "linux"))]
        pub(crate) fn descendant_cpu_ticks(_pid: u32) -> Option<u64> {
            None
        }
    }

    pub(crate) mod jobserver {
        pub(crate) use kernal_api::platform::process::NativeJobserver;

        #[cfg(test)]
        pub(crate) fn is_supported() -> bool {
            kernal_api::platform::process::native_jobserver_supported()
        }
    }

    pub(crate) mod stdio {
        pub(crate) use kernal_api::platform::process::{
            detach_standard_streams as detach, redirect_standard_streams_to_log as redirect_to_log,
        };
    }

    /// Linux `posix_spawn`-compatible owner-death supervision (#2268).
    ///
    /// Installing a `pre_exec` hook (`PR_SET_PDEATHSIG`) on every compiler
    /// launch forces Rust's `std::process::Command::spawn` off `posix_spawn`
    /// onto `fork()` of the large multi-threaded daemon, serializing parallel
    /// misses on glibc's `__run_prefork_handlers` lock and copying page tables
    /// under `mmap_lock`.
    ///
    /// Instead, on Linux the daemon starts one tiny single-threaded POSIX
    /// `/bin/sh` reaper via `posix_spawn` (no `pre_exec`) with a `CLOEXEC`
    /// `stdin` pipe. Compiler children spawn via `posix_spawn` with
    /// `process_group(0)` and post-spawn niceness (`kill_when_owner_dies =
    /// false`), then register `(pid, starttime)` over the pipe and unregister
    /// on drop. If the daemon exits unexpectedly (including `SIGKILL`), the
    /// kernel closes the pipe write end, the reaper observes EOF, verifies
    /// `/proc/<pid>/stat` start times against PID reuse, and terminates every
    /// remaining child process group (`SIGTERM`, escalating to `SIGKILL`).
    ///
    /// Windows (Job Objects) and macOS (kqueue supervisor) keep native
    /// `kernal-api` `kill_when_owner_dies(true)`.
    pub(crate) mod owner_death {
        /// RAII registration for one child supervised by the Linux reaper.
        #[must_use = "retain owner-death registration while the child is live"]
        pub(crate) struct OwnerDeathGuard {
            #[cfg(target_os = "linux")]
            pid: Option<u32>,
        }

        impl OwnerDeathGuard {
            pub(crate) const fn inactive() -> Self {
                Self {
                    #[cfg(target_os = "linux")]
                    pid: None,
                }
            }
        }

        #[cfg(target_os = "linux")]
        impl Drop for OwnerDeathGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.pid.take() {
                    linux::unregister(pid);
                }
            }
        }

        /// Whether this host supports the external `posix_spawn`-compatible
        /// owner-death reaper.
        pub(crate) const fn is_supported() -> bool {
            cfg!(target_os = "linux")
        }

        /// Fast lock-free check for whether the external reaper is live.
        pub(crate) fn is_reaper_ready() -> bool {
            #[cfg(target_os = "linux")]
            {
                linux::is_reaper_ready()
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        }

        /// Ensure the persistent owner-death reaper is running. Returns `false`
        /// on non-Linux hosts or if the reaper could not be started (callers
        /// then fall back to `kernal-api`'s in-spawn owner-death path).
        pub(crate) fn ensure_reaper_ready() -> bool {
            #[cfg(target_os = "linux")]
            {
                linux::ensure_reaper_ready()
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        }

        /// Register a freshly spawned child process-group leader with the
        /// reaper until the returned guard is dropped.
        pub(crate) fn register(pid: u32) -> OwnerDeathGuard {
            #[cfg(target_os = "linux")]
            {
                linux::register(pid)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = pid;
                OwnerDeathGuard::inactive()
            }
        }

        #[cfg(all(test, target_os = "linux"))]
        pub(crate) fn reaper_pid() -> Option<u32> {
            linux::reaper_pid()
        }

        #[cfg(all(test, target_os = "linux"))]
        pub(crate) fn parse_proc_stat_starttime(stat: &str) -> Option<u64> {
            linux::parse_proc_stat_starttime(stat)
        }

        #[cfg(target_os = "linux")]
        mod linux {
            use std::io::Write;
            use std::os::unix::process::CommandExt;
            use std::process::{Child, ChildStdin, Command, Stdio};
            use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
            use std::time::Duration;

            use zccache_core::blocking_sync::Mutex;

            use super::OwnerDeathGuard;

            const REAPER_LOCK_TIMEOUT: Duration = zccache_core::sync::STATE_TIMEOUT;
            const DEFAULT_REAPER_PATH: &str = "/usr/bin:/bin";

            // Pure POSIX /bin/sh reaper:
            // - O(1) in-shell variable map during normal `+ pid starttime` / `- pid`
            //   traffic with zero subshells or external process forks.
            // - On stdin EOF (daemon exit or SIGKILL), enumerates remaining `R_<pid>`
            //   entries, verifies `/proc/<pid>/stat` field 22 (`starttime`) to prevent
            //   PID-reuse kills, sends `SIGTERM` to `-<pid>` and `<pid>`, and if any
            //   process remains in those groups escalates to `SIGKILL` after 200 ms.
            const REAPER_SCRIPT: &str = r#"q="'"
while IFS=' ' read -r op pid st; do
  case "$pid" in ''|*[!0-9]*) continue ;; esac
  case "$op" in
    +)
      case "$st" in ''|*[!0-9]*) continue ;; esac
      eval "R_${pid}=${st}"
      ;;
    -)
      eval "unset R_${pid}"
      ;;
  esac
done
live=""
nl='
'
IFS=$nl
for entry in $(set); do
  IFS=' '
  case "$entry" in
    R_[0-9]*=*)
      rest=${entry#R_}
      pid=${rest%%=*}
      st=${rest#*=}
      st=${st#"$q"}
      st=${st%"$q"}
      if { IFS= read -r line < "/proc/$pid/stat"; } 2>/dev/null; then
        after=${line##*\) }
        set -- $after
        if shift 19 2>/dev/null && [ "$1" = "$st" ]; then
          kill -TERM "-$pid" 2>/dev/null
          kill -TERM "$pid" 2>/dev/null
          live="$live $pid:$st"
        fi
      fi
      ;;
  esac
  IFS=$nl
done
IFS=' '
if [ -n "$live" ]; then
  any=0
  for item in $live; do
    pid=${item%%:*}
    if kill -0 "-$pid" 2>/dev/null || kill -0 "$pid" 2>/dev/null; then
      any=1
      break
    fi
  done
  if [ "$any" = 1 ]; then
    sleep 0.2 2>/dev/null || sleep 1
    for item in $live; do
      pid=${item%%:*}
      st=${item#*:}
      if kill -0 "-$pid" 2>/dev/null; then
        kill -KILL "-$pid" 2>/dev/null
      fi
      if { IFS= read -r line < "/proc/$pid/stat"; } 2>/dev/null; then
        after=${line##*\) }
        set -- $after
        if shift 19 2>/dev/null && [ "$1" = "$st" ]; then
          kill -KILL "$pid" 2>/dev/null
        fi
      fi
    done
  fi
fi
"#;

            struct ReaperProcess {
                child: Child,
                stdin: ChildStdin,
            }

            struct ReaperState {
                process: Option<ReaperProcess>,
                active: Vec<(u32, u64)>,
            }

            impl ReaperState {
                const fn new() -> Self {
                    Self {
                        process: None,
                        active: Vec::new(),
                    }
                }
            }

            static REAPER_RUNNING: AtomicBool = AtomicBool::new(false);
            static REAPER_PID: AtomicU32 = AtomicU32::new(0);
            static REAPER: Mutex<ReaperState> = Mutex::new(ReaperState::new());

            pub(super) fn is_reaper_ready() -> bool {
                if !REAPER_RUNNING.load(Ordering::Acquire) {
                    return false;
                }
                let pid = REAPER_PID.load(Ordering::Acquire);
                pid != 0 && proc_is_live_non_zombie(pid)
            }

            pub(super) fn ensure_reaper_ready() -> bool {
                if is_reaper_ready() {
                    return true;
                }
                let mut state = lock_reaper();
                ensure_process_locked(&mut state)
            }

            pub(super) fn register(pid: u32) -> OwnerDeathGuard {
                let Some(starttime) = read_proc_stat_starttime(pid) else {
                    return OwnerDeathGuard::inactive();
                };
                let mut state = lock_reaper();
                record_active(&mut state.active, pid, starttime);
                if !send_line_or_recover(&mut state, &format!("+ {pid} {starttime}\n"), true) {
                    tracing::debug!(
                        pid,
                        "failed to register child with Linux owner-death reaper"
                    );
                }
                OwnerDeathGuard { pid: Some(pid) }
            }

            pub(super) fn unregister(pid: u32) {
                let mut state = lock_reaper();
                state.active.retain(|(active_pid, _)| *active_pid != pid);
                let has_remaining = !state.active.is_empty();
                let _ = send_line_or_recover(&mut state, &format!("- {pid}\n"), has_remaining);
            }

            #[cfg(test)]
            pub(super) fn reaper_pid() -> Option<u32> {
                let mut state = lock_reaper();
                prune_exited_reaper(&mut state);
                state.process.as_ref().map(|proc| proc.child.id())
            }

            fn lock_reaper() -> zccache_core::blocking_sync::MutexGuard<'static, ReaperState> {
                REAPER
                    .lock_for(REAPER_LOCK_TIMEOUT)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }

            fn record_active(active: &mut Vec<(u32, u64)>, pid: u32, starttime: u64) {
                if let Some((_, existing)) = active.iter_mut().find(|(p, _)| *p == pid) {
                    *existing = starttime;
                } else {
                    active.push((pid, starttime));
                }
            }

            fn prune_exited_reaper(state: &mut ReaperState) {
                let exited = state
                    .process
                    .as_mut()
                    .is_some_and(|proc| !matches!(proc.child.try_wait(), Ok(None)));
                if exited {
                    state.process = None;
                    REAPER_PID.store(0, Ordering::Release);
                    REAPER_RUNNING.store(false, Ordering::Release);
                }
            }

            fn ensure_process_locked(state: &mut ReaperState) -> bool {
                prune_exited_reaper(state);
                if let Some(proc) = state.process.as_ref() {
                    REAPER_PID.store(proc.child.id(), Ordering::Release);
                    REAPER_RUNNING.store(true, Ordering::Release);
                    return true;
                }
                match spawn_reaper() {
                    Ok(mut proc) => {
                        if !replay_active(&mut proc.stdin, &state.active) {
                            let _ = proc.child.kill();
                            let _ = proc.child.try_wait();
                            REAPER_PID.store(0, Ordering::Release);
                            REAPER_RUNNING.store(false, Ordering::Release);
                            return false;
                        }
                        REAPER_PID.store(proc.child.id(), Ordering::Release);
                        state.process = Some(proc);
                        REAPER_RUNNING.store(true, Ordering::Release);
                        true
                    }
                    Err(error) => {
                        tracing::warn!(%error, "failed to spawn Linux owner-death reaper; falling back to kernel PDEATHSIG");
                        REAPER_PID.store(0, Ordering::Release);
                        REAPER_RUNNING.store(false, Ordering::Release);
                        false
                    }
                }
            }

            fn send_line_or_recover(
                state: &mut ReaperState,
                line: &str,
                respawn_if_dead: bool,
            ) -> bool {
                if let Some(proc) = state.process.as_mut() {
                    if write_and_flush(&mut proc.stdin, line) {
                        return true;
                    }
                    let _ = proc.child.try_wait();
                    state.process = None;
                    REAPER_PID.store(0, Ordering::Release);
                    REAPER_RUNNING.store(false, Ordering::Release);
                }
                if !respawn_if_dead {
                    return false;
                }
                // `ensure_process_locked` replays `state.active`, which already
                // reflects the caller's latest insert/remove mutation.
                ensure_process_locked(state)
            }

            fn replay_active(stdin: &mut ChildStdin, active: &[(u32, u64)]) -> bool {
                for &(pid, starttime) in active {
                    if stdin
                        .write_all(format!("+ {pid} {starttime}\n").as_bytes())
                        .is_err()
                    {
                        return false;
                    }
                }
                stdin.flush().is_ok()
            }

            fn write_and_flush(stdin: &mut ChildStdin, line: &str) -> bool {
                stdin.write_all(line.as_bytes()).is_ok() && stdin.flush().is_ok()
            }

            fn sanitized_reaper_path() -> String {
                std::env::var_os("PATH")
                    .and_then(|value| value.into_string().ok())
                    .map(|value| value.replace(['\r', '\n'], ""))
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| DEFAULT_REAPER_PATH.to_owned())
            }

            fn spawn_reaper() -> std::io::Result<ReaperProcess> {
                let dev_null_out = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
                let dev_null_err = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
                let mut command = Command::new("/bin/sh");
                command
                    .args(["-c", REAPER_SCRIPT])
                    .env_clear()
                    .env("PATH", sanitized_reaper_path())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::from(dev_null_out))
                    .stderr(Stdio::from(dev_null_err))
                    // Isolate from terminal Ctrl+C while staying posix_spawn-compatible
                    // (no `pre_exec` hook).
                    .process_group(0);
                let mut child = command.spawn()?;
                let Some(stdin) = child.stdin.take() else {
                    let _ = child.kill();
                    let _ = child.try_wait();
                    return Err(std::io::Error::other(
                        "Linux owner-death reaper missing stdin pipe",
                    ));
                };
                Ok(ReaperProcess { child, stdin })
            }

            fn read_proc_stat_starttime(pid: u32) -> Option<u64> {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                parse_proc_stat_starttime(&stat)
            }

            fn proc_is_live_non_zombie(pid: u32) -> bool {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    return false;
                };
                let Some((_, after_comm)) = stat.rsplit_once(')') else {
                    return false;
                };
                let Some(state) = after_comm.split_whitespace().next() else {
                    return false;
                };
                !matches!(state, "Z" | "X" | "x")
            }

            /// Extract field 22 (`starttime`) from Linux `/proc/<pid>/stat`,
            /// anchoring after the final `')'` of the `(comm)` field so process
            /// names containing spaces or parentheses parse accurately.
            pub(super) fn parse_proc_stat_starttime(stat: &str) -> Option<u64> {
                let (_, after_comm) = stat.rsplit_once(')')?;
                // Fields after `)`: 0=state (field 3), ..., 19=starttime (field 22).
                after_comm
                    .split_whitespace()
                    .nth(19)
                    .and_then(|value| value.parse::<u64>().ok())
            }
        }
    }

    #[cfg(test)]
    pub(crate) mod terminate {
        /// Best-effort, generation-safe force kill for test cleanup.
        pub(crate) fn force(pid: u32) {
            use kernal_api::platform::process::{capture_identity, ProcessIdentityCapture};
            if let ProcessIdentityCapture::Found(identity) = capture_identity(pid) {
                let _ = kernal_api::platform::process::force_kill(identity);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_filesystem_aliases_preserve_type_identity() {
        fn to_kernal_api(
            value: fs::identity::FileIdentity,
        ) -> kernal_api::platform::fs::path_file::FileIdentity {
            value
        }
        fn from_kernal_api(
            value: kernal_api::platform::fs::path_file::FileIdentity,
        ) -> fs::identity::FileIdentity {
            value
        }
        let _ = (to_kernal_api, from_kernal_api);
    }
}

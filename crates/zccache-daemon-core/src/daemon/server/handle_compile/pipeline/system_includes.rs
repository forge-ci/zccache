//! System include discovery + initial watch for the compile pipeline.
//!
//! Discovery is per-compiler-path memoized in `state.system_includes`. This
//! module is the only caller of the discovery helper plus the post-discovery
//! `watch_directories` for the include roots.
//!
//! ## Two-level cache (L1 in-RAM, L2 on-disk — ISSUE-201)
//!
//! The in-memory `Mutex<SystemIncludeCache>` on `SharedState` is the L1
//! fast path. The on-disk snapshot at `state.system_includes_cache_path`
//! is the L2 — loaded once at startup via `SystemIncludesLoader`
//! (issue #784 phase 2c) and previously persisted only at graceful
//! shutdown. ISSUE-201 closes the SIGKILL gap: on every actual L1
//! insert (not on hits), we clone the cache under the lock, drop the
//! lock, and spawn a `tokio::task::spawn_blocking` to call
//! `SystemIncludeCache::save_to_disk` so the L2 stays in lock-step with
//! the L1 without blocking the request thread on disk I/O. The
//! `state.system_includes_loaded` gate prevents write-through from
//! racing the background loader and clobbering the loaded-from-disk
//! superset with a fresh-daemon subset. Stat-verify on every L1 / L2
//! lookup keeps the cache invalidating itself if the compiler binary
//! changes mtime or size in-place (apt upgrade, brew upgrade, etc.).

use super::super::super::*;

const SYSTEM_INCLUDE_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) struct SystemIncludesOutcome {
    pub(super) includes: Vec<NormalizedPath>,
    /// A C/C++ probe did not yield a complete search list. This is an
    /// unknown/degraded result, not proof that the compiler has no defaults.
    pub(super) empty_discovery: bool,
    pub(super) system_includes_ns: u64,
    pub(super) system_watch_ns: u64,
}

/// Discover system include directories for `compiler` and register them with
/// the watcher. `want_rust_miss_profile` gates per-phase clock reads so warm
/// hits don't pay the timing tax. Returns the discovered include paths plus
/// the phase ns counters (zero when the gate is off).
pub(super) async fn discover_system_includes(
    state: &SharedState,
    compiler: &NormalizedPath,
    lineage: &crate::daemon::lineage::Lineage,
    compiler_priority: CompilePriority,
    want_rust_miss_profile: bool,
    client_env: Option<&[(String, String)]>,
) -> SystemIncludesOutcome {
    // Discover system includes for this compiler (cached per compiler path).
    //
    // Issue #517: skip discovery entirely for the rust toolchain. The
    // discovery args (`-v -E -x c++ NUL`) are C/C++-preprocessor flags;
    // rustc / clippy-driver / rustfmt do not understand them and do not have
    // a notion of system includes anyway. Spawning rustc just to capture an
    // error contributes ~30-50 ms (Linux) on every first-after-clear rust
    // compile, which is the dominant share of the 91 ms `rust-workspace-link
    // Cold` overhead measured in `benchmark-stats/latest.json`. Short-circuit
    // to an empty include list — `watch_directories(&[])` is a fast no-op.
    let t_system_includes = want_rust_miss_profile.then(std::time::Instant::now);
    let compiler_family = crate::compiler::detect_family(&compiler.to_string_lossy());
    let needs_discovery = compiler_family.needs_system_include_discovery();
    let msvc_cl_includes = msvc_cl_system_includes(&compiler.to_string_lossy(), client_env);
    let (system_includes, empty_discovery) = if let Some(includes) = msvc_cl_includes {
        (includes, false)
    } else if !needs_discovery {
        (Vec::new(), false)
    } else {
        // Issue #541 option B: for the clang family the daemon prefers
        // `clang -###` discovery (~3-5 ms) over the slower `-v -E`
        // (~30-50 ms). Clang's `-###` prints the cc1 command line with
        // every `-internal-isystem` / `-internal-externc-isystem`
        // argument WITHOUT spawning the real preprocessor, so the
        // parser can pull include paths straight out of the printed
        // argv. Gcc / Msvc don't emit this format; they keep using
        // the slow path.
        let use_fast = matches!(compiler_family, crate::compiler::CompilerFamily::Clang);
        let cached = {
            state
                .system_includes
                .with_for(STATE_TIMEOUT, |cache| {
                    cache.get(compiler).map(|paths| paths.to_vec())
                })
                .await
        };
        if let Some(paths) = cached {
            (paths, false)
        } else {
            // FastLED/fbuild#1466: single-flight the probe per compiler. A
            // cold burst of TUs would otherwise all miss above and each spawn
            // its own `-v -E` / `-###`. The guard is held through the insert
            // below, so waiters re-check here and reuse the first result.
            let probe_gate = state.system_include_probes.get(compiler);
            let _probe_guard = probe_gate.acquire_for(OPERATION_TIMEOUT).await;
            let filled_while_waiting = state
                .system_includes
                .with_for(STATE_TIMEOUT, |cache| cache.get(compiler).is_some())
                .await;
            let discovered = if filled_while_waiting {
                None
            } else {
                Some(
                    discover_system_include_paths(compiler, lineage, compiler_priority, use_fast)
                        .await,
                )
            };
            // Inserted-this-call flag drives a single async write-through
            // snapshot after we drop the cache lock. We never block the
            // request thread on disk I/O — the snapshot runs in a
            // `tokio::task::spawn_blocking` and any failure is logged but
            // does not surface to the compile request (the in-memory L1
            // entry is still authoritative for this daemon's lifetime).
            let (resolved, inserted_snapshot, empty_discovery) = {
                state
                    .system_includes
                    .with_for(STATE_TIMEOUT, |cache| {
                        if let Some(paths) = cache.get(compiler) {
                            (paths.to_vec(), None, false)
                        } else if discovery_result_is_cacheable(
                            discovered.as_ref().and_then(|result| result.as_deref()),
                        ) {
                            #[expect(clippy::expect_used, reason = "discovery_result_is_cacheable accepts complete results only")]
                            let discovered = discovered
                                .flatten()
                                .expect("checked complete discovery result");
                            if discovered.is_empty() {
                                cache.insert_known_empty(compiler.clone());
                            } else {
                                cache.insert(compiler.clone(), discovered);
                            }
                            let paths = cache
                                .get(compiler)
                                .map(|paths| paths.to_vec())
                                .unwrap_or_default();
                            // Snapshot the full cache under the lock. We only do
                            // this on an actual insert (not a hit), so the cost
                            // is paid once per (compiler binary, mtime) — the
                            // same denominator as the spawn cost we're trying to
                            // amortize. Cloning the `SystemIncludeCache` is a
                            // shallow `HashMap` clone (≤ a few dozen entries in
                            // practice) — orders of magnitude cheaper than the
                            // `<compiler> -###` / `-v -E` spawn we just paid for.
                            let snapshot = cache.clone();
                            (paths, Some(snapshot), false)
                        } else if discovered.is_some() {
                            // Issue #1167: missing search-list markers do not prove
                            // a stable compiler property. Never put degraded output
                            // in L1/L2; the next request must probe again.
                            (Vec::new(), None, true)
                        } else {
                            (Vec::new(), None, false)
                        }
                    })
                    .await
            };
            if empty_discovery {
                warn_empty_system_include_discovery(compiler);
            }
            // Issue #784 phase 2c invariant: don't write-through until
            // the on-disk snapshot has been merged into the live cache.
            // Saving a subset over the loaded-from-disk superset would
            // silently lose entries on the next restart. Once the
            // background loader sets `system_includes_loaded`, the
            // in-memory cache is canonical and write-through is safe.
            if let Some(snapshot) = inserted_snapshot {
                if state.system_includes_loaded.load(Ordering::Acquire) {
                    if let Some(publication) = begin_artifact_publication(state).await {
                        if let Some(root) = state.cache_root_lock.lease_for(STATE_TIMEOUT) {
                            let path = state.system_includes_cache_path.clone();
                            let kv = state.kv_store();
                            kernal_api::async_engine::launch_blocking(move || {
                                let _ = &publication;
                                let _root = root;
                                let _publication = publication;
                                if let Err(e) = kv_checkpoint::save_system_includes(
                                    kv.as_deref(),
                                    &snapshot,
                                    path.as_path(),
                                ) {
                                    tracing::warn!(
                                        path = %path.display(),
                                        "system include cache write-through failed: {e}"
                                    );
                                }
                            })
                            .detach();
                        } else {
                            state.shutdown_completion.fail();
                        }
                    }
                }
            }
            (resolved, empty_discovery)
        }
    };
    let system_includes_ns = t_system_includes
        .map(|t| t.elapsed().as_nanos() as u64)
        .unwrap_or(0);

    // Watch system include directories
    let t_system_watch = want_rust_miss_profile.then(std::time::Instant::now);
    watch_directories(state, &system_includes).await;
    let system_watch_ns = t_system_watch
        .map(|t| t.elapsed().as_nanos() as u64)
        .unwrap_or(0);

    SystemIncludesOutcome {
        includes: system_includes,
        empty_discovery,
        system_includes_ns,
        system_watch_ns,
    }
}

/// Record an ambiguous C/C++ probe result. Repeated events deliberately stay
/// loud: they indicate an unhealthy wrapper, shim, or security product rather
/// than a one-time compiler property.
fn warn_empty_system_include_discovery(compiler: &NormalizedPath) {
    tracing::warn!(
        event = "system_include_discovery_empty",
        compiler = %compiler.display(),
        "compiler system-include discovery returned no complete search list; bypassing the compile cache and retrying discovery on the next request"
    );
    crate::core::lifecycle::write_event(
        crate::core::lifecycle::EVENT_SYSTEM_INCLUDE_DISCOVERY_EMPTY,
        serde_json::json!({
            "compiler": compiler.display().to_string(),
            "reason": "probe did not yield a complete system include search list",
        }),
    );
}

/// A complete C/C++ probe result proves the root set, even when it is empty.
fn discovery_result_is_cacheable(paths: Option<&[NormalizedPath]>) -> bool {
    paths.is_some()
}

fn parse_verbose_discovery(output: &std::process::Output) -> Option<Vec<NormalizedPath>> {
    if !output.status.success() {
        return None;
    }
    crate::depgraph::parse_system_include_output_checked(&String::from_utf8_lossy(&output.stderr))
}

async fn discover_system_include_paths(
    compiler: &NormalizedPath,
    lineage: &crate::daemon::lineage::Lineage,
    compiler_priority: CompilePriority,
    use_fast: bool,
) -> Option<Vec<NormalizedPath>> {
    let disc_args = if use_fast {
        crate::depgraph::discovery_args_fast()
    } else {
        crate::depgraph::discovery_args()
    };
    let output = run_discovery_command(compiler, &disc_args, lineage, compiler_priority).await;
    match output {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut paths = if use_fast {
                Some(crate::depgraph::parse_cc1_system_include_output(&stderr))
                    .filter(|paths| out.status.success() && !paths.is_empty())
            } else {
                parse_verbose_discovery(&out)
            };
            // Defensive fall-through: if the fast probe returned no paths
            // (e.g. an older clang that doesn't emit `-internal-isystem`
            // flags, or the binary detected as Clang turned out to be gcc
            // behind a clang symlink), retry with the slow `-v -E`
            // discovery. The cache memoizes the result either way.
            if use_fast && paths.is_none() {
                let slow_args = crate::depgraph::discovery_args();
                match run_discovery_command(compiler, &slow_args, lineage, compiler_priority).await
                {
                    Ok(out) => {
                        paths = parse_verbose_discovery(&out);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "failed to run fallback compiler for include discovery: {e}"
                        );
                    }
                }
            }
            // Minimal GCC installations can provide a working C frontend
            // (`cc1`) without the C++ frontend (`cc1plus`).  The canonical
            // C++ probe then produces no search list and used to force every
            // C compile down the uncached bypass.  Preserve the richer C++
            // roots when available, but recover the valid C roots otherwise.
            if paths.is_none() {
                let c_args = crate::depgraph::discovery_args_c();
                match run_discovery_command(compiler, &c_args, lineage, compiler_priority).await {
                    Ok(out) => {
                        paths = parse_verbose_discovery(&out);
                    }
                    Err(e) => {
                        tracing::warn!("failed to run C compiler for include discovery: {e}");
                    }
                }
            }
            paths
        }
        Err(e) => {
            tracing::warn!("failed to run compiler for include discovery: {e}");
            None
        }
    }
}

/// System include roots for Microsoft's `cl.exe`, read from `%INCLUDE%`.
///
/// Returns `None` for every other compiler, meaning "use the spawn-based
/// discovery path".
///
/// Issue #1530: `cl.exe` has no `-v -E` discovery mode. Probing it spawns a
/// compiler that rejects the C/C++-preprocessor flags and prints no
/// `#include <...> search starts here:` section, so the parse yields zero
/// paths. Under the issue #1167 guard that "process succeeded, zero paths"
/// result is a *degraded* probe, and the caller diverts the compile to the
/// uncached bypass. Because #1167 also (correctly) refuses to memoize an empty
/// result, the probe re-ran and the bypass re-fired on every single compile —
/// so an MSVC build cached nothing, ever.
///
/// `cl.exe` resolves `#include <...>` against `%INCLUDE%`, which `vcvars`
/// exports. Reading it from the forwarded client environment is both correct
/// and free, so `cl.exe` never spawns a discovery process at all.
///
/// The result is deliberately **not** memoized in the L1/L2 system-include
/// cache: `%INCLUDE%` is a property of the client shell (which `vcvars` ran,
/// for which architecture), not of the compiler binary, so a
/// per-compiler-path entry would leak one shell's roots into another's.
///
/// An absent or empty `INCLUDE` yields `Some(vec![])` — a *known* empty
/// result, not a degraded one. `cl.exe` genuinely has no other search roots,
/// and the miss path recovers the real header set from `/showIncludes`
/// regardless. Reporting it as degraded would resurrect the bypass this fixes.
///
/// `clang-cl` also classifies as [`crate::compiler::CompilerFamily::Msvc`],
/// but it *is* a clang driver and answers the probe, so it is excluded here
/// and keeps its discovered builtin header directory.
fn msvc_cl_system_includes(
    compiler: &str,
    client_env: Option<&[(String, String)]>,
) -> Option<Vec<NormalizedPath>> {
    if !crate::compiler::is_msvc_cl(compiler) {
        return None;
    }
    Some(
        client_env
            .map(crate::depgraph::msvc_system_includes_from_env)
            .unwrap_or_default(),
    )
}

async fn run_discovery_command(
    compiler: &NormalizedPath,
    args: &[&str],
    lineage: &crate::daemon::lineage::Lineage,
    compiler_priority: CompilePriority,
) -> std::io::Result<std::process::Output> {
    // An include probe changes the job type (`-###`, `-v -E`): it is an
    // internal scan (#2027). Its callers already fail open to the uncached
    // bypass when it yields nothing.
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let (builder, _response_file) = super::super::super::compiler_spawn::internal_scan_spawn(
        compiler.as_path(),
        crate::compiler::detect_family(&compiler.to_string_lossy()),
        &args,
        None,
        None,
    )?
    .into_parts();
    let builder = lineage.apply_to_async_builder(builder, None);
    crate::daemon::process::async_builder_output_with_priority_timeout(
        builder,
        compiler_priority,
        SYSTEM_INCLUDE_DISCOVERY_TIMEOUT,
        compiler.display().to_string(),
        crate::daemon::process::ProcessLiveness::configured(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicitly_empty_discovery_is_cacheable() {
        // #1879: Some(empty) now represents a complete, explicitly empty list.
        // #1167: None still represents a degraded probe and is not reusable.
        assert!(discovery_result_is_cacheable(Some(&[])));
        assert!(!discovery_result_is_cacheable(None));
    }

    #[test]
    fn nonempty_discovery_is_cacheable() {
        let paths = [NormalizedPath::new("/toolchain/include")];
        assert!(discovery_result_is_cacheable(Some(&paths)));
    }

    // ── Issue #1530: MSVC cl.exe takes its roots from %INCLUDE% ─────────

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn msvc_cl_reads_include_env_instead_of_probing() {
        let block = env(&[("INCLUDE", "C:\\VC\\include;C:\\Windows Kits\\10\\ucrt;")]);
        let includes = msvc_cl_system_includes(
            "C:\\VC\\Tools\\MSVC\\14.29.30133\\bin\\HostX64\\x64\\cl.EXE",
            Some(&block),
        )
        .expect("cl.exe must bypass the spawn-based probe");
        assert_eq!(
            includes,
            vec![
                NormalizedPath::new("C:\\VC\\include"),
                NormalizedPath::new("C:\\Windows Kits\\10\\ucrt"),
            ]
        );
    }

    #[test]
    fn msvc_cl_without_include_env_is_known_empty_not_degraded() {
        // The regression: a `Some(vec![])` here must NOT be reported as
        // `empty_discovery`, or every cl.exe compile takes the #1167
        // uncached bypass and the cache stays at zero artifacts forever.
        assert_eq!(msvc_cl_system_includes("cl.exe", Some(&[])), Some(vec![]));
        assert_eq!(msvc_cl_system_includes("cl", None), Some(vec![]));
    }

    #[test]
    fn clang_cl_still_uses_the_spawn_probe() {
        // clang-cl classifies as Msvc but is a real clang driver: it answers
        // `-v -E` and owns builtin headers that %INCLUDE% does not list.
        let block = env(&[("INCLUDE", "C:\\VC\\include")]);
        assert_eq!(
            msvc_cl_system_includes("C:\\LLVM\\bin\\clang-cl.exe", Some(&block)),
            None
        );
        assert_eq!(msvc_cl_system_includes("clang-cl", Some(&block)), None);
    }

    #[test]
    fn non_msvc_compilers_still_use_the_spawn_probe() {
        let block = env(&[("INCLUDE", "C:\\VC\\include")]);
        for compiler in ["gcc", "/usr/bin/clang++", "rustc", "cl-something"] {
            assert_eq!(msvc_cl_system_includes(compiler, Some(&block)), None);
        }
    }

    /// #1776: the first warm trial must not re-probe. Discovery runs once per
    /// compiler identity (path + mtime + size) and is reused by every later
    /// request; rewriting the binary is the only thing that invalidates it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequential_discovery_probes_once_per_compiler_identity() {
        if crate::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let include_dir = tmp.path().join("include");
        std::fs::create_dir_all(&include_dir).unwrap();
        let log = tmp.path().join("probes.log");
        let compiler = tmp.path().join("fake-avr-g++");
        let write_compiler = |pad: &str| {
            std::fs::write(
                &compiler,
                format!(
                    "#!/bin/sh\n# {pad}\necho \"$*\" >> '{log}'\n\
                     printf '#include <...> search starts here:\\n {inc}\\nEnd of search list.\\n' >&2\n",
                    log = log.display(),
                    inc = include_dir.display(),
                ),
            )
            .unwrap();
            crate::platform::fs::permissions::make_executable(&compiler).unwrap();
        };
        write_compiler("v1");

        let cache_dir = NormalizedPath::new(tmp.path().join("cache"));
        let server =
            DaemonServer::bind_with_cache_dir(&crate::ipc::unique_test_endpoint(), &cache_dir)
                .unwrap();
        let state = server.test_state_arc();
        let compiler_path = NormalizedPath::new(&compiler);
        let lineage = crate::daemon::lineage::Lineage::current(None, None);
        let probes = || std::fs::read_to_string(&log).unwrap().lines().count();
        let discover = || {
            discover_system_includes(
                &state,
                &compiler_path,
                &lineage,
                CompilePriority::Normal,
                false,
                None,
            )
        };

        for _ in 0..50 {
            assert_eq!(discover().await.includes.len(), 1);
        }
        assert_eq!(probes(), 1, "50 sequential requests must share one probe");

        // A different binary (size changes) must be re-probed, not served stale.
        write_compiler("version-two-is-longer");
        assert_eq!(discover().await.includes.len(), 1);
        assert_eq!(probes(), 2, "a rewritten compiler must invalidate the memo");
        for _ in 0..10 {
            discover().await;
        }
        assert_eq!(probes(), 2);
    }

    /// FastLED/fbuild#1466: a cold burst of compiles for one compiler must
    /// spawn the system-include probe once, not once per compile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_cold_discovery_probes_the_compiler_once() {
        // The fake compiler is a POSIX shell script.
        if crate::platform::host::is_windows() {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let include_dir = tmp.path().join("include");
        std::fs::create_dir_all(&include_dir).unwrap();
        let log = tmp.path().join("probes.log");
        // gcc-family name, so discovery takes the `-v -E` path. The sleep
        // keeps every concurrent request inside the probe window.
        let compiler = tmp.path().join("fake-avr-g++");
        std::fs::write(
            &compiler,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{log}'\nsleep 0.3\n\
                 printf '#include <...> search starts here:\\n {inc}\\nEnd of search list.\\n' >&2\n",
                log = log.display(),
                inc = include_dir.display(),
            ),
        )
        .unwrap();
        crate::platform::fs::permissions::make_executable(&compiler).unwrap();

        let cache_dir = NormalizedPath::new(tmp.path().join("cache"));
        let server =
            DaemonServer::bind_with_cache_dir(&crate::ipc::unique_test_endpoint(), &cache_dir)
                .unwrap();
        let state = server.test_state_arc();
        let compiler = NormalizedPath::new(&compiler);

        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let state = Arc::clone(&state);
            let compiler = compiler.clone();
            requests.spawn(async move {
                let lineage = crate::daemon::lineage::Lineage::current(None, None);
                discover_system_includes(
                    &state,
                    &compiler,
                    &lineage,
                    CompilePriority::Normal,
                    false,
                    None,
                )
                .await
            });
        }
        while let Some(outcome) = requests.join_next().await {
            let outcome = outcome.unwrap();
            assert_eq!(outcome.includes.len(), 1, "every request sees the roots");
            assert!(!outcome.empty_discovery);
        }
        let probes = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(
            probes, 1,
            "16 concurrent cold requests spawned {probes} probes"
        );
    }

    #[tokio::test]
    async fn known_empty_discovery_is_not_degraded_and_survives_daemon_restart() {
        if crate::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let compiler = tmp.path().join("fake-gcc");
        let probes = tmp.path().join("probes");
        std::fs::write(&compiler, format!(
            "#!/bin/sh\necho probe >> '{}'\necho '#include <...> search starts here:' >&2\necho 'End of search list.' >&2\n",
            probes.display())).unwrap();
        crate::platform::fs::permissions::make_executable(&compiler).unwrap();
        let compiler = NormalizedPath::new(compiler);
        let cache_dir = NormalizedPath::new(tmp.path().join("cache"));
        let lineage = crate::daemon::lineage::Lineage::current(None, None);
        for round in 0..2 {
            let server =
                DaemonServer::bind_with_cache_dir(&crate::ipc::unique_test_endpoint(), &cache_dir)
                    .unwrap();
            if round == 1 {
                let loader = server.system_includes_loader();
                tokio::task::spawn_blocking(move || loader.load_and_install())
                    .await
                    .unwrap();
            }
            let outcome = discover_system_includes(
                &server.state,
                &compiler,
                &lineage,
                CompilePriority::Normal,
                false,
                None,
            )
            .await;
            assert!(outcome.includes.is_empty());
            // This flag alone controls the bypass warning/lifecycle event.
            assert!(
                !outcome.empty_discovery,
                "a complete empty list must not warn or bypass"
            );
            assert_eq!(
                std::fs::read_to_string(&probes).unwrap().lines().count(),
                1,
                "the restarted daemon must reuse L2 without spawning a probe"
            );
            if round == 0 {
                let snapshot = server
                    .state
                    .system_includes
                    .with_for(STATE_TIMEOUT, |cache| cache.clone())
                    .await;
                let path = server.state.system_includes_cache_path.clone();
                tokio::task::spawn_blocking(move || snapshot.save_to_disk(path.as_path()))
                    .await
                    .unwrap()
                    .unwrap();
            }
            server.state.cache_root_lock.release();
        }
    }

    #[tokio::test]
    async fn failed_probe_cannot_confirm_empty_roots() {
        if crate::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let compiler = tmp.path().join("fake-gcc");
        std::fs::write(&compiler,
            "#!/bin/sh\necho '#include <...> search starts here:' >&2\necho 'End of search list.' >&2\nexit 1\n").unwrap();
        crate::platform::fs::permissions::make_executable(&compiler).unwrap();
        let lineage = crate::daemon::lineage::Lineage::current(None, None);
        let paths = discover_system_include_paths(
            &NormalizedPath::new(compiler),
            &lineage,
            CompilePriority::Normal,
            false,
        )
        .await;
        assert!(
            paths.is_none(),
            "nonzero exit cannot confirm an empty root set"
        );
    }

    #[tokio::test]
    async fn fast_probe_falls_back_to_confirmed_empty_verbose_list() {
        if crate::platform::host::is_windows() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let compiler = tmp.path().join("fake-clang");
        let probes = tmp.path().join("probes");
        std::fs::write(&compiler, format!(
            "#!/bin/sh\necho probe >> '{}'\necho '#include <...> search starts here:' >&2\necho 'End of search list.' >&2\n",
            probes.display())).unwrap();
        crate::platform::fs::permissions::make_executable(&compiler).unwrap();
        let lineage = crate::daemon::lineage::Lineage::current(None, None);
        let paths = discover_system_include_paths(
            &NormalizedPath::new(compiler),
            &lineage,
            CompilePriority::Normal,
            true,
        )
        .await;
        assert_eq!(paths, Some(Vec::new()));
        assert_eq!(
            std::fs::read_to_string(probes).unwrap().lines().count(),
            2,
            "fast then verbose, with no unnecessary C frontend fallback"
        );
    }
}

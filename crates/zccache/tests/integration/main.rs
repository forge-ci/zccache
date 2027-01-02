//! Unified integration test binary for `zccache` (RUST-037, zccache#2524).
//!
//! Consolidates the eight category executables (`cache_native`, `cache_rust`,
//! `cli`, `daemon_lifecycle`, `depgraph_fingerprint`, `perf`, `stress`, `wire`)
//! plus `cache_pre_prune` into a single linked integration test binary
//! alongside `perf_bench_test` (10 -> 2 integration binaries).
//!
//! Keeping source files in their category subdirectories via `#[path = ...]`
//! preserves every module path (`<module>::<test_name>`), every Nextest filter,
//! and every per-module `#![cfg(...)]` / `#![allow(...)]` inner attribute while
//! eliminating 8 redundant full-graph static links of `zccache`.

#![allow(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants,
    reason = "a wildcard in a test panics on an unexpected variant, so it cannot hide one"
)]

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/sccache.rs"]
mod sccache;

mod cache_pre_prune;

// --- cache_native ---
#[path = "../cache_native/compiler_arduino_ino.rs"]
mod compiler_arduino_ino;
#[path = "../cache_native/compiler_clang_cl_classification.rs"]
mod compiler_clang_cl_classification;
#[path = "../cache_native/compiler_response_file_expansion_test.rs"]
mod compiler_response_file_expansion_test;
#[path = "../cache_native/compiler_response_file_integration_test.rs"]
mod compiler_response_file_integration_test;
#[path = "../cache_native/compiler_response_file_parser_test.rs"]
mod compiler_response_file_parser_test;
#[path = "../cache_native/daemon_burst_link_test.rs"]
mod daemon_burst_link_test;
#[path = "../cache_native/daemon_dll_cache_test.rs"]
mod daemon_dll_cache_test;
#[path = "../cache_native/daemon_generic_exec_advanced_test.rs"]
mod daemon_generic_exec_advanced_test;
#[path = "../cache_native/daemon_generic_exec_test.rs"]
mod daemon_generic_exec_test;
#[path = "../cache_native/daemon_link_cache_test.rs"]
mod daemon_link_cache_test;
#[path = "../cache_native/daemon_msvc_cl_cache_test.rs"]
mod daemon_msvc_cl_cache_test;
#[path = "../cache_native/daemon_ninja_rebuild_direct_test.rs"]
mod daemon_ninja_rebuild_direct_test;
#[path = "../cache_native/daemon_ninja_rebuild_meson_test.rs"]
mod daemon_ninja_rebuild_meson_test;
#[path = "../cache_native/daemon_pch_cache_basic_test.rs"]
mod daemon_pch_cache_basic_test;
#[path = "../cache_native/daemon_pch_cache_invalidation_test.rs"]
mod daemon_pch_cache_invalidation_test;
#[path = "../cache_native/daemon_pch_gcc_implicit_test.rs"]
mod daemon_pch_gcc_implicit_test;
#[path = "../cache_native/daemon_pch_strict_replay_test.rs"]
mod daemon_pch_strict_replay_test;
#[path = "../cache_native/daemon_response_file_cache.rs"]
mod daemon_response_file_cache;
#[path = "../cache_native/link_bundle_integration_test.rs"]
mod link_bundle_integration_test;

// --- cache_rust ---
#[path = "../cache_rust/check_from_build.rs"]
mod check_from_build;
#[path = "../cache_rust/cow_mediated_contracts.rs"]
mod cow_mediated_contracts;
#[path = "../cache_rust/cow_readonly_cargo.rs"]
mod cow_readonly_cargo;
#[path = "../cache_rust/daemon_dylint_cache_test.rs"]
mod daemon_dylint_cache_test;
#[path = "../cache_rust/daemon_lint_config_cache_test.rs"]
mod daemon_lint_config_cache_test;
#[path = "../cache_rust/daemon_rustc_adversarial_concurrency_test.rs"]
mod daemon_rustc_adversarial_concurrency_test;
#[path = "../cache_rust/daemon_rustc_adversarial_corner_cases_test.rs"]
mod daemon_rustc_adversarial_corner_cases_test;
#[path = "../cache_rust/daemon_rustc_adversarial_mutations_test.rs"]
mod daemon_rustc_adversarial_mutations_test;
#[path = "../cache_rust/daemon_rustc_cache_basic_test.rs"]
mod daemon_rustc_cache_basic_test;
#[path = "../cache_rust/daemon_rustc_cache_path_remap_test.rs"]
mod daemon_rustc_cache_path_remap_test;
#[path = "../cache_rust/daemon_rustc_cache_worktree_test.rs"]
mod daemon_rustc_cache_worktree_test;
#[path = "../cache_rust/daemon_rustc_diagnostic_contract_test.rs"]
mod daemon_rustc_diagnostic_contract_test;
#[path = "../cache_rust/daemon_rustc_issue_210_async_populate_test.rs"]
mod daemon_rustc_issue_210_async_populate_test;
#[path = "../cache_rust/daemon_rustc_response_file_test.rs"]
mod daemon_rustc_response_file_test;
#[path = "../cache_rust/daemon_rustc_restore_test.rs"]
mod daemon_rustc_restore_test;
#[path = "../cache_rust/daemon_workspace_pin_747.rs"]
mod daemon_workspace_pin_747;
#[path = "../cache_rust/false_green_check.rs"]
mod false_green_check;
#[path = "../cache_rust/native_archive.rs"]
mod native_archive;
#[path = "../cache_rust/out_dir_external_target.rs"]
mod out_dir_external_target;
#[path = "../cache_rust/reflink_worktree_e2e.rs"]
mod reflink_worktree_e2e;
#[path = "../cache_rust/uncached_passthrough_remap.rs"]
mod uncached_passthrough_remap;

// --- cli ---
#[path = "../cli/ci_timeout_and_progress.rs"]
mod ci_timeout_and_progress;
#[path = "../cli/cli_cache_root.rs"]
mod cli_cache_root;
#[path = "../cli/cli_cli_crash_test.rs"]
mod cli_cli_crash_test;
#[path = "../cli/cli_daemon_start.rs"]
mod cli_daemon_start;
#[path = "../cli/cli_defender_exclusions.rs"]
mod cli_defender_exclusions;
#[path = "../cli/cli_fp_key.rs"]
mod cli_fp_key;
#[path = "../cli/cli_ino_convert.rs"]
mod cli_ino_convert;
#[path = "../cli/cli_installers.rs"]
mod cli_installers;
#[path = "../cli/cli_kv.rs"]
mod cli_kv;
#[path = "../cli/cli_materialization_mode.rs"]
mod cli_materialization_mode;
#[path = "../cli/cli_meson_configure_cache.rs"]
mod cli_meson_configure_cache;
#[path = "../cli/cli_no_spawn_guard.rs"]
mod cli_no_spawn_guard;
#[path = "../cli/cli_path_args.rs"]
mod cli_path_args;
#[path = "../cli/cli_probe_bypass_cwd.rs"]
mod cli_probe_bypass_cwd;
#[path = "../cli/cli_rust_plan_lifecycle.rs"]
mod cli_rust_plan_lifecycle;
#[path = "../cli/cli_session_end.rs"]
mod cli_session_end;
#[path = "../cli/cli_single_daemon_per_session.rs"]
mod cli_single_daemon_per_session;
#[path = "../cli/cli_wrapper_failure_boundaries.rs"]
mod cli_wrapper_failure_boundaries;
#[path = "../cli/cli_wrapper_passthrough.rs"]
mod cli_wrapper_passthrough;
#[path = "../cli/cli_wrapper_startup_budget.rs"]
mod cli_wrapper_startup_budget;
#[path = "../cli/formatter_api.rs"]
mod formatter_api;
#[path = "../cli/single_binary_distribution.rs"]
mod single_binary_distribution;

// --- daemon_lifecycle ---
#[path = "../daemon_lifecycle/daemon_cli_flow_test.rs"]
mod daemon_cli_flow_test;
#[path = "../daemon_lifecycle/daemon_crash_minidump_test.rs"]
mod daemon_crash_minidump_test;
#[path = "../daemon_lifecycle/daemon_cwd_release.rs"]
mod daemon_cwd_release;
#[path = "../daemon_lifecycle/daemon_endpoint_scoped_lock_test.rs"]
mod daemon_endpoint_scoped_lock_test;
#[path = "../daemon_lifecycle/daemon_exe_overwrite.rs"]
mod daemon_exe_overwrite;
#[path = "../daemon_lifecycle/daemon_exit_window_respawn_test.rs"]
mod daemon_exit_window_respawn_test;
#[path = "../daemon_lifecycle/daemon_idle_cpu_budget_test.rs"]
mod daemon_idle_cpu_budget_test;
#[path = "../daemon_lifecycle/daemon_integration_test.rs"]
mod daemon_integration_test;
#[path = "../daemon_lifecycle/daemon_lockfile_ownership_test.rs"]
mod daemon_lockfile_ownership_test;
#[path = "../daemon_lifecycle/daemon_scope_isolation_test.rs"]
mod daemon_scope_isolation_test;
#[path = "../daemon_lifecycle/daemon_session_stats_test.rs"]
mod daemon_session_stats_test;
#[path = "../daemon_lifecycle/daemon_spawn_lockfile_budget_test.rs"]
mod daemon_spawn_lockfile_budget_test;
#[path = "../daemon_lifecycle/daemon_spawn_storm_test.rs"]
mod daemon_spawn_storm_test;
#[path = "../daemon_lifecycle/daemon_stdio_detach.rs"]
mod daemon_stdio_detach;
#[path = "../daemon_lifecycle/daemon_stop_persistence_test.rs"]
mod daemon_stop_persistence_test;
#[path = "../daemon_lifecycle/daemon_tokio_console_test.rs"]
mod daemon_tokio_console_test;
#[path = "../daemon_lifecycle/embedded_service_test.rs"]
mod embedded_service_test;

// --- depgraph_fingerprint ---
#[path = "../depgraph_fingerprint/daemon_depgraph_persistence_test.rs"]
mod daemon_depgraph_persistence_test;
#[path = "../depgraph_fingerprint/daemon_depgraph_warm_classify_test.rs"]
mod daemon_depgraph_warm_classify_test;
#[path = "../depgraph_fingerprint/daemon_fingerprint_test.rs"]
mod daemon_fingerprint_test;
#[path = "../depgraph_fingerprint/daemon_lineage_propagation.rs"]
mod daemon_lineage_propagation;
#[path = "../depgraph_fingerprint/depgraph_depfile_integration_test.rs"]
mod depgraph_depfile_integration_test;
#[path = "../depgraph_fingerprint/depgraph_drift_detection_test.rs"]
mod depgraph_drift_detection_test;
#[path = "../depgraph_fingerprint/depgraph_no_rkyv_guard.rs"]
mod depgraph_no_rkyv_guard;
#[path = "../depgraph_fingerprint/depgraph_stress_adversarial_test.rs"]
mod depgraph_stress_adversarial_test;
#[path = "../depgraph_fingerprint/depgraph_stress_concurrent_test.rs"]
mod depgraph_stress_concurrent_test;
#[path = "../depgraph_fingerprint/depgraph_stress_integration_test.rs"]
mod depgraph_stress_integration_test;
#[path = "../depgraph_fingerprint/fingerprint_concurrent.rs"]
mod fingerprint_concurrent;
#[path = "../depgraph_fingerprint/fingerprint_edge_cases.rs"]
mod fingerprint_edge_cases;
#[path = "../depgraph_fingerprint/fingerprint_end_to_end.rs"]
mod fingerprint_end_to_end;
#[path = "../depgraph_fingerprint/fingerprint_glob_scan.rs"]
mod fingerprint_glob_scan;
#[path = "../depgraph_fingerprint/fingerprint_stress.rs"]
mod fingerprint_stress;
#[path = "../depgraph_fingerprint/symbols_stamp_roundtrip.rs"]
mod symbols_stamp_roundtrip;

// --- perf ---
#[path = "../perf/artifact_perf_index_durability_test.rs"]
mod artifact_perf_index_durability_test;
#[path = "../perf/daemon_cold_path_profile_test.rs"]
mod daemon_cold_path_profile_test;
#[path = "../perf/daemon_perf_artifact_fallback_test.rs"]
mod daemon_perf_artifact_fallback_test;
#[path = "../perf/daemon_perf_test.rs"]
mod daemon_perf_test;
#[path = "../perf/daemon_persist_pool_bench.rs"]
mod daemon_persist_pool_bench;
#[path = "../perf/daemon_profile_multi_test.rs"]
mod daemon_profile_multi_test;
#[path = "../perf/daemon_profile_test.rs"]
mod daemon_profile_test;
#[path = "../perf/fscache_persistence_perf_test.rs"]
mod fscache_persistence_perf_test;
#[path = "../perf/heap_profile_test.rs"]
mod heap_profile_test;
#[path = "../perf/inner_trace_file_test.rs"]
mod inner_trace_file_test;

// --- stress ---
#[path = "../stress/artifact_kv_stress.rs"]
mod artifact_kv_stress;
#[path = "../stress/compile_concurrency_gating.rs"]
mod compile_concurrency_gating;
#[path = "../stress/daemon_adversarial_corner_cases.rs"]
mod daemon_adversarial_corner_cases;
#[path = "../stress/daemon_adversarial_mutations.rs"]
mod daemon_adversarial_mutations;
#[path = "../stress/daemon_stress_compiler_test.rs"]
mod daemon_stress_compiler_test;
#[path = "../stress/daemon_stress_correctness_test.rs"]
mod daemon_stress_correctness_test;
#[path = "../stress/daemon_stress_edges_test.rs"]
mod daemon_stress_edges_test;
#[path = "../stress/daemon_watcher_adversarial.rs"]
mod daemon_watcher_adversarial;
#[path = "../stress/watcher_stress_test.rs"]
mod watcher_stress_test;

// --- wire ---
#[path = "../wire/daemon_wire_frame_v1_test.rs"]
mod daemon_wire_frame_v1_test;
#[path = "../wire/daemon_wire_perf_scaffold.rs"]
mod daemon_wire_perf_scaffold;
#[path = "../wire/daemon_wire_prost_roundtrip.rs"]
mod daemon_wire_prost_roundtrip;
#[path = "../wire/ipc_timeout.rs"]
mod ipc_timeout;

/// The one lock serializing every test in this binary that points the
/// process-global `ZCCACHE_CACHE_DIR` at its own root (#1648).
pub(crate) fn cache_env_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &LOCK
}

#[test]
fn workspace_integration_test_binary_budget_rust_037() {
    // RUST-037 (forge-ci/zccache#2524): every workspace crate must declare
    // <= 2 integration test binaries (`tests/*.rs` + `tests/*/main.rs`).
    let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/ parent of CARGO_MANIFEST_DIR");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(crates_dir).expect("read crates/") {
        let entry = entry.expect("crates/ entry");
        let tests_dir = entry.path().join("tests");
        if !tests_dir.is_dir() {
            continue;
        }
        let mut bins = Vec::new();
        for t in std::fs::read_dir(&tests_dir).expect("read tests/") {
            let t = t.expect("tests/ entry");
            let p = t.path();
            if p.is_file() && p.extension().is_some_and(|ext| ext == "rs") {
                bins.push(t.file_name().to_string_lossy().into_owned());
            } else if p.is_dir() && p.join("main.rs").is_file() {
                bins.push(format!("{}/main.rs", t.file_name().to_string_lossy()));
            }
        }
        if bins.len() > 2 {
            bins.sort();
            offenders.push(format!(
                "{}: {} integration binaries ({})",
                entry.file_name().to_string_lossy(),
                bins.len(),
                bins.join(", ")
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "RUST-037 violation (> 2 integration test binaries in a crate):\n{}",
        offenders.join("\n")
    );
}

// #2548: a module-local mutex cannot protect another fixture's daemon restart.
// Probe from another thread so this also models the #1648 libtest collision.
fn assert_cache_env_exclusive() {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            assert!(
                matches!(
                    cache_env_lock().try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ),
                "another fixture could replace the active cache root"
            );
        });
    });
}

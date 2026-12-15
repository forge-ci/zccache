//! A size-changing source edit after a passing `cargo test` must not let
//! `cargo check` replay the old success (#2002).

#![allow(clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use zccache_core::config::{CommandEnvExt as _, EnvKey};

const GOOD: &str = "#[test] fn ok() {}\n";
const BROKEN: &str = "pub fn broken() { missing_agent_fixture_symbol(); }\n";

/// Stops the fixture's daemon even when an assertion fails.
pub(super) struct Daemon<'a> {
    pub(super) envs: &'a [(EnvKey, PathBuf)],
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_zccache"))
            .arg("stop")
            .env_keys(self.envs)
            .output();
    }
}

pub(super) fn cargo(
    project: &Path,
    verb: &str,
    target: &Path,
    envs: &[(EnvKey, PathBuf)],
) -> Output {
    Command::new("soldr")
        // The cache root below is fixture-owned, not stale workspace state.
        .args(["--trust-inherited-soldr-env", "cargo", verb])
        .env_key(zccache_core::config::EnvKey::SoldrAllowUnpinned, "0")
        .env_key(zccache_core::config::EnvKey::SoldrPorcelain, "0")
        .env_remove_key(zccache_core::config::EnvKey::RustcWorkspaceWrapper)
        // Each fixture command models a new user invocation, not a recursive
        // Soldr front door inherited from the outer `soldr cargo test`.
        .env_remove_key(zccache_core::config::EnvKey::InSoldrPid)
        .env_remove_key(zccache_core::config::EnvKey::InSoldrRole)
        // The outer harness may build its experimental binary uncached;
        // that policy must not disable the cache exercised by this fixture.
        .env_remove_key(zccache_core::config::EnvKey::SoldrCacheEnabled)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheDisable)
        // Outer CI jobs (e.g. MSRV) export `RUSTFLAGS="-D warnings"`, which
        // would turn intentional fixture warnings into hard compile errors.
        .env_remove_key(zccache_core::config::EnvKey::Rustflags)
        .env_remove_key(zccache_core::config::EnvKey::CargoEncodedRustflags)
        .current_dir(project)
        .env_key(zccache_core::config::EnvKey::CargoTargetDir, target)
        .env_key(zccache_core::config::EnvKey::CargoTermColor, "never")
        .env_keys(envs)
        .output()
        .unwrap_or_else(|error| panic!("cargo {verb} failed to start: {error}"))
}

fn journal_outcomes(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read cache dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            journal_outcomes(&path, found);
        } else if path
            .file_name()
            .is_some_and(|n| n == "compile_journal.jsonl")
        {
            let text = std::fs::read_to_string(&path).expect("read journal");
            for line in text.lines().filter(|l| l.contains("agent_mutation_repro")) {
                let record: serde_json::Value = serde_json::from_str(line).expect("journal json");
                found.push(record["outcome"].as_str().expect("outcome").to_string());
            }
        }
    }
}

#[test]
#[ignore = "integration: builds a real crate through RUSTC_WRAPPER"]
fn edit_after_test_build_fails_check_like_uncached_control() {
    edit_after_test_build("check", "AUTO", "project", false);
}

#[test]
#[ignore = "integration: real Soldr/Cargo, watcher and materialization matrix"]
fn edit_after_test_build_matrix_without_watcher_delivery() {
    for verb in ["check", "build"] {
        for mode in ["LINK", "COPY"] {
            // The watcher ignores .cache components. No event can rescue the
            // freshness decision in those cells; ordinary paths race delivery.
            for project in ["project", ".cache/project"] {
                edit_after_test_build(verb, mode, project, true);
            }
        }
    }
}

fn edit_after_test_build(verb: &str, mode: &str, project_name: &str, prime: bool) {
    let fixture = tempfile::tempdir().expect("fixture");
    let project = fixture.path().join(project_name);
    let cache = fixture.path().join("cache");
    let target = project.join("target");
    std::fs::create_dir_all(project.join("src")).expect("create project");
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname='agent_mutation_repro'\nversion='0.1.0'\nedition='2021'\n",
    )
    .expect("manifest");
    std::fs::write(
        project.join("rust-toolchain.toml"),
        include_str!("../../../../rust-toolchain.toml"),
    )
    .expect("toolchain pin");
    let source = project.join("src/lib.rs");
    std::fs::write(&source, GOOD).expect("source");

    let zccache = env!("CARGO_BIN_EXE_zccache");
    let namespace = format!("i2002t-{}", std::process::id());
    let envs = [
        (EnvKey::SoldrRustcWrapper, PathBuf::from(zccache)),
        (EnvKey::SoldrZccacheMode, PathBuf::from(mode)),
        (EnvKey::ZccacheCacheDir, cache.clone()),
        (EnvKey::ZccacheDaemonNamespace, PathBuf::from(namespace)),
    ];
    let _daemon = Daemon { envs: &envs };

    let warm = cargo(&project, "test", &target, &envs);
    assert!(warm.status.success(), "warm test failed: {warm:?}");
    assert!(
        cache.is_dir(),
        "warm test did not use isolated cache: {warm:?}"
    );

    if prime {
        // Populate the selected path, then force Cargo to ask the cache again.
        // Require a hit before editing, including the ignored-watcher cells.
        let populate = cargo(&project, verb, &target, &envs);
        assert!(populate.status.success(), "populate failed: {populate:?}");
        let clean = cargo(&project, "clean", &target, &envs);
        assert!(clean.status.success(), "clean failed: {clean:?}");
        let replay = cargo(&project, verb, &target, &envs);
        assert!(replay.status.success(), "replay failed: {replay:?}");
        let mut outcomes = Vec::new();
        journal_outcomes(&cache, &mut outcomes);
        assert_eq!(
            outcomes.last().map(String::as_str),
            Some("hit"),
            "unchanged {verb}/{mode}/{project_name}: {outcomes:?}"
        );
    }

    // No sleep: ignored paths never deliver an event, ordinary paths race it.
    std::fs::write(&source, BROKEN).expect("edit");
    let checked = cargo(&project, verb, &target, &envs);
    let control = cargo(
        &project,
        verb,
        &fixture.path().join("control-target"),
        &[(EnvKey::SoldrRustcWrapper, PathBuf::from("none"))],
    );
    // Rustc may render native Windows separators in source locations.
    let stderr = String::from_utf8_lossy(&checked.stderr).replace('\\', "/");
    let control_stderr = String::from_utf8_lossy(&control.stderr).replace('\\', "/");
    assert_eq!(checked.status.code(), control.status.code(), "{stderr}");
    assert_eq!(checked.status.code(), Some(101), "false green: {stderr}");
    for needle in ["E0425", "missing_agent_fixture_symbol", "src/lib.rs"] {
        assert!(stderr.contains(needle), "missing {needle}: {stderr}");
        assert!(control_stderr.contains(needle));
    }

    let mut outcomes = Vec::new();
    journal_outcomes(&cache, &mut outcomes);
    assert_eq!(
        outcomes.last().map(String::as_str),
        Some("error"),
        "edited {verb}/{mode}/{project_name}: {outcomes:?}"
    );
    if !prime {
        // Preserve #2114's post-error recovery assertion as well as its
        // immediate test/edit/check sequence.
        std::fs::write(&source, GOOD).expect("restore");
        let clean = cargo(&project, "clean", &target, &envs);
        assert!(clean.status.success(), "clean failed: {clean:?}");
        let replay = cargo(&project, verb, &target, &envs);
        assert!(replay.status.success(), "replay failed: {replay:?}");
        outcomes.clear();
        journal_outcomes(&cache, &mut outcomes);
        assert_eq!(
            outcomes.last().map(String::as_str),
            Some("hit"),
            "{outcomes:?}"
        );
    }
}

//! zccache#2359: sibling checkouts whose `CARGO_TARGET_DIR` lies outside the
//! worktree must share crates that `include!` build-script output from
//! `OUT_DIR`, and every crate that depends on them.
//!
//! The root remap (`<worktree>=.`) covers an in-tree `target/`, but an
//! external target dir left the generated file's absolute path in the
//! `.rmeta`, the output-text proof failed, the unit stayed per-checkout, and
//! its dependents missed because their `--extern` inputs changed.

#![allow(clippy::expect_used, clippy::panic)]

use super::check_from_build::{channel, NIGHTLY, STABLE};
use super::false_green_check::{cargo, Daemon};
use std::path::{Path, PathBuf};
use zccache_core::config::EnvKey;

const UNITS: [&str; 3] = ["build_script_build", "outdirgen", "outdirapp"];

fn write(project: &Path, name: &str, contents: &str) {
    let path = project.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    std::fs::write(&path, contents).expect("fixture file");
}

/// Two-crate workspace: `outdirgen` has a build script that writes a Rust
/// file into `OUT_DIR` which the library `include!`s (the generated code also
/// carries a warning so diagnostics name the generated file); `outdirapp`
/// depends on it.
fn write_workspace(project: &Path, toolchain: &str) {
    write(
        project,
        "Cargo.toml",
        "[workspace]\nmembers=['outdirgen','outdirapp']\nresolver='2'\n",
    );
    write(project, "rust-toolchain.toml", toolchain);
    write(
        project,
        "outdirgen/Cargo.toml",
        "[package]\nname='outdirgen'\nversion='0.0.0'\nedition='2021'\n",
    );
    write(
        project,
        "outdirgen/build.rs",
        r#"
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(
        out.join("generated.rs"),
        "pub fn answer() -> u32 { let unused_generated = 1; 41 + 1 }\n",
    )
    .unwrap();
}
"#,
    );
    write(
        project,
        "outdirgen/src/lib.rs",
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n",
    );
    write(
        project,
        "outdirapp/Cargo.toml",
        "[package]\nname='outdirapp'\nversion='0.0.0'\nedition='2021'\n[dependencies]\noutdirgen={path='../outdirgen'}\n",
    );
    write(
        project,
        "outdirapp/src/main.rs",
        "fn main() { println!(\"{}\", outdirgen::answer()); }\n",
    );
    std::fs::create_dir_all(project.join(".git")).expect("fixture root marker");
}

/// `(crate name, outcome)` for every journalled compile of a fixture unit.
fn journal(dir: &Path, channel: &str, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).expect("cache directory") {
        let path = entry.expect("cache entry").path();
        if path.is_dir() {
            journal(&path, channel, found);
            continue;
        }
        if path
            .file_name()
            .is_none_or(|name| name != "compile_journal.jsonl")
        {
            continue;
        }
        for line in std::fs::read_to_string(&path).expect("journal").lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("journal row");
            let Some(args) = row["args"].as_array() else {
                continue;
            };
            let name = args
                .windows(2)
                .find(|pair| pair[0] == "--crate-name")
                .and_then(|pair| pair[1].as_str());
            if let Some(name) = name.filter(|name| UNITS.contains(name)) {
                let compiler = row["compiler"].as_str().expect("compiler");
                assert!(compiler.contains(channel), "{channel}: ran {compiler}");
                let outcome = row["outcome"].as_str().expect("outcome");
                found.push((name.to_owned(), outcome.to_owned()));
            }
        }
    }
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn external_target_out_dir_include_hits_every_unit_in_sibling_checkout() {
    // Only nightly Cargo passes `-Zembed-metadata=no`, so `outdirapp` links an
    // rlib whose metadata is a stub.
    for toolchain in [STABLE, NIGHTLY] {
        external_target_fixture(toolchain);
    }
}

fn external_target_fixture(toolchain: &str) {
    let fixture = tempfile::tempdir().expect("fixture");
    let cache = fixture.path().join("cache");
    let envs = [
        // The outer `soldr cargo test` exports its own toolchain, which would
        // override the fixture's file.
        (EnvKey::RustupToolchain, PathBuf::from(channel(toolchain))),
        (EnvKey::CargoNetOffline, PathBuf::from("true")),
        (
            EnvKey::SoldrRustcWrapper,
            PathBuf::from(env!("CARGO_BIN_EXE_zccache")),
        ),
        (EnvKey::ZccacheCacheDir, cache.clone()),
        (
            EnvKey::ZccacheDaemonNamespace,
            PathBuf::from(format!("i2359-{}", std::process::id())),
        ),
        (EnvKey::ZccachePathRemap, PathBuf::from("auto")),
    ];
    let _daemon = Daemon { envs: &envs };

    let mut outputs = Vec::new();
    for name in ["a", "b"] {
        let project = fixture.path().join(format!("checkout-{name}"));
        // Target dirs live beside the checkouts, never inside them.
        let target = fixture.path().join(format!("target-{name}"));
        write_workspace(&project, toolchain);
        let mut build_envs = envs.to_vec();
        // The outer Soldr test command may export the repository's root.
        build_envs.push((EnvKey::ZccacheWorktreeRoot, project.clone()));
        let build = cargo(&project, "build", &target, &build_envs);
        assert!(build.status.success(), "build {name}: {build:?}");
        let run = std::process::Command::new(
            target
                .join("debug")
                .join(format!("outdirapp{}", std::env::consts::EXE_SUFFIX)),
        )
        .output()
        .expect("fixture binary");
        assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "42");
        let mut rows = Vec::new();
        journal(&cache, channel(toolchain), &mut rows);
        outputs.push((target, build, rows));
    }

    let (target_a, _, rows_a) = &outputs[0];
    let (target_b, build_b, rows_b) = &outputs[1];
    assert_eq!(
        rows_a.len(),
        UNITS.len(),
        "A compiles each unit once: {rows_a:?}"
    );
    let b_rows = &rows_b[rows_a.len()..];
    assert_eq!(
        b_rows.len(),
        UNITS.len(),
        "B compiles each unit once: {rows_b:?}"
    );
    assert!(
        b_rows.iter().all(|(_, outcome)| outcome == "hit"),
        "sibling checkout with an external target dir must hit every unit \
         (A: {rows_a:?}, B: {b_rows:?})"
    );

    // The replayed warning from the generated file names B's real OUT_DIR.
    let stderr = String::from_utf8_lossy(&build_b.stderr).replace('\\', "/");
    let slash = |path: &Path| path.to_string_lossy().replace('\\', "/");
    assert!(stderr.contains("unused_generated"), "{stderr}");
    // Cargo 1.95 used `debug/build/outdirgen-<hash>/out/generated.rs`; Cargo 1.100+
    // uses the build-dir layout `debug/build/outdirgen/<hash>/out/generated.rs`.
    let out_dir_prefix_legacy = format!("{}/debug/build/outdirgen-", slash(target_b));
    let out_dir_prefix_build_dir = format!("{}/debug/build/outdirgen/", slash(target_b));
    assert!(
        stderr.contains(&out_dir_prefix_legacy) || stderr.contains(&out_dir_prefix_build_dir),
        "B's diagnostics must name B's OUT_DIR:\n{stderr}"
    );
    assert!(
        !stderr.contains(&slash(target_a)) && !stderr.contains("/zccache-out-dir"),
        "B's diagnostics must not leak A's OUT_DIR or the remap token:\n{stderr}"
    );
    fn find_outdirgen_depinfo(dir: &Path) -> Option<PathBuf> {
        for entry in std::fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            if path.is_dir() {
                if let Some(found) = find_outdirgen_depinfo(&path) {
                    return Some(found);
                }
                continue;
            }
            if path.extension().is_some_and(|ext| ext == "d")
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("outdirgen-"))
            {
                return Some(path);
            }
        }
        None
    }
    let depinfo = find_outdirgen_depinfo(&target_b.join("debug"))
        .map(|path| {
            std::fs::read_to_string(path)
                .expect("dep-info")
                .replace('\\', "/")
        })
        .expect("outdirgen dep-info");
    assert!(
        depinfo.contains(&slash(target_b)) && !depinfo.contains(&slash(target_a)),
        "B's dep-info must name B's OUT_DIR only:\n{depinfo}"
    );
}

//! Cargo compatibility acceptance for read-only COW materialization (#1039).

#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use zccache_core::config::CommandEnvExt as _;

#[test]
#[ignore = "integration: builds a real crate twice through RUSTC_WRAPPER"]
fn readonly_cache_hit_survives_cargo_clean() {
    let fixture = tempfile::tempdir().expect("fixture");
    let project = fixture.path().join("project");
    let cache = fixture.path().join("cache");
    std::fs::create_dir_all(project.join("src")).expect("create project");
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname='cow-clean'\nversion='0.1.0'\nedition='2021'\n",
    )
    .expect("manifest");
    std::fs::write(project.join("src/lib.rs"), "pub fn value() -> u32 { 42 }\n").expect("source");
    let zccache = env!("CARGO_BIN_EXE_zccache");
    // Drive the fixture with the Cargo that is running this test (the
    // Soldr-resolved toolchain Cargo), not a nested `soldr cargo`. This test
    // already runs beneath a Soldr front door; re-entering one from a child
    // is rejected by Soldr's default-on re-entrancy guard (soldr#2739), and
    // the fixture only needs Cargo + RUSTC_WRAPPER to exercise #1039.
    let cargo = zccache_core::config::EnvKey::Cargo
        .get_os()
        .unwrap_or_else(|| "cargo".into());
    let target_dir = project.join("target");

    let run = |verb: &str| {
        Command::new(&cargo)
            .arg(verb)
            .current_dir(&project)
            // `cargo clean` must only ever touch the fixture's own target.
            .env_key(zccache_core::config::EnvKey::CargoTargetDir, &target_dir)
            .env_key(zccache_core::config::EnvKey::RustcWrapper, zccache)
            .env_key(zccache_core::config::EnvKey::ZccacheCacheDir, &cache)
            .env_key(zccache_core::config::EnvKey::ZccacheCowReadonly, "1")
            .env_key(zccache_core::config::EnvKey::CargoTermColor, "never")
            .output()
            .unwrap_or_else(|error| panic!("cargo {verb} failed to start: {error}"))
    };
    for cycle in 0..2 {
        let build = run("build");
        assert!(
            build.status.success(),
            "cycle {cycle} build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let clean = run("clean");
        assert!(
            clean.status.success(),
            "cycle {cycle} cargo clean failed: {}",
            String::from_utf8_lossy(&clean.stderr)
        );
    }
    let _ = Command::new(zccache)
        .arg("stop")
        .env_key(zccache_core::config::EnvKey::ZccacheCacheDir, cache)
        .output();
}

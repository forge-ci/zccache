//! Executable-level contract for an invalid `ZCCACHE_MODE` (#1683, D4).
//!
//! The daemon resolves the mode per request and only logs an invalid value,
//! so the wrapper must reject it before dispatch: non-zero exit, the
//! variable named in the error, and the wrapped tool never run.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use zccache_core::config::CommandEnvExt as _;

fn binary_path(stem: &str) -> PathBuf {
    // Cargo does not keep test executables beside the binaries it builds.
    let mut path = std::path::Path::new(env!("CARGO_BIN_EXE_zccache"))
        .parent()
        .expect("binary directory")
        .to_path_buf();
    path.push(if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    });
    path
}

#[test]
#[ignore = "integration test: launches the wrapper binary"]
fn invalid_zccache_mode_fails_before_dispatch() {
    let zccache = binary_path("zccache");
    let echo_shim = binary_path("echo_shim");
    if !zccache.exists() || !echo_shim.exists() {
        eprintln!("skipping: required binaries are not built");
        return;
    }
    let cache_dir = tempfile::tempdir().expect("cache tempdir");
    let output = Command::new(&zccache)
        .arg(&echo_shim)
        .arg("7")
        .env_key(
            zccache_core::config::EnvKey::ZccacheCacheDir,
            cache_dir.path(),
        )
        .env_key(
            zccache_core::config::EnvKey::ZccacheDaemonNamespace,
            "invalid-materialization-mode",
        )
        .env_key(zccache_core::config::EnvKey::ZccacheNoSpawn, "1")
        .env_key(zccache_core::config::EnvKey::ZccacheMode, "hardlink")
        .env_remove_key(zccache_core::config::EnvKey::ZccacheDisable)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheProbeBypass)
        .env_remove_key(zccache_core::config::EnvKey::ZccacheEndpoint)
        .stdin(Stdio::null())
        .output()
        .expect("run wrapper");

    assert_eq!(
        output.status.code(),
        Some(125),
        "an invalid mode is a wrapper configuration error (#1797)"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid ZCCACHE_MODE value \"hardlink\""),
        "stderr must name the variable and value: {stderr}"
    );
    assert!(
        stderr.contains("AUTO, REFLINK_OR_LINK_OR_COPY, LINK, COPY, REFLINK"),
        "stderr must list the valid modes: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "the wrapped tool must not run: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

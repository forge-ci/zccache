//! zccache#2275 bug 2: a crate that depends on a proc-macro, built into a
//! second target directory.
//!
//! The proc-macro is a linked dylib. A second target directory either gets it
//! from the cache (identical bytes) or links it again, where a host linker
//! such as the NixOS wrapper embeds that target's `deps` directory as
//! `DT_RUNPATH`. Either way the dependent's key must not name the target
//! directory, or every proc-macro dependent misses across target dirs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::*;
use super::CacheDirEnvGuard;

fn rustc_path() -> PathBuf {
    zccache_core::config::EnvKey::Cargo
        .get_os()
        .map(|cargo| Path::new(&cargo).with_file_name("rustc"))
        .filter(|rustc| rustc.is_file())
        .or_else(|| crate::test_support::find_rustc().map(|rustc| rustc.into_path_buf()))
        .expect("this regression needs the running toolchain's rustc")
}

struct Registry {
    macro_src: PathBuf,
    user_src: PathBuf,
}

fn registry(parent: &Path) -> Registry {
    let root = parent.join("registry/src/index");
    let macro_src = root.join("demo-derive-1.0.0/src/lib.rs");
    let user_src = root.join("demo-user-1.0.0/src/lib.rs");
    for src in [&macro_src, &user_src] {
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    }
    std::fs::write(
        &macro_src,
        "extern crate proc_macro;\nuse proc_macro::TokenStream;\n\
         #[proc_macro]\npub fn same(input: TokenStream) -> TokenStream { input }\n",
    )
    .unwrap();
    std::fs::write(
        &user_src,
        "demo_derive::same!(pub fn value() -> u32 { 7 });\n",
    )
    .unwrap();
    Registry {
        macro_src,
        user_src,
    }
}

fn deps_dir(parent: &Path, target: &str) -> PathBuf {
    let deps = parent.join(target).join("debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    deps
}

fn macro_args(registry: &Registry, deps: &Path) -> Vec<String> {
    vec![
        "--crate-name".into(),
        "demo_derive".into(),
        "--edition=2021".into(),
        registry.macro_src.to_string_lossy().into_owned(),
        "--crate-type".into(),
        "proc-macro".into(),
        "--emit=dep-info,link".into(),
        "-C".into(),
        "prefer-dynamic".into(),
        "-C".into(),
        "metadata=d0d0".into(),
        "-C".into(),
        "extra-filename=-d0d0".into(),
        "--out-dir".into(),
        deps.to_string_lossy().into_owned(),
        "-L".into(),
        format!("dependency={}", deps.display()),
        "--extern".into(),
        "proc_macro".into(),
    ]
}

fn user_args(registry: &Registry, deps: &Path) -> Vec<String> {
    vec![
        "--crate-name".into(),
        "demo_user".into(),
        "--edition=2021".into(),
        registry.user_src.to_string_lossy().into_owned(),
        "--crate-type".into(),
        "lib".into(),
        "--emit=dep-info,metadata,link".into(),
        "-C".into(),
        "metadata=u5e7".into(),
        "-C".into(),
        "extra-filename=-u5e7".into(),
        "--out-dir".into(),
        deps.to_string_lossy().into_owned(),
        "-L".into(),
        format!("dependency={}", deps.display()),
        "--extern".into(),
        format!(
            "demo_derive={}",
            deps.join("libdemo_derive-d0d0.so").display()
        ),
    ]
}

fn env(src: &Path) -> Vec<(String, String)> {
    let manifest_dir = src.parent().unwrap().parent().unwrap();
    vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "CARGO_MANIFEST_DIR".to_string(),
            manifest_dir.to_string_lossy().into_owned(),
        ),
        ("CARGO_PKG_NAME".to_string(), "demo".to_string()),
        (
            "PATH".to_string(),
            zccache_core::config::EnvKey::Path.var().unwrap_or_default(),
        ),
    ]
}

async fn compile(
    state: &std::sync::Arc<SharedState>,
    rustc: &Path,
    args: Vec<String>,
    src: &Path,
) -> bool {
    let cwd = src.parent().unwrap().parent().unwrap();
    let response = handle_compile_ephemeral(
        state,
        std::process::id(),
        cwd,
        rustc,
        &args,
        cwd,
        Some(env(src)),
        Vec::new(),
    )
    .await;
    let cached = match response {
        Response::CompileResult {
            exit_code,
            cached,
            stderr,
            ..
        } => {
            assert_eq!(
                exit_code,
                0,
                "compile of {} failed: {}",
                src.display(),
                String::from_utf8_lossy(&stderr)
            );
            cached
        }
        other => panic!("expected CompileResult, got {other:?}"),
    };
    assert!(
        pending_writes::await_all(&state.pending_cache_writes, Duration::from_secs(30)).await,
        "the artifact must publish"
    );
    cached
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn proc_macro_dependent_hits_in_a_second_target_dir() {
    let rustc = rustc_path();
    let tmp = tempfile::tempdir().unwrap();
    let cache_root: crate::core::NormalizedPath = tmp.path().join("zccache-cache").into();
    let _env_lock = CacheDirEnvGuard::lock();
    let server =
        DaemonServer::bind_with_cache_dir(&crate::ipc::unique_test_endpoint(), &cache_root)
            .unwrap();
    let registry = registry(tmp.path());
    let first = deps_dir(tmp.path(), "lokr/target");
    let second = deps_dir(tmp.path(), "scratch/fresh-target-much-longer");
    let third = deps_dir(tmp.path(), "relinked/target");

    let state = &server.state;
    assert!(
        !compile(
            state,
            &rustc,
            macro_args(&registry, &first),
            &registry.macro_src
        )
        .await
    );
    assert!(
        !compile(
            state,
            &rustc,
            user_args(&registry, &first),
            &registry.user_src
        )
        .await
    );

    // The proc-macro itself hits, and so must its dependent.
    assert!(
        compile(
            state,
            &rustc,
            macro_args(&registry, &second),
            &registry.macro_src
        )
        .await
    );
    assert!(
        compile(
            state,
            &rustc,
            user_args(&registry, &second),
            &registry.user_src
        )
        .await,
        "a proc-macro dependent must hit in a second target dir"
    );

    // A proc-macro linked again outside the cache (its own DT_RUNPATH on a
    // NixOS-style linker) must still give the dependent a hit.
    // The daemon remaps the package directory (no `.git` above it) to `.`, so
    // the uncached link does the same, as a cargo build through it would.
    let package = registry.macro_src.parent().unwrap().parent().unwrap();
    let status = std::process::Command::new(&rustc)
        .arg("--remap-path-prefix")
        .arg(format!("{}=.", package.display()))
        .args(macro_args(&registry, &third))
        .current_dir(package)
        .status()
        .unwrap();
    assert!(status.success(), "direct proc-macro link failed");
    assert!(
        compile(
            state,
            &rustc,
            user_args(&registry, &third),
            &registry.user_src
        )
        .await,
        "a dependent of a freshly linked proc-macro must hit in a third target dir"
    );
}

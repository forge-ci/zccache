//! zccache#2275 bug 1: a cc-rs compile of registry sources into `OUT_DIR`.
//!
//! cc-rs runs the compiler from the package directory (a registry checkout
//! with no `.git`) and writes the object under the build script's `OUT_DIR`,
//! with `-I$OUT_DIR/...` for generated headers. Two target directories must
//! share the object; before the fix the key named each target's `OUT_DIR`
//! and every fresh `CARGO_TARGET_DIR` missed (libdbus-sys, 47 misses).

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::*;
use super::CacheDirEnvGuard;

struct Target {
    out_dir: PathBuf,
}

fn registry(parent: &Path) -> PathBuf {
    let package = parent.join("registry/src/index/libdemo-sys-0.2.7");
    std::fs::create_dir_all(package.join("vendor")).unwrap();
    std::fs::write(
        package.join("vendor/unit.c"),
        "#include \"config.h\"\nconst char *where(void) { return __FILE__; }\n\
         int value(void) { return DEMO_VALUE; }\n",
    )
    .unwrap();
    package
}

fn target(parent: &Path, name: &str, value: u32) -> Target {
    let out_dir = parent
        .join(name)
        .join("debug/build/libdemo-sys-0123456789abcdef/out");
    std::fs::create_dir_all(out_dir.join("include")).unwrap();
    std::fs::write(
        out_dir.join("include/config.h"),
        format!("#define DEMO_VALUE {value}\n"),
    )
    .unwrap();
    Target { out_dir }
}

fn cc_rs_args(package: &Path, target: &Target, extra: &[String]) -> Vec<String> {
    let mut args = vec![
        "-O0".to_string(),
        "-ffunction-sections".to_string(),
        "-fPIC".to_string(),
        "-g".to_string(),
        format!("-I{}", target.out_dir.join("include").display()),
        format!("-I{}", package.join("vendor").display()),
    ];
    args.extend(extra.iter().cloned());
    args.extend([
        "-o".to_string(),
        target
            .out_dir
            .join("0123abcd-unit.o")
            .to_string_lossy()
            .into_owned(),
        "-c".to_string(),
        package.join("vendor/unit.c").to_string_lossy().into_owned(),
    ]);
    args
}

async fn compile(
    state: &std::sync::Arc<SharedState>,
    cc: &Path,
    package: &Path,
    target: &Target,
    extra: &[String],
) -> bool {
    let env = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            target.out_dir.to_string_lossy().into_owned(),
        ),
    ];
    let response = handle_compile_ephemeral(
        state,
        std::process::id(),
        package,
        cc,
        &cc_rs_args(package, target, extra),
        package,
        Some(env),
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
                "compile into {} failed: {}",
                target.out_dir.display(),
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

fn object_names(target: &Target, path: &Path) -> bool {
    let object = std::fs::read(target.out_dir.join("0123abcd-unit.o")).unwrap();
    let needle = path.to_string_lossy();
    object
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn cc_rs_registry_compile_hits_in_a_second_target_dir() {
    let Some(cc) = crate::test_support::find_on_path("gcc") else {
        eprintln!("skipping: gcc is not on PATH");
        return;
    };
    let cc = cc.as_path();
    let tmp = tempfile::tempdir().unwrap();
    let cache_root: crate::core::NormalizedPath = tmp.path().join("zccache-cache").into();
    let _env_lock = CacheDirEnvGuard::lock();
    let server =
        DaemonServer::bind_with_cache_dir(&crate::ipc::unique_test_endpoint(), &cache_root)
            .unwrap();
    let package = registry(tmp.path());
    let first = target(tmp.path(), "lokr-target", 7);
    let second = target(tmp.path(), "scratch/fresh-target-longer", 7);

    assert!(!compile(&server.state, cc, &package, &first, &[]).await);
    assert!(
        compile(&server.state, cc, &package, &second, &[]).await,
        "the same registry unit compiled into a second target dir must hit"
    );
    assert!(
        !object_names(&second, &first.out_dir),
        "the restored object must not name the first target dir"
    );

    // A different generated header is a different input: it must miss.
    let third = target(tmp.path(), "third-target", 8);
    assert!(!compile(&server.state, cc, &package, &third, &[]).await);

    // An OUT_DIR baked into the object through a define stays keyed by value.
    let embed = |target: &Target| {
        vec![format!(
            "-DDEMO_OUT=\"{}\"",
            target.out_dir.to_string_lossy()
        )]
    };
    let fourth = target(tmp.path(), "fourth-target", 7);
    let fifth = target(tmp.path(), "fifth-target", 7);
    assert!(!compile(&server.state, cc, &package, &fourth, &embed(&fourth)).await);
    assert!(
        !compile(&server.state, cc, &package, &fifth, &embed(&fifth)).await,
        "a define carrying the OUT_DIR path must not be shared"
    );
}

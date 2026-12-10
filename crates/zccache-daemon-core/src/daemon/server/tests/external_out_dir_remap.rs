//! RED -> GREEN tests for `forge-ci/zccache#2359`: external `CARGO_TARGET_DIR`
//! `OUT_DIR` path remapping and `build/<pkg>/<hash>/out` layout support.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::*;
use super::bind_isolated_server;

fn find_rustc() -> Option<PathBuf> {
    crate::test_support::find_rustc().map(|p| p.as_path().to_path_buf())
}

fn write_file(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    std::fs::write(path, content).expect("write fixture");
}

#[test]
fn target_relative_out_dir_accepts_dash_and_slash_pkg_hash_layouts() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dash_out = temp
        .path()
        .join("ext-target-a/debug/build/my_dep-0123456789abcdef/out");
    let slash_out = temp
        .path()
        .join("ext-target-b/debug/build/my_dep/0123456789abcdef/out");
    let slash_out_c = temp
        .path()
        .join("ext-target-c/debug/build/my_dep/0123456789abcdef/out");

    let env_dash = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            dash_out.to_string_lossy().into_owned(),
        ),
    ];
    let env_slash_b = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            slash_out.to_string_lossy().into_owned(),
        ),
    ];
    let env_slash_c = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            slash_out_c.to_string_lossy().into_owned(),
        ),
    ];

    assert_eq!(
        root_relative_out_dir_value(Some(&env_dash), None).as_deref(),
        Some("zccache:target-relative-out-dir:v1:build/my_dep-0123456789abcdef/out")
    );
    assert_eq!(
        root_relative_out_dir_value(Some(&env_slash_b), None).as_deref(),
        Some("zccache:target-relative-out-dir:v1:build/my_dep/0123456789abcdef/out"),
        "build/<pkg>/<hash>/out layout must be recognized (#2359)"
    );
    assert_eq!(
        rebase_into_current_out_dir(&slash_out.join("gen/bindings.rs"), Some(&env_slash_c)),
        Some(NormalizedPath::new(slash_out_c.join("gen/bindings.rs"))),
        "rebase_into_current_out_dir must support build/<pkg>/<hash>/out (#2359)"
    );
}

#[test]
fn effective_compile_args_injects_external_out_dir_remap_without_user_remap() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("checkout-a");
    let root_norm = NormalizedPath::new(&root);
    let ext_out_a = temp
        .path()
        .join("target-a/debug/build/mycrate-0123456789abcdef/out");
    let ext_out_b = temp
        .path()
        .join("target-b/debug/build/mycrate-0123456789abcdef/out");
    let env_a = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            ext_out_a.to_string_lossy().into_owned(),
        ),
    ];
    let env_b = vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            ext_out_b.to_string_lossy().into_owned(),
        ),
    ];
    let base_args = vec![
        "--crate-name".to_string(),
        "mycrate".to_string(),
        "src/lib.rs".to_string(),
    ];

    let eff_a = effective_compile_args(
        base_args.clone(),
        Path::new("/usr/bin/rustc"),
        &root,
        Some(&root_norm),
        Some(&env_a),
    );
    let eff_b = effective_compile_args(
        base_args.clone(),
        Path::new("/usr/bin/rustc"),
        &root,
        Some(&root_norm),
        Some(&env_b),
    );

    let has_out_remap_a = eff_a.windows(2).any(|w| {
        w[0] == "--remap-path-prefix" && w[1].starts_with(&format!("{}=", ext_out_a.display()))
    });
    assert!(
        has_out_remap_a,
        "expected injected --remap-path-prefix for external OUT_DIR, got {eff_a:?}"
    );

    // Normalized remap values for A and B must match so context/request keys collide.
    let norm_a: Vec<String> = eff_a
        .iter()
        .map(|arg| normalize_request_arg(arg, Some(&root)))
        .collect();
    let norm_b: Vec<String> = eff_b
        .iter()
        .map(|arg| normalize_request_arg(arg, Some(&root)))
        .collect();
    // Compare remap values specifically (excluding raw arg positions if equal)
    let remaps_a: Vec<Option<String>> = eff_a
        .windows(2)
        .filter(|w| w[0] == "--remap-path-prefix")
        .map(|w| normalize_rust_remap_path_prefix_value_for_key(&w[1], Some(&root)))
        .collect();
    let remaps_b: Vec<Option<String>> = eff_b
        .windows(2)
        .filter(|w| w[0] == "--remap-path-prefix")
        .map(|w| normalize_rust_remap_path_prefix_value_for_key(&w[1], Some(&root)))
        .collect();
    assert_eq!(
        remaps_a, remaps_b,
        "normalized external OUT_DIR remaps must match across checkouts (norm_a={norm_a:?}, norm_b={norm_b:?})"
    );

    // When a user supplies their own --remap-path-prefix, do NOT inject an OUT_DIR remap.
    let mut user_args = vec!["--remap-path-prefix=/custom=/virt".to_string()];
    user_args.extend(base_args);
    let eff_user = effective_compile_args(
        user_args,
        Path::new("/usr/bin/rustc"),
        &root,
        Some(&root_norm),
        Some(&env_a),
    );
    let injected_with_user = eff_user
        .iter()
        .any(|arg| arg.contains(&ext_out_a.to_string_lossy().to_string()));
    assert!(
        !injected_with_user,
        "must not inject external OUT_DIR remap when user supplied --remap-path-prefix: {eff_user:?}"
    );
}

#[tokio::test]
async fn external_target_dir_out_dir_include_hits_and_embedded_env_stays_per_checkout() {
    let Some(rustc) = find_rustc() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let server = bind_isolated_server(temp.path());
    let state = Arc::clone(&server.state);
    state.dep_graph_load_complete.store(true, Ordering::Release);
    state.artifact_store_loaded.store(true, Ordering::Release);

    let build_one = |name: &str, lib_rs: &str, gen_rs: &str, crate_name: &str| {
        let root = temp.path().join(format!("worktree-{name}"));
        let ext_target = temp.path().join(format!("ext-target-{name}"));
        let deps = ext_target.join("debug/deps");
        let out_dir = ext_target.join(format!("debug/build/{crate_name}-0123456789abcdef/out"));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        write_file(&root.join("src/lib.rs"), lib_rs);
        write_file(&out_dir.join("gen.rs"), gen_rs);
        (root, deps, out_dir)
    };

    let run_rustc = |state: &Arc<SharedState>,
                     root: &Path,
                     deps: &Path,
                     out_dir: &Path,
                     crate_name: &str,
                     remap: bool| {
        let state = Arc::clone(state);
        let root = root.to_path_buf();
        let deps = deps.to_path_buf();
        let out_dir = out_dir.to_path_buf();
        let rustc = rustc.clone();
        let crate_name = crate_name.to_string();
        async move {
            let mut env = vec![
                (
                    "CARGO_MANIFEST_DIR".to_string(),
                    root.to_string_lossy().into_owned(),
                ),
                (
                    "OUT_DIR".to_string(),
                    out_dir.to_string_lossy().into_owned(),
                ),
            ];
            for key in [
                "HOME",
                "USERPROFILE",
                "PATH",
                "RUSTUP_HOME",
                "CARGO_HOME",
                "RUSTUP_TOOLCHAIN",
            ] {
                if let Ok(val) = std::env::var(key) {
                    env.push((key.to_string(), val));
                }
            }
            if remap {
                env.push(("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()));
            }
            let args = vec![
                "--crate-name".to_string(),
                crate_name.clone(),
                "--edition=2021".to_string(),
                root.join("src/lib.rs").to_string_lossy().into_owned(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--emit=dep-info,metadata,link".to_string(),
                "-C".to_string(),
                "debuginfo=2".to_string(),
                "-C".to_string(),
                "metadata=a1b2c3d4".to_string(),
                "-C".to_string(),
                "extra-filename=-a1b2c3d4".to_string(),
                "--out-dir".to_string(),
                deps.to_string_lossy().into_owned(),
                "-L".to_string(),
                format!("dependency={}", deps.display()),
            ];
            handle_compile_ephemeral(
                &state,
                std::process::id(),
                &root,
                &rustc,
                &args,
                &root,
                Some(env),
                Vec::new(),
            )
            .await
        }
    };

    // 1. Crate that only uses OUT_DIR via include!(...) + emits a warning from gen.rs.
    let include_lib = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n";
    let include_gen = "pub fn answer() -> u32 { let unused_var = 42; 7 }\n";
    let (root_a, deps_a, out_a) = build_one("a-inc", include_lib, include_gen, "inc_demo");
    let (root_b, deps_b, out_b) = build_one("b-inc", include_lib, include_gen, "inc_demo");

    let resp_a = run_rustc(&state, &root_a, &deps_a, &out_a, "inc_demo", true).await;
    let Response::CompileResult {
        exit_code: exit_a,
        cached: cached_a,
        stderr: stderr_a,
        ..
    } = resp_a
    else {
        panic!("expected CompileResult for A");
    };
    assert_eq!(
        exit_a,
        0,
        "A failed: {}",
        String::from_utf8_lossy(&stderr_a)
    );
    assert!(!cached_a, "first compile must be a miss");
    let stderr_a_str = String::from_utf8_lossy(&stderr_a);
    assert!(
        stderr_a_str.contains(&out_a.to_string_lossy().to_string()),
        "miss diagnostics must show A's physical OUT_DIR (un-mapped), got:\n{stderr_a_str}"
    );

    let _ = pending_writes::await_all(&state.pending_cache_writes, Duration::from_secs(10)).await;

    let resp_b = run_rustc(&state, &root_b, &deps_b, &out_b, "inc_demo", true).await;
    let Response::CompileResult {
        exit_code: exit_b,
        cached: cached_b,
        stderr: stderr_b,
        ..
    } = resp_b
    else {
        panic!("expected CompileResult for B");
    };
    assert_eq!(
        exit_b,
        0,
        "B failed: {}",
        String::from_utf8_lossy(&stderr_b)
    );
    assert!(
        cached_b,
        "external CARGO_TARGET_DIR crate with debuginfo=2 and include!(OUT_DIR) MUST hit in worktree B (#2359)"
    );
    let stderr_b_str = String::from_utf8_lossy(&stderr_b);
    assert!(
        stderr_b_str.contains(&out_b.to_string_lossy().to_string())
            && !stderr_b_str.contains(&out_a.to_string_lossy().to_string()),
        "hit diagnostics must un-map token to B's physical OUT_DIR without leaking A:\n{stderr_b_str}"
    );
    let dep_b = std::fs::read_to_string(deps_b.join("inc_demo-a1b2c3d4.d")).expect("depfile B");
    assert!(
        dep_b.contains(&out_b.to_string_lossy().to_string())
            && !dep_b.contains(&out_a.to_string_lossy().to_string()),
        "dep-info B must reference B's OUT_DIR only:\n{dep_b}"
    );

    // 2. Control crate embedding env!("OUT_DIR") as a string literal must STAY per-checkout.
    let embed_lib = "pub const EMBEDDED: &str = env!(\"OUT_DIR\");\n";
    let (eroot_a, edeps_a, eout_a) = build_one("a-emb", embed_lib, "", "emb_demo");
    let (eroot_b, edeps_b, eout_b) = build_one("b-emb", embed_lib, "", "emb_demo");

    let eresp_a = run_rustc(&state, &eroot_a, &edeps_a, &eout_a, "emb_demo", true).await;
    assert!(matches!(
        eresp_a,
        Response::CompileResult {
            exit_code: 0,
            cached: false,
            ..
        }
    ));
    let _ = pending_writes::await_all(&state.pending_cache_writes, Duration::from_secs(10)).await;

    let eresp_b = run_rustc(&state, &eroot_b, &edeps_b, &eout_b, "emb_demo", true).await;
    let Response::CompileResult {
        exit_code: eexit_b,
        cached: ecached_b,
        ..
    } = eresp_b
    else {
        panic!("expected CompileResult for control B");
    };
    assert_eq!(eexit_b, 0);
    assert!(
        !ecached_b,
        "crate embedding env!(\"OUT_DIR\") must NOT hit across checkouts (#2359 safety proof)"
    );
    let rlib_b = std::fs::read(edeps_b.join("libemb_demo-a1b2c3d4.rlib")).expect("rlib B");
    let needle_b = eout_b.to_string_lossy();
    let needle_a = eout_a.to_string_lossy();
    assert!(
        memchr::memmem::find(&rlib_b, needle_b.as_bytes()).is_some(),
        "control rlib B must embed B's OUT_DIR"
    );
    assert!(
        memchr::memmem::find(&rlib_b, needle_a.as_bytes()).is_none(),
        "control rlib B must NOT embed A's OUT_DIR"
    );
}

#[tokio::test]
#[ignore = "perf: explicit execution only"]
async fn perf_external_target_out_dir_hit_beats_cold_recompile() {
    let Some(rustc) = find_rustc() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let server = bind_isolated_server(temp.path());
    let state = Arc::clone(&server.state);
    state.dep_graph_load_complete.store(true, Ordering::Release);
    state.artifact_store_loaded.store(true, Ordering::Release);

    let mut gen_code = String::new();
    for i in 0..250 {
        gen_code.push_str(&format!(
            "pub fn f_{i}(x: u64) -> u64 {{ x.wrapping_mul({i} + 3).wrapping_add({i}) }}\n"
        ));
    }
    let lib_code = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n";

    let setup = |label: &str| {
        let root = temp.path().join(format!("wt-{label}"));
        let target = temp.path().join(format!("ext-tgt-{label}"));
        let deps = target.join("debug/deps");
        let out_dir = target.join("debug/build/perf_inc-0123456789abcdef/out");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        write_file(&root.join("src/lib.rs"), lib_code);
        write_file(&out_dir.join("gen.rs"), &gen_code);
        (root, deps, out_dir)
    };

    let (root_a, deps_a, out_a) = setup("a");
    let (root_b, deps_b, out_b) = setup("b");
    let (root_c, deps_c, out_c) = setup("c");

    let run = |root: &Path, deps: &Path, out_dir: &Path, remap: bool| {
        let state = Arc::clone(&state);
        let root = root.to_path_buf();
        let deps = deps.to_path_buf();
        let out_dir = out_dir.to_path_buf();
        let rustc = rustc.clone();
        async move {
            let mut env = vec![
                (
                    "CARGO_MANIFEST_DIR".to_string(),
                    root.to_string_lossy().into_owned(),
                ),
                (
                    "OUT_DIR".to_string(),
                    out_dir.to_string_lossy().into_owned(),
                ),
            ];
            for key in [
                "HOME",
                "USERPROFILE",
                "PATH",
                "RUSTUP_HOME",
                "CARGO_HOME",
                "RUSTUP_TOOLCHAIN",
            ] {
                if let Ok(val) = std::env::var(key) {
                    env.push((key.to_string(), val));
                }
            }
            if remap {
                env.push(("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()));
            }
            let args = vec![
                "--crate-name".to_string(),
                "perf_inc".to_string(),
                "--edition=2021".to_string(),
                root.join("src/lib.rs").to_string_lossy().into_owned(),
                "--crate-type".to_string(),
                "lib".to_string(),
                "--emit=dep-info,metadata,link".to_string(),
                "-C".to_string(),
                "debuginfo=2".to_string(),
                "-C".to_string(),
                "metadata=deadbeef".to_string(),
                "-C".to_string(),
                "extra-filename=-deadbeef".to_string(),
                "--out-dir".to_string(),
                deps.to_string_lossy().into_owned(),
            ];
            handle_compile_ephemeral(
                &state,
                std::process::id(),
                &root,
                &rustc,
                &args,
                &root,
                Some(env),
                Vec::new(),
            )
            .await
        }
    };

    // Prime A with remap enabled.
    let resp_a = run(&root_a, &deps_a, &out_a, true).await;
    assert!(matches!(
        resp_a,
        Response::CompileResult { exit_code: 0, .. }
    ));
    let _ = pending_writes::await_all(&state.pending_cache_writes, Duration::from_secs(10)).await;

    // Baseline (remap off in C -> cold recompile).
    let t_cold = Instant::now();
    let resp_c = run(&root_c, &deps_c, &out_c, false).await;
    let cold_ns = t_cold.elapsed().as_nanos() as u64;
    assert!(matches!(
        resp_c,
        Response::CompileResult {
            exit_code: 0,
            cached: false,
            ..
        }
    ));

    // Remap on in B -> cache hit!
    let t_hit = Instant::now();
    let resp_b = run(&root_b, &deps_b, &out_b, true).await;
    let hit_ns = t_hit.elapsed().as_nanos() as u64;
    assert!(matches!(
        resp_b,
        Response::CompileResult {
            exit_code: 0,
            cached: true,
            ..
        }
    ));

    let speedup = (cold_ns as f64) / (hit_ns.max(1) as f64);
    eprintln!(
        "[perf #2359] external OUT_DIR cold_ns={cold_ns} hit_ns={hit_ns} speedup={speedup:.2}x"
    );
    assert!(
        hit_ns < cold_ns,
        "external OUT_DIR hit ({hit_ns}ns) must beat cold recompile ({cold_ns}ns)"
    );
}

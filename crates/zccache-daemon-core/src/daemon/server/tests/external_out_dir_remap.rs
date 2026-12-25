//! Unit tests for the external `OUT_DIR` remap (zccache#2359).
//!
//! A Cargo `OUT_DIR` outside the remapped worktree root gets its own
//! `--remap-path-prefix=<OUT_DIR>=/zccache-out-dir/<build/...>/out`, keyed by
//! the checkout-independent destination, and the destination is mapped back
//! to the physical `OUT_DIR` in diagnostics. The Cargo-driven RED -> GREEN
//! proof is `cache_rust::out_dir_external_target`.

use std::path::{Path, PathBuf};

use super::super::*;

fn env_with_out_dir(out_dir: &Path) -> Vec<(String, String)> {
    vec![
        ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        (
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        ),
    ]
}

fn abs(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(format!("C:{}", path.replace('/', "\\")))
    } else {
        PathBuf::from(path)
    }
}

fn remap_values(args: &[String]) -> Vec<&str> {
    args.windows(2)
        .filter(|pair| pair[0] == "--remap-path-prefix")
        .map(|pair| pair[1].as_str())
        .collect()
}

#[test]
fn target_relative_suffix_accepts_both_cargo_layouts() {
    assert_eq!(
        target_relative_out_dir_suffix(&abs("/t/debug/build/gen-0123456789abcdef/out")).as_deref(),
        Some("build/gen-0123456789abcdef/out")
    );
    assert_eq!(
        target_relative_out_dir_suffix(&abs("/t/debug/build/gen/0123456789abcdef/out")).as_deref(),
        Some("build/gen/0123456789abcdef/out"),
        "Cargo's build-dir layout build/<pkg>/<hash>/out (#2359)"
    );
    for rejected in [
        "/t/debug/build/gen-0123/out",
        "/t/debug/build/gen/0123/out",
        "/t/debug/notbuild/gen/0123456789abcdef/out",
        "/t/debug/build/gen-0123456789abcdef/gen",
    ] {
        assert_eq!(
            target_relative_out_dir_suffix(&abs(rejected)),
            None,
            "{rejected}"
        );
    }
}

#[test]
fn rebase_into_current_out_dir_accepts_build_dir_layout() {
    let old = abs("/target-a/debug/build/gen/0123456789abcdef/out");
    let current = abs("/target-b/debug/build/gen/0123456789abcdef/out");
    assert_eq!(
        rebase_into_current_out_dir(&old.join("generated.rs"), Some(&env_with_out_dir(&current))),
        Some(NormalizedPath::new(current.join("generated.rs")))
    );
}

#[test]
fn external_out_dir_remap_is_injected_and_keys_match_across_checkouts() {
    let mut keyed = Vec::new();
    for name in ["a", "b-longer"] {
        let root = abs(&format!("/checkout-{name}"));
        let out_dir = abs(&format!(
            "/target-{name}/debug/build/gen-0123456789abcdef/out"
        ));
        let env = env_with_out_dir(&out_dir);
        let args = effective_compile_args(
            vec!["src/lib.rs".to_string()],
            Path::new("rustc"),
            &root,
            Some(&NormalizedPath::new(&root)),
            Some(&env),
        );
        let remaps = remap_values(&args);
        let expected = format!(
            "{}=/zccache-out-dir/build/gen-0123456789abcdef/out",
            out_dir.display()
        );
        assert_eq!(
            remaps,
            [format!("{}=.", root.display()).as_str(), expected.as_str()],
            "{args:?}"
        );
        keyed.push(normalize_rust_remap_path_prefix_value_for_key(
            &expected,
            Some(&root),
        ));
        let fingerprint = request_fingerprint(Path::new("rustc"), &args, &root, Some(&root), None);
        keyed.push(Some(fingerprint.to_hex()));
    }
    assert_eq!(
        keyed[0], keyed[2],
        "remap key value must not name the target dir"
    );
    assert_eq!(
        keyed[1], keyed[3],
        "request fingerprint must not name the target dir"
    );
}

#[test]
fn external_out_dir_remap_skips_in_root_and_overlapping_user_remaps() {
    let root = abs("/checkout");
    let root_norm = NormalizedPath::new(&root);
    let inside = root.join("target/debug/build/gen-0123456789abcdef/out");
    let outside = abs("/ext/debug/build/gen-0123456789abcdef/out");

    let args = effective_compile_args(
        Vec::new(),
        Path::new("rustc"),
        &root,
        Some(&root_norm),
        Some(&env_with_out_dir(&inside)),
    );
    assert_eq!(
        remap_values(&args).len(),
        1,
        "in-root OUT_DIR is covered: {args:?}"
    );

    for user in [abs("/ext"), outside.clone(), outside.join("nested")] {
        let user_arg = format!("--remap-path-prefix={}=/mine", user.display());
        let args = effective_compile_args(
            vec![user_arg.clone()],
            Path::new("rustc"),
            &root,
            Some(&root_norm),
            Some(&env_with_out_dir(&outside)),
        );
        assert!(
            !args.iter().any(|arg| arg.contains("/zccache-out-dir")),
            "overlapping user remap {user_arg} decides the spelling: {args:?}"
        );
    }

    let unrelated = format!(
        "--remap-path-prefix={}=/cargo",
        abs("/home/me/.cargo").display()
    );
    let args = effective_compile_args(
        vec![unrelated],
        Path::new("rustc"),
        &root,
        Some(&root_norm),
        Some(&env_with_out_dir(&outside)),
    );
    assert!(
        args.iter().any(|arg| arg.contains("/zccache-out-dir")),
        "an unrelated user remap keeps the OUT_DIR remap: {args:?}"
    );
}

#[test]
fn unmap_restores_physical_out_dir_in_text_and_json_diagnostics() {
    let destination = "/zccache-out-dir/build/gen-0123456789abcdef/out";
    let physical = r"C:\t\build\gen-0123456789abcdef\out";
    let input = format!(
        "warning: unused\n --> {destination}/generated.rs:1:1\n{{\"file_name\":\"{destination}\\\\generated.rs\"}}\n"
    );
    let output =
        unmap_path_prefix(input.as_bytes(), destination, physical).expect("destination present");
    let output = String::from_utf8(output).expect("utf8");
    assert_eq!(
        output,
        "warning: unused\n --> C:\\t\\build\\gen-0123456789abcdef\\out/generated.rs:1:1\n\
         {\"file_name\":\"C:\\\\t\\\\build\\\\gen-0123456789abcdef\\\\out\\\\generated.rs\"}\n"
    );
    serde_json::from_str::<serde_json::Value>(output.lines().nth(2).expect("json line"))
        .expect("JSON diagnostics stay valid");
    assert_eq!(
        unmap_path_prefix(b"no match\n", destination, physical),
        None
    );
}

#[test]
fn unmap_matches_whole_components_only() {
    let unmap = |text: &str| {
        unmap_path_prefix(text.as_bytes(), "./target/out", "/w/target/out")
            .map(|bytes| String::from_utf8(bytes).expect("utf8"))
    };
    assert_eq!(
        unmap("\x1b[0m./target/out/g.rs:1:1\n{\"file_name\":\"./target/out/g.rs\"}\n").as_deref(),
        Some("\x1b[0m/w/target/out/g.rs:1:1\n{\"file_name\":\"/w/target/out/g.rs\"}\n")
    );
    for other in [
        "../target/out/g.rs",
        "./target/outer/g.rs",
        "a/./target/out",
    ] {
        assert_eq!(unmap(other), None, "{other}");
    }
    // Windows separators are escaped in JSON and plain in text.
    let (mapped, physical) = (r".\target\out", r"C:\w\target\out");
    let output = unmap_path_prefix(
        b" --> .\\target\\out\\g.rs\n{\"file_name\":\".\\\\target\\\\out\\\\g.rs\"}\n",
        mapped,
        physical,
    )
    .expect("both spellings");
    assert_eq!(
        String::from_utf8(output).expect("utf8"),
        " --> C:\\w\\target\\out\\g.rs\n{\"file_name\":\"C:\\\\w\\\\target\\\\out\\\\g.rs\"}\n"
    );
}

//! Which refused compiles carry the injected remap, and where it goes.

use super::*;

const LIB: [&str; 6] = [
    "--crate-name",
    "a",
    "--crate-type",
    "lib",
    "src/lib.rs",
    "-ldl",
];

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_string()).collect()
}

fn root() -> NormalizedPath {
    std::env::temp_dir().join("checkout").into()
}

fn root_remap() -> [String; 2] {
    [
        "--remap-path-prefix".to_string(),
        format!("{}=.", root().to_string_lossy()),
    ]
}

/// The invocation for `raw` whose response files expand to `expanded`.
fn invocation(
    compiler: &str,
    raw: &[String],
    expanded: Vec<String>,
    env: &[(&str, &str)],
) -> (Vec<String>, Option<(String, String)>) {
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    let (compiler, root) = (Path::new(compiler), root());
    let expanded_len = expanded.len();
    let effective =
        effective_compile_args(expanded, compiler, root.as_path(), Some(&root), Some(&env));
    let result = Passthrough::new(raw, &effective, effective.len() - expanded_len).invocation(
        compiler,
        root.as_path(),
        Some(&env),
    );
    (result.args.into_owned(), result.out_dir)
}

const AUTO: (&str, &str) = ("ZCCACHE_PATH_REMAP", "auto");

#[test]
fn refused_library_gets_the_root_remap_and_maps_out_dir_back() {
    let raw = strings(&LIB);
    let out_dir = root().join("target/debug/build/a-0123456789abcdef/out");
    let physical = out_dir.to_string_lossy().into_owned();
    let (args, mapped) = invocation("rustc", &raw, raw.clone(), &[AUTO, ("OUT_DIR", &physical)]);
    assert_eq!(args, [root_remap().as_slice(), &raw].concat());
    let (mapped, back) = mapped.expect("in-root OUT_DIR");
    assert_eq!(back, physical);
    assert_eq!(
        mapped.replace('\\', "/"),
        "./target/debug/build/a-0123456789abcdef/out"
    );
}

#[test]
fn remap_opt_outs_leave_the_request_alone() {
    let raw = strings(&LIB);
    for env in [&[][..], &[("ZCCACHE_PATH_REMAP", "off")][..]] {
        assert_eq!(
            invocation("rustc", &raw, raw.clone(), env),
            (raw.clone(), None)
        );
    }
    // A user remap of the same root wins, also when only an argfile names it.
    let own = [strings(&LIB), root_remap().to_vec()].concat();
    assert_eq!(
        invocation("rustc", &own, own.clone(), &[AUTO]),
        (own.clone(), None)
    );
    let argfile = strings(&["@args"]);
    assert_eq!(
        invocation("rustc", &argfile, own, &[AUTO]),
        (argfile.clone(), None)
    );
}

#[test]
fn argfile_is_forwarded_unexpanded() {
    let raw = strings(&["@args"]);
    let (args, _) = invocation("rustc", &raw, strings(&LIB), &[AUTO]);
    assert_eq!(args, [root_remap().as_slice(), &raw].concat());
}

#[test]
fn workspace_wrapper_keeps_the_inner_rustc_first() {
    for driver in ["clippy-driver", "dylint-driver"] {
        let raw = [strings(&["/toolchain/bin/rustc"]), strings(&LIB)].concat();
        let (args, _) = invocation(driver, &raw, raw.clone(), &[AUTO]);
        assert_eq!(
            args,
            [&raw[..1], root_remap().as_slice(), &raw[1..]].concat(),
            "{driver}"
        );
    }
    let (args, _) = invocation("clippy-driver", &strings(&LIB), strings(&LIB), &[AUTO]);
    assert_eq!(args, [root_remap().to_vec(), strings(&LIB)].concat());
}

#[test]
fn units_without_rust_dependents_run_as_requested() {
    for args in [
        &[][..],
        &["-vV"][..],
        &["--print=cfg"][..],
        &["--crate-type", "bin", "src/main.rs"][..],
        &["--crate-type", "cdylib", "src/lib.rs"][..],
        &["--crate-type", "lib", "--test", "src/lib.rs"][..],
    ] {
        let raw = strings(args);
        assert_eq!(
            invocation("rustc", &raw, raw.clone(), &[AUTO]),
            (raw.clone(), None)
        );
    }
}

#[test]
fn c_passthrough_is_unchanged() {
    let raw = strings(&["-c", "a.c", "-o", "a.o"]);
    for compiler in ["gcc", "clang", "cl.exe"] {
        assert_eq!(
            invocation(compiler, &raw, raw.clone(), &[AUTO]),
            (raw.clone(), None),
            "{compiler}"
        );
    }
}

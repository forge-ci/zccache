//! A codegen backend plugin is keyed by its content, not its path
//! (forge-ci/soldr#5172).
//!
//! Soldr passes Forge as `-Zcodegen-backend=<absolute path>`. The same plugin
//! bytes live at different paths on different runners (container and host
//! GitHub jobs, Dell slots, upper and lower toolchain layers), so a
//! path-valued key made every Forge unit miss whenever the store moved. The
//! key must identify the backend by content: equal bytes hit at any path, and
//! different bytes still miss.

use super::super::*;

fn context_key_for(
    tmp: &Path,
    cache: &CompilerHashCache,
    compiler: &Path,
    source: &Path,
    extra: &[String],
) -> ContextKey {
    let output = tmp.join("libunit.rlib");
    let mut args: Vec<String> = vec![
        "--crate-name".into(),
        "unit".into(),
        "--edition".into(),
        "2021".into(),
        "--crate-type".into(),
        "lib".into(),
        "--emit=dep-info,metadata,link".into(),
    ];
    args.extend(extra.iter().cloned());
    args.push(source.to_string_lossy().into_owned());
    args.push("-o".into());
    args.push(output.to_string_lossy().into_owned());

    let compilation = crate::compiler::CacheableCompilation {
        compiler: compiler.into(),
        family: crate::compiler::CompilerFamily::Rustc,
        source_file: source.into(),
        output_file: output.into(),
        original_args: std::sync::Arc::from(args),
        unknown_flags: Vec::new(),
    };

    match build_rustc_compile_context(&compilation, tmp, &[], cache) {
        BuildContextResult::Rustc { rustc_ctx, .. } => rustc_ctx.context_key(),
        BuildContextResult::Cc { .. } => panic!("expected rustc context"),
    }
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture dir");
    }
    std::fs::write(path, bytes).expect("write fixture file");
}

#[test]
fn same_plugin_bytes_at_different_paths_share_a_key() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let compiler = tmp.path().join("rustc");
    let source = tmp.path().join("lib.rs");
    write_file(&compiler, b"fake rustc");
    write_file(&source, b"pub fn f() {}");
    let a = tmp
        .path()
        .join("a/rustc-codegen-forge-1/librustc_codegen_forge.so");
    let b = tmp
        .path()
        .join("b/rustc-codegen-forge-1/librustc_codegen_forge.so");
    let other = tmp
        .path()
        .join("c/rustc-codegen-forge-2/librustc_codegen_forge.so");
    write_file(&a, b"forge plugin v1");
    write_file(&b, b"forge plugin v1");
    write_file(&other, b"forge plugin v2");
    let cache = CompilerHashCache::new();
    let key = |flags: Vec<String>| context_key_for(tmp.path(), &cache, &compiler, &source, &flags);

    let at_a = key(vec![format!("-Zcodegen-backend={}", a.display())]);
    let at_b = key(vec![format!("-Zcodegen-backend={}", b.display())]);
    let split_form = key(vec![
        "-Z".into(),
        format!("codegen-backend={}", b.display()),
    ]);
    let changed = key(vec![format!("-Zcodegen-backend={}", other.display())]);
    let llvm = key(Vec::new());

    assert_eq!(at_a, at_b, "equal plugin bytes must hit at any path");
    assert_eq!(at_a, split_form, "`-Z codegen-backend=` is the same flag");
    assert_ne!(at_a, changed, "different plugin bytes must change the key");
    assert_ne!(at_a, llvm, "a plugin backend must not share LLVM's key");
}

/// A named built-in backend (`llvm`, `cranelift`) is not a file; it stays
/// keyed by its name.
#[test]
fn named_backends_stay_keyed_by_name() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let compiler = tmp.path().join("rustc");
    let source = tmp.path().join("lib.rs");
    write_file(&compiler, b"fake rustc");
    write_file(&source, b"pub fn f() {}");
    let cache = CompilerHashCache::new();
    let key = |flags: Vec<String>| context_key_for(tmp.path(), &cache, &compiler, &source, &flags);

    let cranelift = key(vec!["-Zcodegen-backend=cranelift".into()]);
    let llvm = key(vec!["-Zcodegen-backend=llvm".into()]);
    assert_ne!(cranelift, llvm);
    assert_ne!(cranelift, key(Vec::new()));
}

//! forge-ci/soldr#5214: rustc writes `# env-dep:NAME=value` with `\`, `\n`
//! and `\r` escaped (`rustc_interface::passes::escape_dep_env`), and Cargo
//! refuses any other escape (`unknown escape character`). Every Windows path
//! contains backslashes, so a dep-info rebase must decode the recorded value
//! and re-encode the new one. A directory named `back\slash` reproduces the
//! Windows spelling on every host.
use super::*;

/// rustc's `escape_dep_env`, written independently of the code under test.
fn rustc_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => escaped.push_str(r"\n"),
            '\r' => escaped.push_str(r"\r"),
            '\\' => escaped.push_str(r"\\"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// Cargo's `unescape_env` (`core/compiler/fingerprint/dep_info.rs`).
fn cargo_unescape(value: &str) -> Result<String, String> {
    let mut decoded = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            decoded.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => decoded.push('\\'),
            Some('n') => decoded.push('\n'),
            Some('r') => decoded.push('\r'),
            Some(c) => return Err(format!("unknown escape character `{c}`")),
            None => return Err("unexpected end of escape".to_string()),
        }
    }
    Ok(decoded)
}

/// The decoded value of the one `# env-dep:NAME=` line, as Cargo reads it.
fn cargo_env_dep(text: &str, name: &str) -> Result<String, String> {
    let prefix = format!("# env-dep:{name}=");
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .ok_or_else(|| format!("missing {name} env-dep"))?;
    cargo_unescape(line)
}

#[test]
fn out_dir_rebase_writes_rustc_escaped_env_dep() {
    let temp = tempfile::tempdir().expect("tempdir");
    let depfile = temp.path().join("demo.d");
    let a = temp.path().join(r"checkout\a/target/build/demo/out");
    let b = temp.path().join(r"checkout\b/target/build/demo/out");
    let old_generated = quote_make_depfile_path(a.join("gen.rs").to_string_lossy().as_bytes());
    std::fs::write(
        &depfile,
        format!(
            "demo.d: {gen}\n{gen}:\n# env-dep:OUT_DIR={out}\n",
            gen = String::from_utf8_lossy(&old_generated),
            out = rustc_escape(&a.to_string_lossy()),
        ),
    )
    .expect("dep-info fixture");

    rehydrate_rustc_out_dir_depfile(&depfile, &b, Some("gen.rs")).expect("rebase dep-info");

    let text = std::fs::read_to_string(&depfile).expect("rebased dep-info");
    assert_eq!(
        cargo_env_dep(&text, "OUT_DIR").as_deref(),
        Ok(b.to_string_lossy().as_ref()),
        "Cargo must parse the rebased OUT_DIR env-dep:\n{text}"
    );
    let new_generated = quote_make_depfile_path(b.join("gen.rs").to_string_lossy().as_bytes());
    assert!(text.contains(String::from_utf8_lossy(&new_generated).as_ref()));
    assert!(!text.contains(a.to_string_lossy().as_ref()));
}

#[test]
fn out_dir_rebase_of_the_same_escaped_path_leaves_dep_info_untouched() {
    let temp = tempfile::tempdir().expect("tempdir");
    let depfile = temp.path().join("demo.d");
    let out = temp.path().join(r"checkout\a/target/build/demo/out");
    let generated = quote_make_depfile_path(out.join("gen.rs").to_string_lossy().as_bytes());
    let original = format!(
        "demo.d: {gen}\n# env-dep:OUT_DIR={out}\n",
        gen = String::from_utf8_lossy(&generated),
        out = rustc_escape(&out.to_string_lossy()),
    );
    std::fs::write(&depfile, &original).expect("dep-info fixture");

    rehydrate_rustc_out_dir_depfile(&depfile, &out, Some("gen.rs"))
        .expect("same OUT_DIR needs no rebase");

    assert_eq!(
        std::fs::read_to_string(&depfile).expect("dep-info"),
        original
    );
}

#[test]
fn manifest_rebase_writes_rustc_escaped_env_deps_and_rebases_sources() {
    let temp = tempfile::tempdir().expect("tempdir");
    let depfile = temp.path().join("demo.d");
    let a = temp.path().join(r"wt\a/crates/demo");
    let b = temp.path().join(r"wt\b/crates/demo");
    let a_src = a.join("src").join("lib.rs");
    let a_toml = a.join("Cargo.toml");
    std::fs::write(
        &depfile,
        format!(
            "demo.d: {src}\n{src}:\n# env-dep:CARGO_MANIFEST_DIR={dir}\n\
             # env-dep:CARGO_MANIFEST_PATH={toml}\n",
            src = a_src.display(),
            dir = rustc_escape(&a.to_string_lossy()),
            toml = rustc_escape(&a_toml.to_string_lossy()),
        ),
    )
    .expect("dep-info fixture");

    rehydrate_rustc_env_dep_depfile(&depfile, "CARGO_MANIFEST_DIR", &b, true)
        .expect("rebase CARGO_MANIFEST_DIR");
    rehydrate_rustc_env_dep_depfile(
        &depfile,
        "CARGO_MANIFEST_PATH",
        &b.join("Cargo.toml"),
        false,
    )
    .expect("rebase CARGO_MANIFEST_PATH");

    let text = std::fs::read_to_string(&depfile).expect("rebased dep-info");
    assert_eq!(
        cargo_env_dep(&text, "CARGO_MANIFEST_DIR").as_deref(),
        Ok(b.to_string_lossy().as_ref()),
        "Cargo must parse the rebased CARGO_MANIFEST_DIR env-dep:\n{text}"
    );
    assert_eq!(
        cargo_env_dep(&text, "CARGO_MANIFEST_PATH").as_deref(),
        Ok(b.join("Cargo.toml").to_string_lossy().as_ref()),
        "Cargo must parse the rebased CARGO_MANIFEST_PATH env-dep:\n{text}"
    );
    let b_src = b.join("src").join("lib.rs");
    assert!(
        text.contains(b_src.to_string_lossy().as_ref()),
        "the source prerequisite must follow the manifest dir:\n{text}"
    );
    assert!(!text.contains(a_src.to_string_lossy().as_ref()));
}

#[test]
fn manifest_rebase_of_the_same_escaped_path_leaves_dep_info_untouched() {
    let temp = tempfile::tempdir().expect("tempdir");
    let depfile = temp.path().join("demo.d");
    let dir = temp.path().join(r"wt\a/crates/demo");
    let original = format!(
        "demo.d: {src}\n# env-dep:CARGO_MANIFEST_DIR={dir}\n",
        src = dir.join("src").join("lib.rs").display(),
        dir = rustc_escape(&dir.to_string_lossy()),
    );
    std::fs::write(&depfile, &original).expect("dep-info fixture");

    rehydrate_rustc_env_dep_depfile(&depfile, "CARGO_MANIFEST_DIR", &dir, true)
        .expect("same manifest dir needs no rebase");

    assert_eq!(
        std::fs::read_to_string(&depfile).expect("dep-info"),
        original
    );
}

#[test]
fn rebase_refuses_an_env_dep_cargo_could_not_parse() {
    let temp = tempfile::tempdir().expect("tempdir");
    let depfile = temp.path().join("demo.d");
    let original = "demo.d: /wt/a/src/lib.rs\n# env-dep:CARGO_MANIFEST_DIR=/wt\\a\n";
    std::fs::write(&depfile, original).expect("dep-info fixture");

    assert!(rehydrate_rustc_env_dep_depfile(
        &depfile,
        "CARGO_MANIFEST_DIR",
        Path::new("/wt/b"),
        true
    )
    .is_err());
    assert_eq!(
        std::fs::read_to_string(&depfile).expect("dep-info"),
        original
    );
}

#[test]
fn out_dir_rebase_matches_the_recorded_spelling() {
    let temp = tempfile::tempdir().expect("tempdir");
    let depfile = temp.path().join("demo.d");
    let separator = std::path::MAIN_SEPARATOR;
    let old = format!("{}{separator}.{separator}a", temp.path().display());
    let new = temp.path().join("b");
    let old_generated = quote_make_depfile_path(format!("{old}{separator}gen.rs").as_bytes());
    std::fs::write(
        &depfile,
        format!(
            "demo.d: {gen}\n# env-dep:OUT_DIR={out}\n",
            gen = String::from_utf8_lossy(&old_generated),
            out = rustc_escape(&old),
        ),
    )
    .expect("dep-info fixture");

    rehydrate_rustc_out_dir_depfile(&depfile, &new, Some("gen.rs")).expect("rebase dep-info");

    let text = std::fs::read_to_string(&depfile).expect("rebased dep-info");
    let new_generated = quote_make_depfile_path(new.join("gen.rs").to_string_lossy().as_bytes());
    assert!(text.contains(String::from_utf8_lossy(&new_generated).as_ref()));
}

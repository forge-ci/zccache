//! Bundled native inputs must invalidate an rlib even at the same path (#1945),
//! and build-script link-arg objects must invalidate a linked binary (#2212).
//!
//! Each test runs on the MSRV compiler and on the nightly: only nightly Cargo
//! passes `-Zembed-metadata=no`, which leaves a metadata stub in every rlib.
#![allow(clippy::expect_used, clippy::panic)]

use super::check_from_build::{channel, NIGHTLY, STABLE};
use super::false_green_check::{cargo, Daemon};
use std::path::{Path, PathBuf};
use zccache_core::config::{CommandEnvExt as _, EnvKey};

fn write(project: &Path, name: &str, contents: &str) {
    let path = project.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    std::fs::write(&path, contents).expect("fixture file");
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("fixture file")
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
        .expect("old fixture mtime");
}

/// Appended to every fixture build script. It drives the native toolchain
/// directly so a fixture has no registry dependency: with `--offline`, `cc='1'`
/// resolved only on a host that had already downloaded the newest version
/// (#2466).
const NATIVE_TOOLS: &str = r#"
fn msvc() -> bool {
    std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
}

fn run(command: &mut std::process::Command) {
    let status = command.status().expect("native tool");
    assert!(status.success(), "{command:?}: {status}");
}

fn compile(object: &std::path::Path, define: &[&str]) {
    if msvc() {
        let mut output = std::ffi::OsString::from("/Fo");
        output.push(object);
        run(std::process::Command::new("cl").args(["/nologo", "/c"]).args(define.iter().map(|d| format!("/D{d}"))).arg(output).arg("c/foo.c"));
    } else {
        run(std::process::Command::new("cc").args(["-c", "-fPIC"]).args(define.iter().map(|d| format!("-D{d}"))).arg("-o").arg(object).arg("c/foo.c"));
    }
}
"#;

fn outcomes(cache: &Path, crate_name: &str, channel: &str) -> Vec<String> {
    let mut result = Vec::new();
    for entry in std::fs::read_dir(cache).expect("cache directory") {
        let entry = entry.expect("cache entry");
        if entry.path().is_dir() {
            result.extend(outcomes(&entry.path(), crate_name, channel));
            continue;
        }
        if entry.file_name() != "compile_journal.jsonl" {
            continue;
        }
        for line in std::fs::read_to_string(entry.path())
            .expect("journal")
            .lines()
        {
            if line.contains(crate_name) {
                let row: serde_json::Value = serde_json::from_str(line).expect("journal row");
                if row["args"].as_array().is_some_and(|args| {
                    args.windows(2)
                        .any(|pair| pair[0] == "--crate-name" && pair[1] == crate_name)
                }) {
                    eprintln!("native archive journal: {line}");
                    let compiler = row["compiler"].as_str().expect("compiler");
                    assert!(compiler.contains(channel), "{channel}: ran {compiler}");
                    result.push(row["outcome"].as_str().expect("outcome").into());
                }
            }
        }
    }
    result
}

#[test]
#[ignore = "integration: real Soldr/Cargo and native compiler"]
fn bundled_archive_content_changes_invalidate_rlib() {
    for toolchain in [STABLE, NIGHTLY] {
        for joined in [true, false] {
            for library in ["static=foo", "foo"] {
                archive_fixture(toolchain, library, joined, false);
            }
        }
    }
}

/// Main's strict positional-input guard incidentally rejects split `-l VALUE`
/// while admitting `-lVALUE`. Normalize only that spelling to reproduce #1945
/// on the unfixed compiler, then exercise ordinary Cargo argv as well on GREEN.
fn joined_library_wrapper(project: &Path) -> PathBuf {
    let source = format!(
        r#"
fn main() {{
    let mut command = std::process::Command::new({:?});
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {{
        if arg == "-l" {{
            let mut joined = std::ffi::OsString::from("-l");
            joined.push(args.next().expect("library value"));
            command.arg(joined);
        }} else {{ command.arg(arg); }}
    }}
    std::process::exit(command.status().expect("cache wrapper").code().unwrap_or(125));
}}
"#,
        env!("CARGO_BIN_EXE_zccache")
    );
    write(project, "native_wrapper.rs", &source);
    let wrapper = project.join(format!("native_wrapper{}", std::env::consts::EXE_SUFFIX));
    let compiled = std::process::Command::new("soldr")
        .args([
            "--trust-inherited-soldr-env",
            "rustc",
            "--crate-name",
            "native_wrapper",
            "native_wrapper.rs",
            "-o",
        ])
        .arg(&wrapper)
        .current_dir(project)
        .env_key(zccache_core::config::EnvKey::SoldrRustcWrapper, "none")
        .env_key(zccache_core::config::EnvKey::SoldrPorcelain, "0")
        .env_remove_key(zccache_core::config::EnvKey::InSoldrPid)
        .env_remove_key(zccache_core::config::EnvKey::InSoldrRole)
        .output()
        .expect("build native argv wrapper");
    assert!(compiled.status.success(), "wrapper build: {compiled:?}");
    wrapper
}

#[test]
#[ignore = "integration: real Soldr/Cargo and native compiler"]
fn build_script_native_search_hits_across_checkouts_and_tracks_archive_bytes() {
    for toolchain in [STABLE, NIGHTLY] {
        archive_fixture(toolchain, "static=foo", false, true);
    }
}

fn write_archive_workspace(project: &Path, toolchain: &str) {
    write(
        project,
        "Cargo.toml",
        "[workspace]\nmembers=['oracle-sys','consumer']\nresolver='2'\n",
    );
    write(project, "rust-toolchain.toml", toolchain);
    write(
        project,
        "oracle-sys/Cargo.toml",
        "[package]\nname='oracle-sys'\nversion='0.0.0'\nedition='2021'\n",
    );
    write(
        project,
        "oracle-sys/c/foo.c",
        "int foo_answer(void) { return ANSWER; }\n",
    );
    write(project, "oracle-sys/src/lib.rs", "extern \"C\" { fn foo_answer() -> i32; }\npub fn answer() -> i32 { unsafe { foo_answer() } }\n");
    write(project, "consumer/Cargo.toml", "[package]\nname='consumer'\nversion='0.0.0'\nedition='2021'\n[dependencies]\noracle-sys={path='../oracle-sys'}\n");
    write(
        project,
        "consumer/src/main.rs",
        "fn main() { println!(\"{}\", oracle_sys::answer()); }\n",
    );
}

fn archive_fixture(toolchain: &str, library: &str, joined: bool, cross_checkout: bool) {
    let fixture = tempfile::tempdir().expect("fixture");
    let project = fixture.path().join("project");
    let sibling = fixture.path().join("sibling");
    write_archive_workspace(&project, toolchain);
    if cross_checkout {
        write_archive_workspace(&sibling, toolchain);
        for root in [&project, &sibling] {
            std::fs::create_dir(root.join(".git")).expect("fixture root marker");
        }
    }
    let cache = fixture.path().join("cache");
    let wrapper = if joined {
        joined_library_wrapper(&project)
    } else {
        PathBuf::from(env!("CARGO_BIN_EXE_zccache"))
    };
    let mut envs = vec![
        // The outer `soldr cargo test` exports its own toolchain, which would
        // override the fixture's file.
        (EnvKey::RustupToolchain, PathBuf::from(channel(toolchain))),
        (EnvKey::CargoNetOffline, PathBuf::from("true")),
        (EnvKey::SoldrRustcWrapper, wrapper),
        (EnvKey::ZccacheCacheDir, cache.clone()),
        (
            EnvKey::ZccacheDaemonNamespace,
            PathBuf::from(format!("i1945-{}", std::process::id())),
        ),
    ];
    if cross_checkout {
        envs.extend([
            (EnvKey::ZccachePathRemap, PathBuf::from("auto")),
            (EnvKey::CargoProfileDevDebug, PathBuf::from("0")),
        ]);
    }
    let _daemon = Daemon { envs: &envs };
    for (iteration, answer) in [7, 7, 9].into_iter().enumerate() {
        let (project, target) = if cross_checkout && iteration > 0 {
            (&sibling, sibling.join("target/warm"))
        } else {
            (&project, project.join("target"))
        };
        let mut build_envs = envs.clone();
        if cross_checkout {
            // The outer Soldr test command may export the repository's root.
            build_envs.push((EnvKey::ZccacheWorktreeRoot, project.to_path_buf()));
        }
        let build_script = format!(
            r#"
fn main() {{
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let object = out.join("foo.o");
    compile(&object, &["ANSWER={answer}"]);
    let archive = out.join(if msvc() {{ "foo.lib" }} else {{ "libfoo.a" }});
    let _ = std::fs::remove_file(&archive);
    if msvc() {{
        let mut output = std::ffi::OsString::from("/OUT:");
        output.push(&archive);
        run(std::process::Command::new("lib").arg("/nologo").arg(output).arg(&object));
    }} else {{
        run(std::process::Command::new("ar").arg("rcs").arg(&archive).arg(&object));
    }}
    println!("cargo:rustc-link-search=native={{}}", out.display());
    println!("cargo:rustc-link-lib={library}");
    let old = std::fs::metadata("build.rs").unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(archive).unwrap().set_modified(old).unwrap();
}}
"#
        );
        write(
            project,
            "oracle-sys/build.rs",
            &(build_script + NATIVE_TOOLS),
        );
        let clean = cargo(project, "clean", &target, &build_envs);
        assert!(clean.status.success(), "clean: {clean:?}");
        let build = cargo(project, "build", &target, &build_envs);
        assert!(build.status.success(), "build: {build:?}");
        let output = std::process::Command::new(
            target
                .join("debug")
                .join(format!("consumer{}", std::env::consts::EXE_SUFFIX)),
        )
        .output()
        .expect("consumer");
        let journal = outcomes(&cache, "oracle_sys", channel(toolchain));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            answer.to_string(),
            "iteration {iteration}; journal={journal:?}"
        );
        let linked = outcomes(&cache, "consumer", channel(toolchain));
        assert_eq!(
            linked.last().map(String::as_str),
            Some(if iteration == 1 { "hit" } else { "miss" }),
            "consumer: {linked:?}"
        );
        assert_eq!(
            journal.last().map(String::as_str),
            Some(if iteration == 1 { "hit" } else { "miss" }),
            "{journal:?}"
        );
    }
}

/// #2212: a build script that hands the linker an object through
/// `cargo:rustc-link-arg-bins=$OUT_DIR/...` keeps a byte-stable link-arg
/// string, so only the object's content may distinguish two links. Change
/// only the C source and require the relinked binary to carry the new code.
#[test]
#[ignore = "integration: real Soldr/Cargo and native compiler"]
fn link_arg_object_content_changes_invalidate_linked_binary() {
    for toolchain in [STABLE, NIGHTLY] {
        link_arg_fixture(toolchain);
    }
}

fn link_arg_fixture(toolchain: &str) {
    let fixture = tempfile::tempdir().expect("fixture");
    let project = fixture.path().join("project");
    write(
        &project,
        "Cargo.toml",
        "[workspace]\nmembers=['linkargbin']\nresolver='2'\n",
    );
    write(&project, "rust-toolchain.toml", toolchain);
    write(
        &project,
        "linkargbin/Cargo.toml",
        "[package]\nname='linkargbin'\nversion='0.0.0'\nedition='2021'\n",
    );
    write(
        &project,
        "linkargbin/build.rs",
        &[
            r#"
fn main() {
    println!("cargo:rerun-if-changed=c/foo.c");
    let linked = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("linked-0.o");
    let _ = std::fs::remove_file(&linked);
    compile(&linked, &[]);
    let old = std::fs::metadata("build.rs").unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(&linked).unwrap().set_modified(old).unwrap();
    println!("cargo:rustc-link-arg-bins={}", linked.display());
}
"#,
            NATIVE_TOOLS,
        ]
        .concat(),
    );
    write(
        &project,
        "linkargbin/src/main.rs",
        "extern \"C\" { fn foo_answer() -> i32; }\nfn main() { println!(\"{}\", unsafe { foo_answer() }); }\n",
    );
    let cache = fixture.path().join("cache");
    let target = project.join("target");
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
            PathBuf::from(format!("i2212-{}", std::process::id())),
        ),
    ];
    let _daemon = Daemon { envs: &envs };
    for (iteration, answer) in [7, 7, 9].into_iter().enumerate() {
        write(
            &project,
            "linkargbin/c/foo.c",
            &format!("int foo_answer(void) {{ return {answer}; }}\n"),
        );
        let clean = cargo(&project, "clean", &target, &envs);
        assert!(clean.status.success(), "clean: {clean:?}");
        let build = cargo(&project, "build", &target, &envs);
        assert!(build.status.success(), "build: {build:?}");
        let output = std::process::Command::new(
            target
                .join("debug")
                .join(format!("linkargbin{}", std::env::consts::EXE_SUFFIX)),
        )
        .output()
        .expect("linked binary");
        let linked = outcomes(&cache, "linkargbin", channel(toolchain));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            answer.to_string(),
            "iteration {iteration}; journal={linked:?}"
        );
        assert_eq!(
            linked.last().map(String::as_str),
            Some(if iteration == 1 { "hit" } else { "miss" }),
            "iteration {iteration}: {linked:?}"
        );
    }
}

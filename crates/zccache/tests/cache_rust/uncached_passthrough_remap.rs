//! zccache#2464: a rustc unit zccache refuses to cache still feeds every
//! dependent through its `.rmeta`/`.rlib`, so it must run with the same
//! worktree remap a cached unit gets. Run without it, a crate that
//! `include!`s from `OUT_DIR` embeds its checkout path and every dependent
//! misses in a sibling worktree.

#![allow(clippy::expect_used, clippy::panic)]

use super::false_green_check::{cargo, Daemon};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use zccache_core::config::{CommandEnvExt as _, EnvKey};

const REFUSED: &str = "ptgen";
const DEPENDENTS: [&str; 2] = ["ptmid", "ptapp"];

fn write(project: &Path, name: &str, contents: &str) {
    let path = project.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    std::fs::write(&path, contents).expect("fixture file");
}

/// `ptgen` is refused (`cargo:rustc-link-lib=<system library>` reaches rustc
/// as a bare `-l NAME` the native-input resolver cannot find) and `include!`s
/// generated code that carries a warning; `ptmid` and `ptapp` depend on it.
///
/// Incremental is off, as Cargo has it for the registry crates this happens
/// to: an incremental rustc puts a random token in each rlib member name, so
/// an uncached rlib never repeats and a binary linking it always misses.
fn write_workspace(project: &Path) {
    write(
        project,
        "Cargo.toml",
        "[workspace]\nmembers=['ptgen','ptmid','ptapp']\nresolver='2'\n[profile.dev]\nincremental=false\n",
    );
    write(
        project,
        "rust-toolchain.toml",
        include_str!("../../../../rust-toolchain.toml"),
    );
    write(
        project,
        "ptgen/Cargo.toml",
        "[package]\nname='ptgen'\nversion='0.0.0'\nedition='2021'\n",
    );
    write(
        project,
        "ptgen/build.rs",
        r#"
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-link-lib={}", if cfg!(windows) { "kernel32" } else { "dl" });
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(
        out.join("generated.rs"),
        "pub fn answer() -> u32 { let unused_generated = 1; 41 + 1 }\n",
    )
    .unwrap();
}
"#,
    );
    write(
        project,
        "ptgen/src/lib.rs",
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n",
    );
    write(
        project,
        "ptmid/Cargo.toml",
        "[package]\nname='ptmid'\nversion='0.0.0'\nedition='2021'\n[dependencies]\nptgen={path='../ptgen'}\n",
    );
    write(
        project,
        "ptmid/src/lib.rs",
        "pub fn answer() -> u32 { ptgen::answer() }\n",
    );
    write(
        project,
        "ptapp/Cargo.toml",
        "[package]\nname='ptapp'\nversion='0.0.0'\nedition='2021'\n[dependencies]\nptmid={path='../ptmid'}\n",
    );
    write(
        project,
        "ptapp/src/main.rs",
        "fn main() { println!(\"{}\", ptmid::answer()); }\n",
    );
    std::fs::create_dir_all(project.join(".git")).expect("fixture root marker");
}

/// `(crate name, outcome)` for every journalled compile of a fixture crate.
fn journal(dir: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).expect("cache directory") {
        let path = entry.expect("cache entry").path();
        if path.is_dir() {
            journal(&path, found);
            continue;
        }
        if path
            .file_name()
            .is_none_or(|name| name != "compile_journal.jsonl")
        {
            continue;
        }
        for line in std::fs::read_to_string(&path).expect("journal").lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("journal row");
            let name = row["args"].as_array().and_then(|args| {
                args.windows(2)
                    .find(|pair| pair[0] == "--crate-name")
                    .and_then(|pair| pair[1].as_str())
            });
            if let Some(name) = name.filter(|name| *name == REFUSED || DEPENDENTS.contains(name)) {
                let outcome = row["outcome"].as_str().expect("outcome");
                found.push((name.to_owned(), outcome.to_owned()));
            }
        }
    }
}

struct Build {
    project: PathBuf,
    target: PathBuf,
    output: Output,
    rows: Vec<(String, String)>,
}

impl Build {
    fn outcome(&self, crate_name: &str) -> &str {
        let mut rows = self.rows.iter().filter(|(name, _)| name == crate_name);
        let (_, outcome) = rows.next().expect("journalled unit");
        assert!(rows.next().is_none(), "one compile each: {:?}", self.rows);
        outcome
    }
}

fn slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Build the same workspace in checkout `a`, then `b`, against one daemon.
fn build_siblings(external_target: bool, path_remap: &str) -> [Build; 2] {
    let fixture = tempfile::tempdir().expect("fixture");
    let root = fixture.path();
    let cache = root.join("cache");
    let envs = [
        (EnvKey::CargoNetOffline, PathBuf::from("true")),
        (
            EnvKey::SoldrRustcWrapper,
            PathBuf::from(env!("CARGO_BIN_EXE_zccache")),
        ),
        (EnvKey::SoldrCacheDir, root.join("soldr")),
        (EnvKey::ZccacheCacheDir, cache.clone()),
        (
            EnvKey::ZccacheDaemonNamespace,
            PathBuf::from(format!(
                "i2464-{}-{external_target}-{path_remap}",
                std::process::id()
            )),
        ),
        (EnvKey::ZccachePathRemap, PathBuf::from(path_remap)),
    ];
    let _daemon = Daemon { envs: &envs };
    let mut seen = 0;
    ["a", "b"].map(|name| {
        let project = root.join(format!("checkout-{name}"));
        let target = if external_target {
            root.join(format!("target-{name}"))
        } else {
            project.join("target")
        };
        write_workspace(&project);
        let mut build_envs = envs.to_vec();
        // The outer Soldr test command may export the repository's root.
        build_envs.push((EnvKey::ZccacheWorktreeRoot, project.clone()));
        let output = cargo(&project, "build", &target, &build_envs);
        assert!(output.status.success(), "build {name}: {output:?}");
        let mut rows = Vec::new();
        journal(&cache, &mut rows);
        let rows = rows.split_off(seen);
        seen += rows.len();
        eprintln!("external_target={external_target} remap={path_remap} {name}: {rows:?}");
        Build {
            project,
            target,
            output,
            rows,
        }
    })
}

fn assert_dependents_hit(external_target: bool) {
    let [a, b] = build_siblings(external_target, "auto");
    for build in [&a, &b] {
        assert_eq!(
            build.outcome(REFUSED),
            "passthrough",
            "the fixture must stay refused for this test to mean anything"
        );
    }
    for dependent in DEPENDENTS {
        assert_eq!(
            b.outcome(dependent),
            "hit",
            "{dependent} must hit in the sibling worktree (A: {:?}, B: {:?})",
            a.rows,
            b.rows
        );
    }
    for (build, other) in [(&a, &b), (&b, &a)] {
        let stderr = String::from_utf8_lossy(&build.output.stderr).replace('\\', "/");
        let real = format!("--> {}/debug/build/{REFUSED}", slash(&build.target));
        assert!(
            stderr.contains("unused_generated") && stderr.contains(&real),
            "passthrough diagnostics must name the real generated file:\n{stderr}"
        );
        assert!(
            !stderr.contains(&slash(&other.project)) && !stderr.contains("/zccache-out-dir"),
            "passthrough diagnostics leaked a mapped path:\n{stderr}"
        );
    }
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn dependents_of_a_refused_unit_hit_in_a_sibling_worktree() {
    assert_dependents_hit(false);
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn dependents_of_a_refused_unit_hit_with_an_external_target_dir() {
    assert_dependents_hit(true);
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn remap_opt_out_still_applies_to_a_refused_unit() {
    let [a, b] = build_siblings(false, "off");
    for build in [&a, &b] {
        assert_eq!(build.outcome(REFUSED), "passthrough");
        for dependent in DEPENDENTS {
            assert_eq!(
                build.outcome(dependent),
                "miss",
                "without the remap nothing is shared: {:?}",
                build.rows
            );
        }
    }
}

/// Run one refused compile through the wrapper from `project`.
fn compile(project: &Path, envs: &[(EnvKey, PathBuf)], args: &[&str], stdin: &str) -> Output {
    let compiler = zccache::test_support::find_rustc().expect("rustc");
    let mut child = Command::new(env!("CARGO_BIN_EXE_zccache"))
        .arg(compiler)
        .args(args)
        .current_dir(project)
        .env_remove_key(EnvKey::ZccacheDisable)
        .env_keys(envs)
        .env_key(EnvKey::ZccacheWorktreeRoot, project)
        .env_key(EnvKey::OutDir, project.join("out"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("wrapper");
    let mut pipe = child.stdin.take().expect("stdin");
    pipe.write_all(stdin.as_bytes()).expect("write stdin");
    drop(pipe);
    child.wait_with_output().expect("wrapper output")
}

/// Response-file and stdin compiles carry the remap too, and probes still
/// answer: the flags are added around the client's own arguments.
#[test]
#[ignore = "integration: real rustc through the zccache wrapper"]
fn argfile_stdin_and_probe_passthrough_still_work() {
    const SOURCE: &str = "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n";
    let fixture = tempfile::tempdir().expect("fixture");
    let project = fixture.path().join("checkout");
    write(&project, "src/lib.rs", SOURCE);
    write(
        &project,
        "out/generated.rs",
        "pub fn answer() -> u32 { let unused_generated = 1; 42 }\n",
    );
    write(
        &project,
        "args",
        "--crate-name\nptargs\n--crate-type\nlib\n--emit=metadata\n-l\ndl\nsrc/lib.rs\n",
    );
    let envs = [
        (EnvKey::ZccacheCacheDir, fixture.path().join("cache")),
        (
            EnvKey::ZccacheDaemonNamespace,
            PathBuf::from(format!("i2464-argv-{}", std::process::id())),
        ),
        (EnvKey::ZccachePathRemap, PathBuf::from("auto")),
    ];
    let _daemon = Daemon { envs: &envs };
    let stdin_args = [
        "--crate-name",
        "ptstdin",
        "--crate-type",
        "lib",
        "--emit=metadata",
        "-l",
        "dl",
        "-",
    ];
    for (name, args, stdin) in [
        ("ptargs", &["@args"][..], ""),
        ("ptstdin", &stdin_args[..], SOURCE),
    ] {
        let output = compile(&project, &envs, args, stdin);
        assert!(output.status.success(), "{name}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr).replace('\\', "/");
        let real = format!("--> {}/out/generated.rs", slash(&project));
        assert!(stderr.contains(&real), "{name}: {stderr}");
        let metadata = std::fs::read(project.join(format!("lib{name}.rmeta"))).expect("rmeta");
        let checkout = project.to_string_lossy();
        assert!(
            !String::from_utf8_lossy(&metadata).contains(checkout.as_ref()),
            "{name}: the rmeta embeds the checkout path"
        );
    }
    let probe = compile(&project, &envs, &["-vV"], "");
    assert!(
        probe.status.success() && String::from_utf8_lossy(&probe.stdout).contains("host: "),
        "{probe:?}"
    );
    let names = [
        "-",
        "--crate-name",
        "___",
        "--print=file-names",
        "--crate-type",
        "rlib",
    ];
    let probe = compile(&project, &envs, &names, "");
    assert_eq!(
        String::from_utf8_lossy(&probe.stdout).trim(),
        "lib___.rlib",
        "{probe:?}"
    );
}

//! `cargo check` may be served the `.rmeta` an earlier build stored, across a
//! dependency chain, and only in that direction.
//!
//! Nightly Cargo passes `-Z embed-metadata=no` to units that emit `link` but
//! not to check units, so the chain runs on the pinned stable compiler and on
//! the nightly the lint libraries declare. Every step is compared with an
//! uncached control: reuse must never surface as E0460/E0463/E0786 or change a
//! diagnostic.

#![allow(clippy::expect_used, clippy::panic)]

use super::false_green_check::{cargo, Daemon};
use std::path::{Path, PathBuf};
use std::process::Output;
use zccache_core::config::EnvKey;

pub(super) const STABLE: &str = "[toolchain]\nchannel = \"1.100.1\"\nprofile = \"minimal\"\n";
pub(super) const NIGHTLY: &str =
    include_str!("../../../../dylints/ban_std_pathbuf/rust-toolchain.toml");

const LOW: &str = "pub trait T { fn n(&self) -> u32; }\n\
    #[derive(Clone, Copy)]\npub struct G<X>(pub X);\n\
    impl<X: Copy> G<X> { pub fn g(&self) -> X { self.0 } }\n\
    #[macro_export]\nmacro_rules! one { () => { 1u32 } }\n\
    #[inline]\npub fn inl(a: u32) -> u32 { a + 2 }\n\
    pub fn plain(a: u32) -> u32 { a + 1 }\n";
const MID: &str = "pub struct S;\n\
    impl low::T for S { fn n(&self) -> u32 { low::inl(low::plain(3)) + low::one!() + 7 } }\n\
    pub fn wrap() -> low::G<u32> { low::G(7) }\n";
const TOP: &str = "use low::T;\n\
    pub fn r() -> u32 { mid::S.n() + mid::wrap().g() + mac::seven!() }\n\
    pub fn same(x: low::G<u32>) -> u32 { let y: low::G<u32> = mid::wrap(); x.0 + y.0 }\n\
    #[test]\nfn runs() { assert_eq!(r(), 28); }\n";

type Row = (String, bool, String);

pub(super) fn channel(toolchain: &str) -> &str {
    toolchain
        .split_once("channel = \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("toolchain channel")
        .0
}

fn write(project: &Path, name: &str, contents: &str) {
    let path = project.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    std::fs::write(&path, contents).expect("fixture file");
}

/// `low` <- `mid` <- `top`, and the proc macro `mac` <- `top`.
///
/// `mac` sits on `top` only: proc-macro users key Soldr's per-verb
/// `CARGO_PROFILE_*` variables, and `top` keys the file name of the `low` it
/// reaches through `mid`, so either one alone makes it compile fresh.
fn write_workspace(project: &Path, toolchain: &str) {
    let package = |name: &str, rest: &str| {
        format!("[package]\nname='{name}'\nversion='0.0.0'\nedition='2021'\n{rest}")
    };
    write(
        project,
        "Cargo.toml",
        "[workspace]\nmembers=['mac','low','mid','top']\nresolver='2'\n",
    );
    write(project, "rust-toolchain.toml", toolchain);
    write(
        project,
        "mac/Cargo.toml",
        &package("mac", "[lib]\nproc-macro=true\n"),
    );
    write(
        project,
        "mac/src/lib.rs",
        "use proc_macro::TokenStream;\n#[proc_macro]\n\
         pub fn seven(_: TokenStream) -> TokenStream { \"7u32\".parse().unwrap() }\n",
    );
    write(project, "low/Cargo.toml", &package("low", ""));
    write(project, "low/src/lib.rs", LOW);
    write(
        project,
        "mid/Cargo.toml",
        &package("mid", "[dependencies]\nlow={path='../low'}\n"),
    );
    write(project, "mid/src/lib.rs", MID);
    write(
        project,
        "top/Cargo.toml",
        &package(
            "top",
            "[dependencies]\nlow={path='../low'}\nmid={path='../mid'}\nmac={path='../mac'}\n",
        ),
    );
    write(project, "top/src/lib.rs", TOP);
    std::fs::create_dir_all(project.join(".git")).expect("fixture root marker");
}

/// `(crate, emits link, outcome)` for every journalled fixture library unit.
fn journal(dir: &Path, channel: &str, found: &mut Vec<Row>) {
    for entry in std::fs::read_dir(dir).expect("cache directory") {
        let path = entry.expect("cache entry").path();
        if path.is_dir() {
            journal(&path, channel, found);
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
            let args: Vec<&str> = row["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|arg| arg.as_str())
                .collect();
            let name = args
                .windows(2)
                .find(|pair| pair[0] == "--crate-name")
                .map(|pair| pair[1]);
            let emit = args.iter().find(|arg| arg.starts_with("--emit="));
            if let (Some(name @ ("low" | "mid" | "top")), Some(emit)) = (name, emit) {
                if !args.contains(&"--test") {
                    let compiler = row["compiler"].as_str().expect("compiler");
                    assert!(compiler.contains(channel), "{channel}: ran {compiler}");
                    let mut outcome = row["outcome"].as_str().expect("outcome").to_owned();
                    if let Some(reason) = row["passthrough_reason"].as_str() {
                        outcome = format!("{outcome}: {reason}");
                    }
                    found.push((name.into(), emit.contains("link"), outcome));
                }
            }
        }
    }
}

/// Soldr prefixes relayed lines with the elapsed seconds (`    0.73 `).
fn without_elapsed(line: &str) -> &str {
    let (first, rest) = line
        .trim_start()
        .split_once(' ')
        .unwrap_or((line.trim(), ""));
    let elapsed = first.split_once('.').is_some_and(|(whole, part)| {
        !whole.is_empty()
            && part.len() == 2
            && whole
                .chars()
                .chain(part.chars())
                .all(|c| c.is_ascii_digit())
    });
    if elapsed {
        rest
    } else {
        line
    }
}

/// rustc's rendered diagnostics, without Cargo's and Soldr's progress lines.
fn diagnostics(output: &Output) -> Vec<String> {
    let text = String::from_utf8_lossy(&output.stderr).replace('\\', "/");
    let mut blocks: Vec<String> = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let line = without_elapsed(line);
        if line.starts_with("warning") || line.starts_with("error") {
            blocks.push(String::new());
            inside = true;
        } else if line.trim().is_empty() {
            inside = false;
        }
        if inside {
            let block = blocks.last_mut().expect("open block");
            block.push_str(line);
            block.push('\n');
        }
    }
    // Units finish in any order.
    blocks.retain(|block| block.contains("--> ") || block.contains("error[E"));
    blocks.sort();
    blocks
}

struct Fixture {
    root: tempfile::TempDir,
    envs: Vec<(EnvKey, PathBuf)>,
    channel: String,
    seen: usize,
}

impl Fixture {
    fn new(toolchain: &str, tag: &str) -> Self {
        let root = tempfile::tempdir().expect("fixture");
        write_workspace(&root.path().join("project"), toolchain);
        let namespace = format!("cfb-{tag}-{}", std::process::id());
        let channel = channel(toolchain).to_owned();
        let envs = vec![
            // The outer `soldr cargo test` exports its own toolchain, which
            // would override the fixture's file.
            (EnvKey::RustupToolchain, PathBuf::from(&channel)),
            (EnvKey::CargoNetOffline, PathBuf::from("true")),
            (
                EnvKey::SoldrRustcWrapper,
                PathBuf::from(env!("CARGO_BIN_EXE_zccache")),
            ),
            (EnvKey::ZccacheCacheDir, root.path().join("cache")),
            (EnvKey::ZccacheDaemonNamespace, PathBuf::from(namespace)),
        ];
        Self {
            root,
            envs,
            channel,
            seen: 0,
        }
    }

    fn edit(&self, name: &str, contents: &str) {
        let project = self.root.path().join("project");
        write(&project, &format!("{name}/src/lib.rs"), contents);
    }

    /// Run `verb` with the cache and without it, each in its own target that
    /// lives as long as the fixture (the alias re-hashes the build's externs
    /// where the build read them), require the same result, and return this
    /// run's journal rows. Units Cargo finds fresh have no row.
    fn step(&mut self, label: &str, verb: &str) -> Vec<Row> {
        let project = self.root.path().join("project");
        let target = self.root.path().join("target");
        let control_target = self.root.path().join("control-target");
        let started = std::time::Instant::now();
        let cached = cargo(&project, verb, &target, &self.envs);
        let elapsed = started.elapsed();
        let control = cargo(
            &project,
            verb,
            &control_target,
            &[
                (EnvKey::RustupToolchain, PathBuf::from(&self.channel)),
                (EnvKey::CargoNetOffline, PathBuf::from("true")),
                (EnvKey::SoldrRustcWrapper, PathBuf::from("none")),
            ],
        );
        let stderr = String::from_utf8_lossy(&cached.stderr);
        for code in ["E0460", "E0463", "E0786"] {
            assert!(!stderr.contains(code), "{label}: {code}\n{stderr}");
        }
        assert_eq!(
            cached.status.code(),
            control.status.code(),
            "{label}: {stderr}"
        );
        assert_eq!(diagnostics(&cached), diagnostics(&control), "{label}");

        let mut rows = Vec::new();
        journal(&self.root.path().join("cache"), &self.channel, &mut rows);
        let new = rows.split_off(self.seen);
        self.seen += new.len();
        eprintln!("{label} ({elapsed:.2?}): {new:?}");
        new
    }
}

fn outcome<'a>(rows: &'a [Row], name: &str) -> &'a str {
    let found: Vec<_> = rows.iter().filter(|row| row.0 == name).collect();
    assert_eq!(found.len(), 1, "{name} compiles once: {rows:?}");
    &found[0].2
}

fn check_after_build_stays_correct(toolchain: &str, tag: &str) {
    let mut fixture = Fixture::new(toolchain, tag);
    let daemon_envs = fixture.envs.clone();
    let _daemon = Daemon { envs: &daemon_envs };

    let edited = |step: u32| {
        format!("{MID}pub fn extra() -> u32 {{ let unused_{step} = 1; low::inl({step}) }}\n")
    };

    fixture.step("build", "test");
    let rows = fixture.step("check after build", "check");
    assert_eq!(outcome(&rows, "low"), "hit", "{rows:?}");
    assert_eq!(outcome(&rows, "mid"), "hit", "{rows:?}");

    // `mid` compiles fresh against the `low` the build stored.
    fixture.edit("mid", &edited(1));
    let rows = fixture.step("check, middle edited", "check");
    assert_eq!(outcome(&rows, "mid"), "miss", "{rows:?}");
    assert_eq!(outcome(&rows, "top"), "miss", "{rows:?}");
    fixture.step("build, middle edited", "test");

    // Every dependency below `mid` is still the one the build read.
    fixture.edit("mid", &edited(2));
    fixture.step("build, middle edited again", "test");
    let rows = fixture.step("check after second build", "check");
    assert_eq!(outcome(&rows, "mid"), "hit", "{rows:?}");

    // The other order: `low` was compiled by a check, so a `mid` that a build
    // compiled against its own `low` must not be served above it.
    fixture.edit("low", &format!("{LOW}pub fn added() {{}}\n"));
    let rows = fixture.step("check, bottom edited", "check");
    for name in ["low", "mid", "top"] {
        assert_eq!(outcome(&rows, name), "miss", "{rows:?}");
    }
    fixture.edit("mid", &edited(3));
    fixture.step("build, bottom and middle edited", "test");
    let rows = fixture.step("check over a checked bottom", "check");
    assert_eq!(outcome(&rows, "mid"), "miss", "{rows:?}");
    assert_eq!(outcome(&rows, "top"), "miss", "{rows:?}");

    fixture.edit("top", &format!("{TOP}pub fn last() {{ low::added() }}\n"));
    let rows = fixture.step("check, top edited", "check");
    assert_eq!(outcome(&rows, "top"), "miss", "{rows:?}");

    // A type error above a served dependency reads like the uncached one.
    fixture.edit("mid", &edited(3).replace("low::inl(3)", "low::inl(\"no\")"));
    fixture.step("check, middle broken", "check");
    fixture.edit("mid", &edited(3));
    fixture.step("build, middle restored", "test");
}

/// The alias serves one direction: a build never takes a check's artifact.
fn build_after_check_compiles(toolchain: &str, tag: &str) {
    let mut fixture = Fixture::new(toolchain, tag);
    let daemon_envs = fixture.envs.clone();
    let _daemon = Daemon { envs: &daemon_envs };
    let rows = fixture.step("check", "check");
    assert!(rows.iter().all(|row| !row.1), "{rows:?}");
    let rows = fixture.step("build after check", "test");
    for name in ["low", "mid", "top"] {
        assert_ne!(outcome(&rows, name), "hit", "{rows:?}");
    }
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn check_after_build_stays_correct_on_stable() {
    check_after_build_stays_correct(STABLE, "cs");
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn check_after_build_stays_correct_on_nightly() {
    check_after_build_stays_correct(NIGHTLY, "cn");
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn build_after_check_compiles_on_stable_and_nightly() {
    build_after_check_compiles(STABLE, "bs");
    build_after_check_compiles(NIGHTLY, "bn");
}

/// A linked unit reuses its result only while the dependency is unchanged. On
/// the nightly it links `low`'s stub rlib beside the full `.rmeta`.
fn dependent_tracks_its_dependency(toolchain: &str, tag: &str) {
    const V1: &str = "#[inline]\npub fn inl() -> u32 { 1 }\n\
        pub fn generic<T: From<u8>>() -> T { T::from(10) }\n\
        pub fn plain() -> u32 { 100 }\n";
    let fixture = Fixture::new(toolchain, tag);
    let _daemon = Daemon {
        envs: &fixture.envs,
    };
    let project = fixture.root.path().join("project");
    let target = fixture.root.path().join("target");
    write(
        &project,
        "Cargo.toml",
        "[workspace]\nmembers=['low','top']\nresolver='2'\n",
    );
    std::fs::remove_file(project.join("top/src/lib.rs")).expect("library source");
    write(
        &project,
        "top/Cargo.toml",
        "[package]\nname='top'\nversion='0.0.0'\nedition='2021'\n\
         [dependencies]\nlow={path='../low'}\n",
    );
    write(
        &project,
        "top/src/main.rs",
        "fn main() { println!(\"{}\", low::inl() + low::generic::<u32>() + low::plain()); }\n",
    );

    let inline = V1.replace("{ 1 }", "{ 2 }");
    let generic = V1.replace("from(10)", "from(20)");
    let plain = V1.replace("{ 100 }", "{ 200 }");
    // (dependency source, printed sum, expected outcome of both units)
    let steps = [
        (V1, "111", "miss"),
        (V1, "111", "hit"),
        (&inline, "112", "miss"),
        (&generic, "121", "miss"),
        (&plain, "211", "miss"),
        (V1, "111", "hit"),
    ];
    let mut seen = 0;
    for (step, (source, sum, expected)) in steps.into_iter().enumerate() {
        fixture.edit("low", source);
        // A fresh target at the same path, so that Cargo runs every unit.
        if target.exists() {
            std::fs::remove_dir_all(&target).expect("previous target");
        }
        let build = cargo(&project, "build", &target, &fixture.envs);
        assert!(build.status.success(), "step {step}: {build:?}");
        let mut rows = Vec::new();
        journal(
            &fixture.root.path().join("cache"),
            &fixture.channel,
            &mut rows,
        );
        let rows = rows.split_off(seen);
        seen += rows.len();
        eprintln!("{} step {step}: {rows:?}", fixture.channel);
        let run = std::process::Command::new(
            target.join(format!("debug/top{}", std::env::consts::EXE_SUFFIX)),
        )
        .output()
        .expect("linked binary");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout).trim(),
            sum,
            "step {step}"
        );
        for name in ["low", "top"] {
            assert_eq!(outcome(&rows, name), expected, "step {step}: {rows:?}");
        }
    }
}

#[test]
#[ignore = "integration: real Soldr/Cargo through RUSTC_WRAPPER"]
fn changed_dependency_is_never_served_to_its_dependent() {
    dependent_tracks_its_dependency(STABLE, "ds");
    dependent_tracks_its_dependency(NIGHTLY, "dn");
}

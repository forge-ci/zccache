//! Path arguments must reach the file the OS would reach (follow-up to #2531).
//!
//! `link` points at `real/deep`, so on disk `link/../x` is `real/x`, while
//! cleaning it up as text gives `x`. Each test runs a real binary in a tree
//! holding both, and would notice either one being used for the other.
#![cfg(all(
    unix,
    feature = "zccache-bin",
    feature = "download-bin",
    feature = "fingerprint-bin",
    feature = "stamp-bin"
))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use zccache::artifact::{ArtifactIndex, ArtifactStore};
use zccache_core::config::{CommandEnvExt as _, EnvKey};

const ZCCACHE: &str = env!("CARGO_BIN_EXE_zccache");
const DOWNLOAD: &str = env!("CARGO_BIN_EXE_zccache-download");
const FINGERPRINT: &str = env!("CARGO_BIN_EXE_zccache-fp");
const STAMP: &str = env!("CARGO_BIN_EXE_zccache-stamp");

struct Tree {
    root: PathBuf,
    cache: tempfile::TempDir,
    _temp: tempfile::TempDir,
}

impl Tree {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/deep")).unwrap();
        std::os::unix::fs::symlink("real/deep", root.join("link")).unwrap();
        Self {
            root,
            cache: tempfile::tempdir().unwrap(),
            _temp: temp,
        }
    }

    /// Writes `real/<rel>` and a decoy `<rel>` where the text would lead.
    fn write_both(&self, rel: &str, on_disk: &str, decoy: &str) {
        for (base, body) in [("real", on_disk), (".", decoy)] {
            let path = self.root.join(base).join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
    }

    fn run_in(&self, dir: &str, bin: &str, args: &[&str]) -> Output {
        Command::new(bin)
            .args(args)
            .current_dir(self.root.join(dir))
            .env_key(EnvKey::ZccacheCacheDir, self.cache.path())
            .stdin(Stdio::null())
            .output()
            .expect("spawn binary")
    }

    /// Runs a command that must succeed and returns its stdout.
    fn run(&self, bin: &str, args: &[&str]) -> String {
        let output = self.run_in(".", bin, args);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{args:?}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    }

    fn only_on_disk(&self, rel: &str) {
        assert!(self.root.join("real").join(rel).exists(), "real/{rel}");
        assert!(!self.root.join(rel).exists(), "wrote the decoy {rel}");
    }
}

fn recorded(manifest: &Path) -> Vec<String> {
    let value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn snapshot_and_replay_use_the_workspace_and_manifest_on_disk() {
    let tree = Tree::new();
    tree.write_both("ws/a.txt", "on disk", "decoy");
    std::fs::write(tree.root.join("real/ws/only-here.txt"), "x").unwrap();
    let workspace = ["--workspace", "link/../ws"];

    tree.run(
        ZCCACHE,
        &[
            "snapshot",
            workspace[0],
            workspace[1],
            "--out",
            "link/../m.json",
        ],
    );
    tree.only_on_disk("m.json");
    assert_eq!(
        recorded(&tree.root.join("real/m.json")),
        ["a.txt", "only-here.txt"]
    );

    let report = tree.run(
        ZCCACHE,
        &[
            "replay",
            workspace[0],
            workspace[1],
            "--manifest",
            "link/../m.json",
            "--min-applied-ratio",
            "1",
        ],
    );
    assert!(report.contains("applied=2"), "{report}");
}

/// Relative excludes resolve against the workspace, not the current directory.
#[test]
fn snapshot_excludes_the_directory_on_disk() {
    let tree = Tree::new();
    for file in ["ws/inner/deep/f", "ws/inner/out/f", "ws/out/f"] {
        let path = tree.root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    std::os::unix::fs::symlink("inner/deep", tree.root.join("ws/jump")).unwrap();
    let absolute = tree.root.join("ws/jump/../out");
    for exclude in ["jump/../out", absolute.to_str().unwrap()] {
        tree.run(
            ZCCACHE,
            &[
                "snapshot",
                "--workspace",
                "ws",
                "--out",
                "m.json",
                "--exclude",
                exclude,
            ],
        );
        assert_eq!(
            recorded(&tree.root.join("m.json")),
            ["inner/deep/f", "out/f"],
            "{exclude}"
        );
    }
}

#[test]
fn a_dot_argument_is_the_current_directory() {
    let tree = Tree::new();
    std::fs::create_dir(tree.root.join("ws")).unwrap();
    std::fs::write(tree.root.join("ws/a.txt"), "12345").unwrap();
    let output = tree.run_in(
        "ws",
        ZCCACHE,
        &["snapshot", "--workspace", ".", "--out", "../m.json"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(recorded(&tree.root.join("m.json")), ["a.txt"]);

    let output = tree.run_in("ws", ZCCACHE, &["snapshot-bytes", "--target", "."]);
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "5");
}

#[test]
fn snapshot_bytes_measures_the_directory_on_disk() {
    let tree = Tree::new();
    tree.write_both("target/f", "1234567", "1");
    let bytes = tree.run(ZCCACHE, &["snapshot-bytes", "--target", "link/../target"]);
    assert_eq!(bytes.trim(), "7");
}

#[test]
fn snapshot_fp_record_and_validate_use_the_directories_on_disk() {
    let tree = Tree::new();
    let id = "foo-abcdef0123456789";
    for (rel, body) in [
        ("ws/Cargo.toml", "[package]\nname = \"foo\"\n"),
        ("ws/src/lib.rs", "pub fn f() {}"),
        (
            "target/debug/.fingerprint/foo-abcdef0123456789/dep-lib-foo",
            "x",
        ),
        (
            "target/debug/deps/foo-abcdef0123456789.d",
            "foo.rmeta: src/lib.rs\n",
        ),
    ] {
        let path = tree.root.join("real").join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    for command in ["snapshot-fp-record", "snapshot-fp-validate"] {
        tree.run(
            ZCCACHE,
            &[
                command,
                "--target-dir",
                "link/../target",
                "--workspace-root",
                "link/../ws",
                "--manifest-path",
                "link/../fp.json",
            ],
        );
    }
    tree.only_on_disk("fp.json");
    let manifest = std::fs::read_to_string(tree.root.join("real/fp.json")).unwrap();
    assert!(
        manifest.contains(id) && manifest.contains("src/lib.rs"),
        "{manifest}"
    );
}

#[test]
fn warm_fills_the_target_directory_on_disk() {
    let tree = Tree::new();
    let warm = || tree.run_in(".", ZCCACHE, &["warm", "--target-dir", "link/../target"]);
    // The store's place under the cache root is the binary's own business.
    let refusal = String::from_utf8(warm().stderr).unwrap();
    let (_, index) = refusal.trim().split_once("no artifact index at ").unwrap();
    std::fs::create_dir_all(Path::new(index).parent().unwrap()).unwrap();
    let store = ArtifactStore::open_empty(Path::new(index));
    store.insert(
        &"a".repeat(64),
        &ArtifactIndex::new(vec!["unit.o".into()], vec![6], vec![], vec![], 0),
    );
    store.flush().unwrap();
    // The exit code reports missing payloads; only the location matters here.
    let output = warm();
    assert!(
        tree.root.join("real/target/debug/deps").is_dir(),
        "{output:?}"
    );
    assert!(!tree.root.join("target").exists());
}

#[test]
fn symbols_install_checks_the_prefix_on_disk() {
    let tree = Tree::new();
    std::fs::create_dir(tree.root.join("real/bin")).unwrap();
    for sidecar in ["zccache.debug", "zccache-fp.debug"] {
        std::fs::write(tree.root.join("real/bin").join(sidecar), "x").unwrap();
    }
    std::fs::create_dir(tree.root.join("bin")).unwrap();
    let report = tree.run(
        ZCCACHE,
        &[
            "symbols",
            "install",
            "--prefix",
            "link/../bin",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--version",
            "0.0.0",
        ],
    );
    assert!(report.contains("already installed"), "{report}");
}

#[test]
fn download_names_the_archive_and_expansion_on_disk() {
    let tree = Tree::new();
    let report = tree.run(
        ZCCACHE,
        &[
            "download",
            "--url",
            "https://example.invalid/a.tar.gz",
            "link/../a.tar.gz",
            "--unarchive",
            "link/../tree",
            "--dry-run",
        ],
    );
    let real = tree.root.join("real");
    for expected in [
        format!("archive_path={}/a.tar.gz", real.display()),
        format!("unarchive_path={}/tree", real.display()),
    ] {
        assert!(report.contains(&expected), "{expected} not in {report}");
    }
}

#[test]
fn download_client_names_the_destination_on_disk() {
    let tree = Tree::new();
    let report = tree.run(
        DOWNLOAD,
        &[
            "exists",
            "--url",
            "https://example.invalid/a.bin",
            "link/../a.bin",
        ],
    );
    let expected = tree.root.join("real/a.bin");
    assert!(report.contains(expected.to_str().unwrap()), "{report}");
}

#[test]
fn fingerprint_binary_scans_the_root_and_cache_on_disk() {
    let tree = Tree::new();
    tree.write_both("src/a.py", "on disk", "decoy");
    let fp = ["--cache-file", "link/../fp.json"];
    let check = || {
        let args = [&fp[..], &["check", "--root", "link/../src", "--ext", "py"]].concat();
        tree.run_in(".", FINGERPRINT, &args).status.code()
    };
    assert_eq!(check(), Some(0), "the first check says run");
    tree.run(FINGERPRINT, &[&fp[..], &["mark-success"]].concat());
    tree.only_on_disk("fp.json");
    std::fs::write(tree.root.join("src/a.py"), "an edited decoy").unwrap();
    assert_eq!(check(), Some(1), "only the decoy changed");
    std::fs::write(tree.root.join("real/src/a.py"), "a real edit").unwrap();
    assert_eq!(check(), Some(0), "the scanned file changed");
}

#[test]
fn stamp_marks_the_binary_on_disk() {
    let tree = Tree::new();
    tree.write_both("app", "release", "decoy");
    tree.run(
        STAMP,
        &[
            "--binary",
            "link/../app",
            "--sha",
            "032432c000000000000000000000000000000000",
            "--version",
            "1.7.2",
            "--triple",
            "x86_64-pc-windows-msvc",
            "--timestamp",
            "1700000000",
        ],
    );
    assert_eq!(std::fs::read(tree.root.join("app")).unwrap(), b"decoy");
    assert!(std::fs::read(tree.root.join("real/app")).unwrap().len() > "release".len());
}

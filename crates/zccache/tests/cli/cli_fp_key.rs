//! `zccache fp --key`: the tool version and arguments are part of a check (#2585).
//!
//! Each test runs the real `zccache` binary the way a lint wrapper does: check,
//! run the tool unless the answer is "skip", then mark the result.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result
)]

use std::process::{Command, Output, Stdio};
use zccache_core::config::{CommandEnvExt as _, EnvKey};

/// A lint wrapper over an unchanging source tree with its own daemon.
struct Wrapper {
    cache_dir: tempfile::TempDir,
    tree: tempfile::TempDir,
    namespace: String,
}

impl Wrapper {
    fn new(tag: &str) -> Self {
        let tree = tempfile::tempdir().expect("create source tree");
        std::fs::write(tree.path().join("a.py"), "x = 1\n").expect("write source");
        Self {
            cache_dir: tempfile::tempdir().expect("create cache dir"),
            tree,
            namespace: format!("fp-key-{tag}-{}", std::process::id()),
        }
    }

    fn zccache(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_zccache"))
            .args(args)
            .current_dir(self.tree.path())
            .env_key(EnvKey::ZccacheCacheDir, self.cache_dir.path())
            .env_key(EnvKey::ZccacheDaemonNamespace, &self.namespace)
            .env_remove_key(EnvKey::ZccacheEndpoint)
            .stdin(Stdio::null())
            .output()
            .expect("run zccache")
    }

    fn fp(&self, keys: &[&str], command: &[&str]) -> Output {
        let record = self.cache_dir.path().join("lint.json");
        let mut args = vec!["fp", "--cache-file", record.to_str().unwrap()];
        for key in keys {
            args.extend(["--key", key]);
        }
        args.extend(command);
        self.zccache(&args)
    }

    /// Lint once with a passing tool. Returns whether the tool ran.
    fn lint(&self, keys: &[&str]) -> bool {
        let check = self.fp(keys, &["check", "--ext", "py"]);
        match check.status.code() {
            Some(1) => false,
            Some(0) => {
                let mark = self.fp(keys, &["mark-success"]);
                assert!(mark.status.success(), "mark-success failed: {mark:?}");
                true
            }
            _ => panic!("fp check failed: {check:?}"),
        }
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        let _ = self.zccache(&["stop"]);
    }
}

#[test]
fn a_new_tool_version_or_argument_runs_the_tool_again() {
    let wrapper = Wrapper::new("change");
    let old = ["tool 1.0", "--check"];
    assert!(wrapper.lint(&old), "the first check must run");
    assert!(!wrapper.lint(&old), "an unchanged check must skip");

    assert!(wrapper.lint(&["tool 1.1", "--check"]), "new version");
    assert!(wrapper.lint(&["tool 1.0", "--check", "--all"]), "new args");
    assert!(
        wrapper.lint(&["tool 1.0 --check"]),
        "keys must not be joined into one string"
    );
    assert!(!wrapper.lint(&old), "other keys must not evict this record");
}

#[test]
fn a_record_without_keys_never_satisfies_a_keyed_check() {
    let wrapper = Wrapper::new("legacy");
    assert!(wrapper.lint(&[]));
    assert!(!wrapper.lint(&[]), "callers without --key keep working");

    assert!(wrapper.lint(&["tool 1.0"]), "an old record must not match");
    assert!(!wrapper.lint(&[]), "the unkeyed record is still valid");

    // A caller that forgets the keys on mark-success must not pass the check.
    let keys = ["tool 2.0"];
    let check = ["check", "--ext", "py"];
    assert_eq!(wrapper.fp(&keys, &check).status.code(), Some(0));
    assert!(wrapper.fp(&[], &["mark-success"]).status.success());
    assert_eq!(wrapper.fp(&keys, &check).status.code(), Some(0));
}

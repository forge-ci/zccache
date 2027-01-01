//! Parsed path arguments name the file the OS would reach (follow-up to
//! #2531). Covers the arguments whose commands need a daemon, a release
//! binary or a store; `tests/cli/cli_path_args.rs` runs the others for real.
#![cfg(unix)]

use std::path::{Path, PathBuf};

use clap::Parser;

use super::super::args::{CacheCommands, Cli, Commands, SymbolsCommands};
use super::super::cargo_registry::resolve_cargo_home;
use super::super::util::absolute_path;
use crate::core::NormalizedPath;

/// On disk `<root>/link/../x` is `<root>/real/x`; as text it is `<root>/x`.
fn linked_tree() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("real/deep")).unwrap();
    std::os::unix::fs::symlink("real/deep", root.join("link")).unwrap();
    (temp, root)
}

fn parse(args: &[&str]) -> Commands {
    Cli::try_parse_from(std::iter::once(&"zccache").chain(args))
        .unwrap()
        .command
        .unwrap()
}

/// Compares spellings: `NormalizedPath`'s own equality would normalize.
fn assert_named(actual: &NormalizedPath, expected: &Path) {
    assert_eq!(actual.as_path(), expected);
}

#[test]
fn parsed_arguments_resolve_parents_on_disk() {
    let (_temp, root) = linked_tree();
    let typed = root.join("link/../x");
    let typed = typed.to_str().unwrap();
    let on_disk = root.join("real/x");

    let Commands::Symbols {
        action: SymbolsCommands::Symbolicate { dumps },
    } = parse(&["symbols", "symbolicate", typed, typed])
    else {
        panic!("symbolicate")
    };
    assert_eq!(dumps.len(), 2);
    dumps.iter().for_each(|dump| assert_named(dump, &on_disk));

    let Commands::ReleaseHandles { path, .. } = parse(&["release-handles", "--path", typed]) else {
        panic!("release-handles")
    };
    assert_named(&path, &on_disk);

    let compatibility = "b".repeat(64);
    let Commands::Cache {
        command: CacheCommands::Export { snapshot },
    } = parse(&[
        "cache",
        "export",
        "--root",
        typed,
        "--snapshot",
        typed,
        "--compatibility",
        &compatibility,
    ])
    else {
        panic!("cache export")
    };
    assert_named(&snapshot.root, &on_disk);
    assert_named(&snapshot.snapshot, &on_disk);
}

#[test]
fn string_arguments_resolve_parents_on_disk() {
    let (_temp, root) = linked_tree();
    let typed = root.join("link/../x");
    let typed = typed.to_str().unwrap();
    assert_named(&absolute_path(typed), &root.join("real/x"));
    assert_named(
        &resolve_cargo_home(Some(typed)).unwrap(),
        &root.join("real/x"),
    );
    let cwd = NormalizedPath::current_dir().unwrap();
    assert_named(&absolute_path("."), &cwd);
}

#[test]
fn an_empty_path_argument_is_refused() {
    let error = Cli::try_parse_from(["zccache", "release-handles", "--path", ""]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
}

//! `NormalizedPath` is lexical. These tests pin the helpers used where the
//! original spelling decides which file is meant.
#![cfg(unix)]

use std::ffi::OsStr;
use std::path::Path;

use zccache_core::path::with_exact_join;
use zccache_core::NormalizedPath;

/// `root/link` points at `root/real/deep`, so on disk `link/../file` is
/// `real/file`, while lexically it is `file`.
fn linked_tree() -> std::io::Result<(tempfile::TempDir, NormalizedPath)> {
    let temp = tempfile::tempdir()?;
    let root = NormalizedPath::canonicalize(temp.path())?;
    std::fs::create_dir_all(root.join("real/deep"))?;
    std::os::unix::fs::symlink(root.join("real/deep"), root.join("link"))?;
    std::fs::write(root.join("file"), "lexical")?;
    std::fs::write(root.join("real/file"), "on disk")?;
    Ok((temp, root))
}

#[test]
fn exact_join_lets_the_filesystem_resolve_parent_components() {
    let (_temp, root) = linked_tree().expect("fixture");
    let read = with_exact_join(&root, "link/../file", |path| std::fs::read_to_string(path));
    assert_eq!(read.expect("exact path exists"), "on disk");
    with_exact_join("/a", "./b/../c", |path| {
        assert_eq!(path.as_os_str(), OsStr::new("/a/./b/../c"));
    });
}

#[test]
fn naming_same_file_keeps_the_file_and_the_last_component() {
    let (_temp, root) = linked_tree().expect("fixture");
    let named = with_exact_join(&root, "link/../file", |path| {
        NormalizedPath::naming_same_file(path)
    });
    assert_eq!(named, root.join("real/file"));

    // A rustup-style proxy is a symlink whose own name selects the tool.
    std::os::unix::fs::symlink(root.join("real/file"), root.join("real/rustc")).expect("proxy");
    let proxy = with_exact_join(&root, "link/../rustc", |path| {
        NormalizedPath::naming_same_file(path)
    });
    assert_eq!(proxy, root.join("real/rustc"));
}

#[test]
fn foreign_calls_are_normalized_inside_the_path_module() {
    let normalized = NormalizedPath::from_call1(Path::new("/a/./b"), Path::to_path_buf);
    assert_eq!(normalized.as_os_str(), OsStr::new("/a/b"));
}

#[test]
fn user_path_names_what_the_filesystem_resolves() {
    let (_temp, root) = linked_tree().expect("fixture");
    let user =
        |typed: &str| with_exact_join(&root, typed, |path| NormalizedPath::from_user_path(path));
    for (typed, on_disk) in [
        ("link/../file", "real/file"),
        ("link/..", "real"),
        ("link/../new/out.json", "real/new/out.json"),
        ("link/../deep/../file", "real/file"),
        ("link/../missing/../file", "real/file"),
        ("link/../../link/../file", "real/file"),
    ] {
        assert_eq!(
            user(typed).as_path(),
            root.join(on_disk).as_path(),
            "{typed}"
        );
    }
}

/// Keys and logs derived from an ordinary path must not be respelled.
#[test]
fn user_path_keeps_the_lexical_spelling_when_it_is_right() {
    let (_temp, root) = linked_tree().expect("fixture");
    // `link/a/../file` and `link/file` are one file, so `link` stays.
    std::fs::create_dir(root.join("real/deep/a")).expect("dir");
    for (typed, kept) in [
        ("./link/a/../file", "link/file"),
        ("real/../file", "file"),
        ("missing/../file", "file"),
        ("link/file", "link/file"),
    ] {
        let named = with_exact_join(&root, typed, |path| NormalizedPath::from_user_path(path));
        assert_eq!(named.as_path(), root.join(kept).as_path(), "{typed}");
    }
    for relative in ["../x", "a/b", ""] {
        let named = NormalizedPath::from_user_path(relative);
        assert_eq!(named.as_os_str(), OsStr::new(relative));
    }
    let cwd = NormalizedPath::current_dir().expect("cwd");
    for current in [".", "./", "src/.."] {
        assert_eq!(
            NormalizedPath::from_user_path(current).as_path(),
            cwd.as_path()
        );
    }
}

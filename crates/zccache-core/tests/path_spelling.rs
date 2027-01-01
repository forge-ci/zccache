//! `NormalizedPath` is lexical. These tests pin the helpers used where the
//! original spelling decides which file is meant.
#![cfg(unix)]

use std::ffi::OsStr;
use std::path::Path;

use zccache_core::path::with_exact_join;
use zccache_core::NormalizedPath;

/// `root/link` points at `root/real/deep`, so on disk `link/../file` is
/// `real/file`, while lexically it is `file`.
fn linked_tree() -> (tempfile::TempDir, NormalizedPath) {
    let temp = tempfile::tempdir().expect("fixture directory");
    let root = NormalizedPath::canonicalize(temp.path()).expect("fixture root");
    std::fs::create_dir_all(root.join("real/deep")).expect("link target");
    std::os::unix::fs::symlink(root.join("real/deep"), root.join("link")).expect("link");
    std::fs::write(root.join("file"), "lexical").expect("decoy");
    std::fs::write(root.join("real/file"), "on disk").expect("real file");
    (temp, root)
}

#[test]
fn exact_join_lets_the_filesystem_resolve_parent_components() {
    let (_temp, root) = linked_tree();
    let read = with_exact_join(&root, "link/../file", |path| std::fs::read_to_string(path));
    assert_eq!(read.expect("exact path exists"), "on disk");
    with_exact_join("/a", "./b/../c", |path| {
        assert_eq!(path.as_os_str(), OsStr::new("/a/./b/../c"));
    });
}

#[test]
fn naming_same_file_keeps_the_file_and_the_last_component() {
    let (_temp, root) = linked_tree();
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

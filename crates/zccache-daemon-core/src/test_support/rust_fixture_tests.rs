//! Rust compiler fixtures must be explicitly prepared through Soldr.

use std::ffi::OsString;

use super::resolve_rustc_fixture;

#[test]
fn missing_or_relative_fixture_fails_instead_of_falling_back_to_path() {
    assert!(resolve_rustc_fixture(None).is_err());
    assert!(resolve_rustc_fixture(Some(OsString::from("rustc"))).is_err());
}

#[test]
fn absolute_prepared_fixture_is_selected() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let shim = dir.path().join("rustc");
    std::fs::write(&shim, b"fixture").expect("write fixture");
    let resolved = resolve_rustc_fixture(Some(shim.as_os_str().to_owned())).expect("fixture");
    assert_eq!(resolved.as_path(), shim.as_path());
}

#[test]
fn fixture_environment_excludes_unrelated_soldr_secrets() {
    assert!(super::is_rust_fixture_env_key("SOLDR_HOME"));
    assert!(super::is_rust_fixture_env_key("RUSTUP_TOOLCHAIN"));
    assert!(!super::is_rust_fixture_env_key("SOLDR_TEST_SECRET"));
    assert!(!super::is_rust_fixture_env_key("SOLDR_GITHUB_TOKEN"));
}

#[cfg(unix)]
#[test]
fn unrelated_non_unicode_environment_does_not_break_fixture() {
    use std::os::unix::ffi::OsStringExt;
    let value = OsString::from_vec(vec![0xff]);
    assert!(super::rust_fixture_env_entry(OsString::from("UNRELATED"), value).is_none());
}

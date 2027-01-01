use super::*;
use std::ffi::OsStr;

const NAME: &str = "zccache";

fn same_version(_: &Path) -> Result<String, String> {
    Ok(crate::core::VERSION.to_string())
}

fn install(dir: &Path) -> NormalizedPath {
    std::fs::create_dir_all(dir).unwrap();
    let binary = dir.join(NAME);
    std::fs::write(&binary, b"multicall").unwrap();
    binary.into()
}

#[test]
fn the_multicall_binary_deploys_itself() {
    let host = Path::new("/opt/bin/zccache");
    let source = select_source(
        host,
        &[],
        || None,
        OsStr::new(NAME),
        |_| panic!("the running binary needs no version probe"),
    );
    assert_eq!(source.unwrap().as_path(), host);
}

/// #2577: a virtual environment's interpreter resolves to the base Python, so
/// only the registered script directory leads to its `zccache`.
#[test]
fn a_registered_script_dir_is_used_before_the_host_dir_and_path() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("base");
    install(&base);
    let venv = temp.path().join("venv");
    let expected = install(&venv);
    let source = select_source(
        &base.join("python3.13"),
        &[venv.into()],
        || panic!("PATH is the last resort"),
        OsStr::new(NAME),
        same_version,
    );
    assert_eq!(source.unwrap(), expected);
}

#[test]
fn a_sibling_of_the_host_is_used_before_path() {
    let temp = tempfile::tempdir().unwrap();
    let expected = install(temp.path());
    let source = select_source(
        &temp.path().join("python3.13"),
        &[],
        || panic!("PATH is the last resort"),
        OsStr::new(NAME),
        same_version,
    );
    assert_eq!(source.unwrap(), expected);
}

/// An older `zccache` found first must not hide a matching one.
#[test]
fn another_version_is_skipped_in_favor_of_a_match_on_path() {
    let temp = tempfile::tempdir().unwrap();
    let stale = install(&temp.path().join("old"));
    let expected = install(&temp.path().join("new"));
    let on_path = expected.clone();
    let source = select_source(
        &temp.path().join("old/python3.13"),
        &[],
        || Some(on_path),
        OsStr::new(NAME),
        |path| {
            Ok(if path == stale.as_path() {
                "0.0.1".to_string()
            } else {
                crate::core::VERSION.to_string()
            })
        },
    );
    assert_eq!(source.unwrap(), expected);
}

#[test]
fn only_another_version_is_an_error_that_names_it() {
    let temp = tempfile::tempdir().unwrap();
    let stale = install(temp.path());
    let error = select_source(
        &temp.path().join("python3.13"),
        &[],
        || None,
        OsStr::new(NAME),
        |_| Ok("0.0.1".to_string()),
    )
    .unwrap_err();
    assert!(error.contains("is version 0.0.1"), "{error}");
    assert!(error.contains(&stale.display().to_string()), "{error}");
}

#[test]
fn no_installed_binary_is_an_error_that_names_the_host() {
    let temp = tempfile::tempdir().unwrap();
    let host = temp.path().join("python3.13");
    std::fs::write(&host, b"interpreter").unwrap();
    let error = select_source(&host, &[], || None, OsStr::new(NAME), same_version).unwrap_err();
    assert!(error.contains("none is installed"), "{error}");
    assert!(error.contains("python3.13"), "{error}");
}

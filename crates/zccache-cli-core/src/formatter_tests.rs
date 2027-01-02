use super::*;

#[cfg(unix)]
#[test]
fn foreground_runner_preserves_arguments_cwd_and_failure_status() {
    let dir = tempfile::tempdir().expect("foreground fixture directory");
    let marker = dir.path().join("literal output");
    let mut command = std::process::Command::new("/bin/sh");
    command.current_dir(dir.path()).args([
        "-c",
        "[ \"$#\" = 2 ] || exit 8; printf '%s\\n%s' \"$1\" \"$2\" > 'literal output'; exit 7",
        "fixture",
        "$literal; not a command",
        "",
    ]);
    assert_eq!(
        super::run_inherited_command(&mut command).expect("foreground spawn"),
        7
    );
    assert_eq!(
        std::fs::read(marker).expect("relative child output"),
        b"$literal; not a command\n"
    );
}
#[cfg(target_os = "linux")]
#[test]
fn foreground_runner_preserves_explicitly_inheritable_descriptor() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    unsafe extern "C" {
        fn fcntl(fd: i32, command: i32, ...) -> i32;
    }
    let dir = tempfile::tempdir().expect("descriptor fixture directory");
    let source = dir.path().join("source");
    let result = dir.path().join("result");
    std::fs::write(&source, b"inherited-resource").expect("fixture data");
    let file = std::fs::File::open(source).expect("fixture source");
    // Linux F_DUPFD=0 returns a new descriptor with CLOEXEC clear. Reserve
    // a high number without replacing any existing descriptor. This
    // test-only descriptor contains no credentials and is closed by RAII.
    let raw = unsafe { fcntl(file.as_raw_fd(), 0, 64) };
    assert!(
        raw >= 64,
        "duplicate fixture descriptor: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: successful F_DUPFD returned a new descriptor owned here.
    let inherited = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", "cat \"/proc/self/fd/$1\" > \"$2\"", "fixture"])
        .arg(inherited.as_raw_fd().to_string())
        .arg(&result);
    assert_eq!(
        super::run_inherited_command(&mut command).expect("foreground spawn"),
        0
    );
    assert_eq!(
        std::fs::read(result).expect("child descriptor output"),
        b"inherited-resource"
    );
}
#[cfg(target_os = "linux")]
#[test]
fn foreground_runner_preserves_process_group_and_session() {
    fn group_and_session(stat: &str) -> (u32, u32) {
        // comm can contain spaces and parentheses; fields after its final
        // ')' start with state, ppid, pgrp, session.
        let (_, fields) = stat.rsplit_once(')').expect("proc stat comm");
        let fields: Vec<_> = fields.split_whitespace().collect();
        (
            fields[2].parse().expect("pgrp"),
            fields[3].parse().expect("session"),
        )
    }
    let expected =
        group_and_session(&std::fs::read_to_string("/proc/self/stat").expect("parent proc stat"));
    let dir = tempfile::tempdir().expect("foreground fixture directory");
    let marker = dir.path().join("child-stat");
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", "cat /proc/$$/stat > \"$1\"", "fixture"])
        .arg(&marker);
    assert_eq!(
        super::run_inherited_command(&mut command).expect("foreground spawn"),
        0
    );
    let observed = group_and_session(&std::fs::read_to_string(marker).expect("child proc stat"));
    assert_eq!(
        observed, expected,
        "foreground spawn must not create a group or session"
    );
}
static CWD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct CwdRestore(Option<std::path::PathBuf>);

impl Drop for CwdRestore {
    fn drop(&mut self) {
        if let Some(cwd) = self.0.take() {
            let _ = std::env::set_current_dir(cwd);
        }
    }
}

#[test]
fn public_runner_controls_child_and_preserves_exact_exit_code() {
    let _lock = CWD_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _cwd_restore = CwdRestore(std::env::current_dir().ok());
    let root = tempfile::tempdir().unwrap();
    let rustfmt = root.path().join("rustfmt-test-bin");
    let source = root.path().join("input.rs");
    std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
    std::fs::write(&source, b"fn main( ) {}\n").unwrap();
    let args = vec![source.display().to_string()];
    let mut called = false;

    let code = run_rustfmt_cached_with_runner(
        &rustfmt,
        &args,
        root.path(),
        Some(&root.path().join("cache")),
        |command| {
            called = true;
            assert_eq!(command.get_program(), rustfmt.as_os_str());
            assert_eq!(command.get_current_dir(), Some(root.path()));
            assert!(command.get_args().any(|arg| arg == source.as_os_str()));
            Ok(37)
        },
    )
    .unwrap();

    assert!(called);
    assert_eq!(code, 37);
}

#[test]
fn recursive_invocation_never_uses_root_only_marker() {
    let _lock = CWD_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _cwd_restore = CwdRestore(std::env::current_dir().ok());
    let root = tempfile::tempdir().unwrap();
    let rustfmt = root.path().join("rustfmt-test-bin");
    let source_dir = root.path().join("src");
    let crate_root = source_dir.join("lib.rs");
    let child = source_dir.join("child.rs");
    let cache_root = root.path().join("cache");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
    std::fs::write(&crate_root, b"mod child;\n").unwrap();
    std::fs::write(&child, b"pub fn child( ) {}\n").unwrap();
    let args = vec![crate_root.display().to_string()];

    let mut first_called = false;
    run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| {
        first_called = true;
        std::fs::write(&child, b"pub fn child() {}\n")?;
        Ok(0)
    })
    .unwrap();
    assert!(first_called);

    std::fs::write(&child, b"pub fn child( ) {}\n").unwrap();
    let mut second_called = false;
    run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| {
        second_called = true;
        std::fs::write(&child, b"pub fn child() {}\n")?;
        Ok(0)
    })
    .unwrap();

    assert!(
        second_called,
        "recursive rustfmt must re-check child modules"
    );
    assert_eq!(std::fs::read(&child).unwrap(), b"pub fn child() {}\n");
}

#[test]
fn explicit_skip_children_can_use_content_marker() {
    let _lock = CWD_TEST_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _cwd_restore = CwdRestore(std::env::current_dir().ok());
    let root = tempfile::tempdir().unwrap();
    let rustfmt = root.path().join("rustfmt-test-bin");
    let source = root.path().join("input.rs");
    let cache_root = root.path().join("cache");
    std::fs::write(&rustfmt, b"fake formatter identity").unwrap();
    std::fs::write(&source, b"fn main() {}\n").unwrap();
    let args = vec![
        "--config".to_owned(),
        "skip_children=true".to_owned(),
        source.display().to_string(),
    ];

    run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| Ok(0))
        .unwrap();
    let mut second_called = false;
    let code =
        run_rustfmt_cached_with_runner(&rustfmt, &args, root.path(), Some(&cache_root), |_| {
            second_called = true;
            Ok(0)
        })
        .unwrap();

    assert!(!second_called);
    assert_eq!(code, 0);
}

#[test]
fn skip_children_config_parser_uses_last_assignment() {
    assert!(explicitly_skips_children(&[
        "--config".to_owned(),
        "max_width=100, skip_children = TRUE".to_owned(),
    ]));
    assert!(!explicitly_skips_children(&[
        "--config=skip_children=true,skip_children=false".to_owned(),
    ]));
}

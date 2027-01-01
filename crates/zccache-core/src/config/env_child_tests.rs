use super::{DaemonConfig, DeclaredInputs, EnvKey};
#[cfg(unix)]
use std::ffi::OsString;

#[test]
fn sanitized_daemons_only_receive_their_own_configuration() {
    for (policy, crash) in [
        (DaemonConfig::Compiler, true),
        (DaemonConfig::Download, false),
    ] {
        let mut cmd = std::process::Command::new("fixture");
        policy.forward(
            &mut cmd,
            [
                ("GITHUB_TOKEN", "excluded"),
                ("NOT_ZCCACHE_CONFIG", "excluded"),
                ("ZCCACHE_NEW_OPTION", ""),
                (EnvKey::KernalApiNoCrashHandler.name(), "1"),
            ],
        );
        let vars: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(vars.len(), 1 + usize::from(crash));
        assert_eq!(
            vars[std::ffi::OsStr::new("ZCCACHE_NEW_OPTION")], // ci-lint: allow GEN-035 deliberately undeclared key
            Some(std::ffi::OsStr::new(""))
        );
        assert_eq!(
            vars.contains_key(std::ffi::OsStr::new(EnvKey::KernalApiNoCrashHandler.name())),
            crash
        );
    }
}

#[cfg(unix)]
#[test]
fn daemon_configuration_preserves_non_unicode_values() {
    use std::os::unix::ffi::OsStringExt;
    let value = OsString::from_vec(vec![0xfe, 0x80]);
    let mut cmd = std::process::Command::new("fixture");
    DaemonConfig::Download.forward(&mut cmd, [("ZCCACHE_CACHE_DIR", &value)]);
    assert_eq!(
        cmd.get_envs().next().and_then(|(_, v)| v),
        Some(value.as_os_str())
    );
}

#[test]
fn declared_inputs_keep_order_duplicates_and_missing_fallback() {
    let names = ["MISSING", "PRESENT", "EMPTY", "INVALID", "PRESENT"].map(String::from);
    let pairs = DeclaredInputs::read_with(&names, |name| match name {
        "PRESENT" => Ok("value".into()),
        "EMPTY" => Ok(String::new()),
        "INVALID" => Err(std::env::VarError::NotUnicode("invalid".into())),
        _ => Err(std::env::VarError::NotPresent),
    });
    assert_eq!(
        pairs,
        names
            .into_iter()
            .zip(["", "value", "", "", "value"].map(String::from))
            .collect::<Vec<_>>()
    );
    assert!(DeclaredInputs::snapshot(&[]).is_empty());
}

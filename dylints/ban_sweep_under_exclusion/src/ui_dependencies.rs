//! Build real facade inputs through soldr with an explicit finite budget.
use std::time::Duration;
pub(super) fn dependency_flags(bound: Duration) -> Vec<String> {
    let toolchain = zccache_core::config::EnvKey::RustupToolchain
        .var()
        .expect("explicit UI toolchain");
    let spec = zccache_core::wait::CommandSpec::new("soldr")
        .clear_env(true)
        .args([
            "rustup",
            "run",
            &toolchain,
            "cargo",
            "build",
            "--examples",
            "--message-format=json",
        ]);
    let spec = zccache_core::config::ui_build_env(spec);
    let output = zccache_core::wait::output_for(spec, bound).expect("bounded UI dependency build");
    assert_eq!(
        output.exit.raw_code(),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let messages: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let mut flags = vec!["--edition=2021".into()];
    // Newer Cargo keeps intermediate outputs in per-package directories.
    // Supplying only each facade's directory hides its transitive crates from
    // rustc. Discover every search directory from the same Cargo JSON build.
    let directories: std::collections::BTreeSet<_> = messages
        .iter()
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter_map(|message| message["filenames"].as_array())
        .flatten()
        .filter_map(|filename| filename.as_str())
        .filter_map(|filename| std::path::Path::new(filename).parent())
        .collect();
    for directory in directories {
        flags.push(format!("-Ldependency={}", directory.display()));
    }
    for name in [
        "zccache_core",
        "zccache_artifact",
        "zccache_daemon_core",
        "kernal_api",
    ] {
        let artifact = metadata_artifact(&messages, name)
            .expect("Cargo JSON must identify the real facade artifact");
        flags.push(format!("--extern={name}={}", artifact.display()));
    }
    flags
}

/// Prefer `.rmeta` over `.rlib` for `--emit=metadata` UI checks: newer Cargo/rustc
/// emits split metadata stubs in `.rlib` with full metadata in the sibling `.rmeta`.
fn metadata_artifact(messages: &[serde_json::Value], name: &str) -> Option<std::path::PathBuf> {
    messages.iter().find_map(|message| {
        if message["reason"] != "compiler-artifact" || message["target"]["name"] != name {
            return None;
        }
        let names = message["filenames"].as_array()?;
        if let Some(rmeta) = names
            .iter()
            .filter_map(|value| value.as_str())
            .find(|path| path.ends_with(".rmeta"))
        {
            return Some(std::path::PathBuf::from(rmeta));
        }
        let rlib = names
            .iter()
            .filter_map(|value| value.as_str())
            .find(|path| path.ends_with(".rlib"))?;
        let path = std::path::PathBuf::from(rlib);
        let sibling_rmeta = path.with_extension("rmeta");
        if sibling_rmeta.is_file() {
            Some(sibling_rmeta)
        } else {
            Some(path)
        }
    })
}

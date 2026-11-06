//! Build real facade inputs through soldr with an explicit finite budget.
use std::time::Duration;
pub(super) fn dependency_flags(bound: Duration) -> Vec<String> {
    let toolchain = std::env::var("RUSTUP_TOOLCHAIN").expect("explicit UI toolchain");
    let mut spec = zccache_core::wait::CommandSpec::new("soldr")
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
    // SpawnSpec 0.1.26 has clear-and-override, rather than env_remove.
    // Preserve the toolchain/wrapper environment and omit only the recursion marker.
    for (key, value) in std::env::vars_os() {
        if !key.to_string_lossy().eq_ignore_ascii_case("IN_SOLDR_PID") {
            spec = spec.env(key, value);
        }
    }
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
    flags.extend(dependency_dirs(&messages));
    for name in [
        "zccache_core",
        "zccache_artifact",
        "zccache_daemon_core",
        "kernal_api",
    ] {
        let artifact = messages
            .iter()
            .find_map(|message| {
                if message["reason"] != "compiler-artifact" || message["target"]["name"] != name {
                    return None;
                }
                message["filenames"]
                    .as_array()?
                    .iter()
                    .filter_map(|value| value.as_str())
                    .find(|name| name.ends_with(".rlib"))
            })
            .expect("Cargo JSON must identify the real facade artifact");
        let artifact = std::path::Path::new(artifact);
        flags.push(format!("--extern={name}={}", artifact.display()));
    }
    flags
}

/// One `-Ldependency` per artifact directory: Cargo's new build-dir layout
/// gives every unit its own output directory, so a facade rlib's parent no
/// longer holds its transitive dependencies (rlibs and proc-macro dylibs).
fn dependency_dirs(messages: &[serde_json::Value]) -> Vec<String> {
    let mut dirs = std::collections::BTreeSet::new();
    for message in messages {
        if message["reason"] != "compiler-artifact" {
            continue;
        }
        for name in message["filenames"].as_array().into_iter().flatten() {
            if let Some(dir) = name
                .as_str()
                .and_then(|name| std::path::Path::new(name).parent())
            {
                dirs.insert(dir.to_path_buf());
            }
        }
    }
    dirs.into_iter()
        .map(|dir| format!("-Ldependency={}", dir.display()))
        .collect()
}

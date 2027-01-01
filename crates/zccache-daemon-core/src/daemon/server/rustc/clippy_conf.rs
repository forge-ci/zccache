//! `clippy-driver` configuration, an input rustc's dependency graph misses.
//!
//! Clippy lists the file it loaded in dep-info, but nothing records that a
//! lookup found none, so adding a `clippy.toml` would replay the old verdict.

use std::path::Path;

use crate::core::NormalizedPath;

/// Clippy's own names, in its order of preference.
const FILE_NAMES: [&str; 2] = [".clippy.toml", "clippy.toml"];

/// Key material naming the configuration `clippy-driver` would load, by
/// content only so that sibling checkouts still share entries. `None` for
/// every other compiler.
pub(in crate::daemon::server) fn clippy_conf_identity(
    compiler: &Path,
    cwd: &Path,
    client_env: &[(String, String)],
) -> Option<String> {
    let name = compiler.file_name()?.to_str()?;
    if !name.starts_with("clippy-driver") {
        return None;
    }
    // Mirrors `clippy_config::lookup_conf_file`: the first directory holding
    // either name, walking up from `CLIPPY_CONF_DIR` or the manifest.
    let value = |wanted: &str| {
        client_env
            .iter()
            .find_map(|(key, value)| (key == wanted).then_some(value.as_str()))
    };
    let start = value("CLIPPY_CONF_DIR")
        .or_else(|| value("CARGO_MANIFEST_DIR"))
        .unwrap_or(".");
    let mut identity = String::from("clippy-conf");
    // Clippy fails on an empty or missing directory: never the "no config" key.
    let resolved = (!start.is_empty())
        .then(|| NormalizedPath::new(cwd).join(start))
        .and_then(|dir| NormalizedPath::canonicalize(dir.as_path()).ok());
    let Some(start) = resolved else {
        identity.push_str(":unusable-dir=");
        identity.push_str(start);
        return Some(identity);
    };
    for directory in start.as_path().ancestors() {
        let mut found = false;
        for file_name in FILE_NAMES {
            let path = NormalizedPath::new(directory).join(file_name);
            if !path.as_path().is_file() {
                continue;
            }
            found = true;
            identity.push_str(&format!(":{file_name}="));
            match crate::hash::hash_file(path.as_path()) {
                Ok(hash) => identity.push_str(&hash.to_hex()),
                Err(_) => identity.push_str("unreadable"),
            }
        }
        if found {
            break;
        }
    }
    Some(identity)
}

#[cfg(test)]
#[path = "clippy_conf_tests.rs"]
mod tests;

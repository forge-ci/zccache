//! Clippy's configuration, an input rustc's dependency graph misses.
//!
//! Clippy lists the file it loaded in dep-info, but nothing records that a
//! lookup found none, so adding a `clippy.toml` would replay the old verdict.

use std::path::Path;

use crate::core::NormalizedPath;
use crate::depgraph::RustcParsedArgs;

/// Clippy's own names, in its order of preference.
const FILE_NAMES: [&str; 2] = [".clippy.toml", "clippy.toml"];

/// Turns Clippy on inside soldr's Dylint driver, which accepts only `1`.
const DYLINT_CLIPPY_SWITCH: (&str, &str) = ("DYLINT_SOLDR_CLIPPY", "1");

/// Whether this compile runs Clippy: `clippy-driver` always does, soldr's
/// Dylint driver when its switch is on.
fn runs_clippy(compiler: &Path, client_env: &[(String, String)]) -> bool {
    let Some(name) = compiler.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with("clippy-driver")
        || (crate::compiler::is_dylint_driver(name)
            && client_env
                .iter()
                .any(|(key, value)| (key.as_str(), value.as_str()) == DYLINT_CLIPPY_SWITCH))
}

/// Key material naming the configuration Clippy would load, by content only
/// so that sibling checkouts still share entries. `None` for a compile that
/// does not run Clippy.
pub(in crate::daemon::server) fn clippy_conf_identity(
    compiler: &Path,
    cwd: &Path,
    client_env: &[(String, String)],
) -> Option<String> {
    if !runs_clippy(compiler, client_env) {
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

/// Whether the configuration differs from the one `args` was keyed with, as
/// after an edit while the compiler ran. Such a verdict must not be stored.
pub(in crate::daemon::server) fn changed_since_keyed(
    args: &RustcParsedArgs,
    compiler: &Path,
    cwd: &Path,
    client_env: &[(String, String)],
) -> bool {
    clippy_conf_identity(compiler, cwd, client_env)
        .is_some_and(|now| !args.codegen_flags.contains(&now))
}

#[cfg(test)]
#[path = "clippy_conf_tests.rs"]
mod tests;

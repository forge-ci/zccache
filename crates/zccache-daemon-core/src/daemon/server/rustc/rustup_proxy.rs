//! Resolve a rustup proxy to the toolchain `rustc` the request selected (zccache#2294).
//!
//! `~/.cargo/bin/rustc` is rustup itself: it picks a toolchain from
//! `RUSTUP_TOOLCHAIN`, then `rust-toolchain.toml` in the cwd, then the
//! default. The daemon's identity (`-vV`), `-Zls=root` and target-libdir
//! probes ran that proxy under the daemon's own environment and a private
//! cwd, so they described the host default toolchain, not the build's. That
//! made 1.98 metadata "unrecognized" and its std "unresolved" whenever the
//! default was another version. It also meant one `compiler_hash` covered every
//! toolchain reached through one proxy path.
//!
//! The fix asks the proxy for the sysroot under the request's own rustup
//! inputs and uses `<sysroot>/bin/rustc` as the identity path. Every
//! path-keyed cache downstream then separates toolchains. Anything that is not
//! provably a rustup proxy, or that does not resolve, keeps the original path.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::core::{sync::State, NormalizedPath};

const PROBE_WAIT: Duration = Duration::from_secs(30);
const STATE_WAIT: Duration = Duration::from_secs(1);
const MAX_ENTRIES: usize = 256;

/// Everything rustup's toolchain choice depends on for one request.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    proxy: NormalizedPath,
    modified: Option<SystemTime>,
    size: u64,
    toolchain: Option<String>,
    home: Option<String>,
    /// Only a toolchain-file lookup reads the cwd; an explicit
    /// `RUSTUP_TOOLCHAIN` override makes it irrelevant.
    cwd: Option<NormalizedPath>,
}

static RESOLVED: OnceLock<State<HashMap<Key, Option<NormalizedPath>>>> = OnceLock::new();

fn env_value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find_map(|(key, value)| (key == name).then_some(value.as_str()))
        .filter(|value| !value.trim().is_empty())
}

/// `rustc[.exe]` whose bytes equal a sibling `rustup[.exe]` is a rustup proxy
/// (a symlink on Unix, a hard link or copy on Windows).
fn rustup_sibling(compiler: &Path) -> Option<NormalizedPath> {
    let name = compiler.file_name()?.to_str()?;
    let extension = match name {
        "rustc" => "",
        "rustc.exe" => ".exe",
        _ => return None,
    };
    let sibling = compiler.parent()?.join(format!("rustup{extension}"));
    // Size first: never hash a real ~150 MB toolchain rustc for this check.
    if std::fs::metadata(compiler).ok()?.len() != std::fs::metadata(&sibling).ok()?.len() {
        return None;
    }
    let compiler_hash = crate::hash::hash_file(compiler).ok()?;
    let sibling_hash = crate::hash::hash_file(&sibling).ok()?;
    (compiler_hash == sibling_hash).then(|| NormalizedPath::new(sibling))
}

fn sysroot_rustc(compiler: &Path, key: &Key) -> Option<NormalizedPath> {
    rustup_sibling(compiler)?;
    let mut spec =
        super::super::compiler_spawn::compiler_identity_probe_spawn(compiler, "--print=sysroot");
    if let Some(toolchain) = &key.toolchain {
        spec = spec.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    if let Some(home) = &key.home {
        spec = spec.env("RUSTUP_HOME", home);
    }
    if let Some(cwd) = &key.cwd {
        spec = spec.current_dir(cwd.as_path());
    }
    let output = crate::core::small_tool::output_for_recorded(
        &compiler.display().to_string(),
        spec,
        PROBE_WAIT,
    )
    .ok()?;
    if output.exit.raw_code() != 0 {
        return None;
    }
    let sysroot = String::from_utf8(output.stdout).ok()?;
    let sysroot = NormalizedPath::new(sysroot.trim());
    if !sysroot.is_absolute() {
        return None;
    }
    let name = compiler.file_name()?;
    let resolved = NormalizedPath::new(sysroot.as_path().join("bin").join(name));
    // A toolchain binary is never itself the proxy; refuse a loop.
    (resolved.is_file() && rustup_sibling(resolved.as_path()).is_none()).then_some(resolved)
}

/// The real toolchain `rustc` a rustup proxy would run for this request, or
/// `compiler` unchanged when it is not a proxy or does not resolve.
pub(in crate::daemon::server) fn resolve(
    compiler: NormalizedPath,
    cwd: &Path,
    client_env: &[(String, String)],
) -> NormalizedPath {
    let Ok(metadata) = std::fs::metadata(compiler.as_path()) else {
        return compiler;
    };
    let toolchain = env_value(client_env, "RUSTUP_TOOLCHAIN").map(str::to_owned);
    let key = Key {
        proxy: compiler.clone(),
        modified: metadata.modified().ok(),
        size: metadata.len(),
        cwd: toolchain.is_none().then(|| NormalizedPath::new(cwd)),
        toolchain,
        home: env_value(client_env, "RUSTUP_HOME").map(str::to_owned),
    };
    let cache = RESOLVED.get_or_init(|| State::new(HashMap::new()));
    if let Some(known) = cache.with_blocking_for(STATE_WAIT, |cache| cache.get(&key).cloned()) {
        return known.unwrap_or(compiler);
    }
    let resolved = sysroot_rustc(compiler.as_path(), &key);
    cache.with_blocking_for(STATE_WAIT, |cache| {
        if cache.len() >= MAX_ENTRIES {
            if let Some(old) = cache.keys().next().cloned() {
                cache.remove(&old);
            }
        }
        cache.insert(key, resolved.clone());
    });
    resolved.unwrap_or(compiler)
}

#[cfg(test)]
#[path = "rustup_proxy_tests.rs"]
mod tests;

//! Which file may be deployed as the daemon (#2577).
//!
//! The daemon is a copy of the multicall `zccache` binary. A process that
//! hosts this library without being that binary (the Python extension module)
//! must look up an installed `zccache`: copying itself would deploy, for
//! example, the Python interpreter under the daemon's name.

use super::*;
use kernal_api::SpawnSpec;

/// Bound on `<candidate> --version`.
const VERSION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

static HOST_SCRIPT_DIRS: std::sync::OnceLock<Vec<NormalizedPath>> = std::sync::OnceLock::new();

/// Tell the daemon lookup where the host's installer puts executables.
///
/// The Python module calls this when it loads. A virtual environment's
/// interpreter resolves to the base installation, so its script directory
/// cannot be derived from the running executable. The first call wins.
pub fn register_host_script_dirs(dirs: Vec<NormalizedPath>) {
    let _ = HOST_SCRIPT_DIRS.set(dirs);
}

/// The multicall binary this process may deploy as the daemon.
///
/// # Errors
///
/// Says which candidates were rejected, and why, when none is usable.
pub(super) fn daemon_source() -> Result<NormalizedPath, String> {
    let host = crate::platform::executable::current_image()
        .map_err(|e| format!("cannot resolve current executable to deploy daemon: {e}"))?;
    let name = crate::platform::executable::native_name(std::ffi::OsStr::new("zccache"));
    select_source(
        &host,
        HOST_SCRIPT_DIRS.get().map_or(&[], Vec::as_slice),
        || crate::platform::executable::find_on_path(&name).map(Into::into),
        &name,
        probe_version,
    )
}

fn select_source(
    host: &Path,
    script_dirs: &[NormalizedPath],
    find_on_path: impl FnOnce() -> Option<NormalizedPath>,
    name: &std::ffi::OsStr,
    version_of: impl Fn(&Path) -> Result<String, String>,
) -> Result<NormalizedPath, String> {
    if crate::cli::multicall::is_multicall_image(host) {
        return Ok(host.into());
    }
    let mut rejected = Vec::new();
    let installed = script_dirs
        .iter()
        .map(|dir| dir.as_path())
        .chain(host.parent())
        .map(|dir| NormalizedPath::from(dir.join(name)))
        .filter(|candidate| candidate.is_file());
    for candidate in installed.chain(std::iter::once_with(find_on_path).flatten()) {
        // The copy goes into this version's directory, so another version
        // there would pass for this one.
        match version_of(candidate.as_path()) {
            Ok(version) if version == crate::core::VERSION => return Ok(candidate),
            Ok(version) => {
                rejected.push(format!("{} is version {version}", candidate.display()));
            }
            Err(error) => rejected.push(format!("{}: {error}", candidate.display())),
        }
    }
    let detail = if rejected.is_empty() {
        "none is installed beside it or on PATH".to_string()
    } else {
        rejected.join("; ")
    };
    Err(format!(
        "cannot start the zccache daemon from {}: it needs the zccache {} executable, and {detail}",
        host.display(),
        crate::core::VERSION,
    ))
}

fn probe_version(binary: &Path) -> Result<String, String> {
    let output = crate::core::small_tool::output_for_recorded(
        &binary.display().to_string(),
        SpawnSpec::new(binary).arg("--version"),
        VERSION_PROBE_TIMEOUT,
    )
    .map_err(|error| format!("--version failed: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut words = stdout.split_whitespace();
    match (words.next(), words.next()) {
        (Some("zccache"), Some(version)) if output.exit.raw_code() == 0 => Ok(version.to_string()),
        _ => Err("--version did not identify zccache".to_string()),
    }
}

#[cfg(test)]
#[path = "daemon_source_tests.rs"]
mod tests;

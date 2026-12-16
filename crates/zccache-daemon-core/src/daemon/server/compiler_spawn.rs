//! The one owner of compiler `SpawnSpec` construction in the daemon (#2027).
//!
//! Every compiler child the daemon runs is one of two kinds:
//!
//! - [`user_compile_spawn`]: the user's compile. Its argv passes through
//!   exactly as given (or as the response file that carries it).
//! - [`internal_scan_spawn`]: a run zccache makes for itself that changes the
//!   user's job type (`-M`, `-E`, `-fsyntax-only`, `-###`, include probes).
//!   Clang reports linker inputs as unused only because the job type changed,
//!   so that warning describes zccache's rewrite, not the user's code. The
//!   scan therefore appends the family's suppression flag last, and its
//!   callers must fail open: a failed scan disables the optimization, never
//!   the user's compile (see [`log_internal_scan_failure`]).
//!
//! `crates/zccache-daemon-core/clippy.toml` bans `kernal_api::SpawnSpec::new`
//! everywhere else in this crate, so a new compiler run has to pick one of
//! these constructors.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use zccache_core::config::SpawnSpecEnvExt as _;

use crate::compiler::response_file::TempResponseFile;
use crate::compiler::CompilerFamily;

/// Clang's suppression for warnings caused by a changed job type. GCC
/// accepts and ignores unknown `-Wno-*` flags, so the GNU family shares it.
pub(in crate::daemon) const UNUSED_ARGUMENT_SUPPRESSION: &str = "-Wno-unused-command-line-argument";

/// Spawn the user's compile with its argv unchanged.
#[allow(
    clippy::disallowed_methods,
    reason = "#2027: the compiler spawn module owns SpawnSpec construction"
)]
pub(in crate::daemon) fn user_compile_spawn(
    compiler: &Path,
    cwd: &Path,
    args: &[String],
    response_file: Option<&TempResponseFile>,
) -> kernal_api::SpawnSpec {
    let builder = kernal_api::SpawnSpec::new(compiler).current_dir(cwd);
    match response_file {
        Some(response_file) => builder.arg(response_file.at_arg()),
        None => builder.args(args),
    }
}

/// Spawn a compiler identity probe (`--version`, `-vV`, `-V`). It reads no
/// sources and its output is hashed, so its argv is exactly `flag`.
#[allow(
    clippy::disallowed_methods,
    reason = "#2027: the compiler spawn module owns SpawnSpec construction"
)]
pub(in crate::daemon) fn compiler_identity_probe_spawn(
    compiler: impl Into<std::ffi::OsString>,
    flag: &str,
) -> kernal_api::SpawnSpec {
    kernal_api::SpawnSpec::new(compiler).arg(flag)
}

/// Extract rustup-selection variables from a client compile environment so
/// internal rustc probes (`-vV`, `-Zls=root`, `--print=target-libdir`) select
/// the same toolchain as the user compile when invoked via a rustup proxy.
pub(in crate::daemon) fn rustup_probe_env(
    client_env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = client_env
        .iter()
        .filter(|(key, _)| {
            key.eq_ignore_ascii_case("RUSTUP_TOOLCHAIN")
                || key.eq_ignore_ascii_case("RUSTUP_HOME")
                || key.eq_ignore_ascii_case("CARGO_HOME")
        })
        .cloned()
        .collect();
    env.sort();
    env
}

/// Apply rustup-selection environment variables to an internal rustc probe.
pub(in crate::daemon) fn apply_rustup_probe_env(
    spec: kernal_api::SpawnSpec,
    client_env: &[(String, String)],
) -> kernal_api::SpawnSpec {
    super::client_env::overlay_probe_env(spec, rustup_probe_env(client_env))
}

/// Inspect compiled metadata only. Bootstrap never reaches user compilations.
pub(in crate::daemon) fn rustc_library_metadata_probe_spawn(
    compiler: &Path,
    library: &Path,
    probe_cwd: &Path,
    client_env: &[(String, String)],
) -> kernal_api::SpawnSpec {
    apply_rustup_probe_env(
        compiler_identity_probe_spawn(compiler, "-Zls=root")
            .arg(library)
            .env_key(zccache_core::config::EnvKey::RustcBootstrap, "1")
            .current_dir(probe_cwd),
        client_env,
    )
}

/// Resolve the compiler-owned library directory for a metadata target triple.
pub(in crate::daemon) fn rustc_target_library_probe_spawn(
    compiler: &Path,
    triple: Option<&str>,
    probe_cwd: &Path,
    client_env: &[(String, String)],
) -> kernal_api::SpawnSpec {
    let spec = apply_rustup_probe_env(
        compiler_identity_probe_spawn(compiler, "--print=target-libdir").current_dir(probe_cwd),
        client_env,
    );
    match triple {
        Some(triple) => spec.arg("--target").arg(triple),
        None => spec,
    }
}

/// The argv an internal scan runs: `scan_args` plus the family's
/// unused-argument suppression as the last option. Options must precede a
/// `--` separator (everything after it is an input), so the flag lands just
/// before it. Later `-W` flags win, so this also neutralizes a user's
/// `-Werror=unused-command-line-argument` for the scan only.
pub(in crate::daemon) fn scan_safe_args(
    family: CompilerFamily,
    scan_args: &[String],
) -> Vec<String> {
    let mut args = scan_args.to_vec();
    if matches!(family, CompilerFamily::Clang | CompilerFamily::Gcc) {
        let insertion = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        args.insert(insertion, UNUSED_ARGUMENT_SUPPRESSION.to_owned());
    }
    // MSVC (cl.exe, clang-cl) has no unused-input diagnostic for these
    // probes, and Rust tools never run as scans: no flag for them.
    args
}

/// An internal scan's spawn spec plus the response file it reads, which must
/// outlive the child.
pub(in crate::daemon) struct InternalScanSpawn {
    spec: kernal_api::SpawnSpec,
    response_file: Option<TempResponseFile>,
}

impl InternalScanSpawn {
    /// The spec to run, and the response-file guard to hold until it exits.
    pub(in crate::daemon) fn into_parts(self) -> (kernal_api::SpawnSpec, Option<TempResponseFile>) {
        (self.spec, self.response_file)
    }
}

/// Assemble the literal driver argv for an internal scan.
///
/// `driver_prefix` always stays outside any generated response file so native
/// compiler launchers classify the literal driver action (such as `-E`) before
/// Clang expands `@response` files.
pub(in crate::daemon) fn scan_driver_args(
    driver_prefix: &[&str],
    args: &[String],
    response_at_arg: Option<String>,
) -> Vec<String> {
    let mut driver: Vec<String> = driver_prefix.iter().map(|arg| (*arg).to_owned()).collect();
    driver.extend(response_at_arg.map_or_else(|| args.to_vec(), |file| vec![file]));
    driver
}

/// Spawn a zccache-internal compiler run. The suppression flag from
/// [`scan_safe_args`] is applied before any response file is written, so it
/// lands inside the response file when one is needed. Callers must treat
/// every failure as "skip the optimization" and log it through
/// [`log_internal_scan_failure`].
pub(in crate::daemon) fn internal_scan_spawn(
    compiler: &Path,
    family: CompilerFamily,
    scan_args: &[String],
    cwd: Option<&Path>,
    response_file_dir: Option<&Path>,
) -> std::io::Result<InternalScanSpawn> {
    internal_scan_spawn_with_prefix(compiler, family, &[], scan_args, cwd, response_file_dir)
}

/// Spawn a zccache-internal compiler run while keeping `driver_prefix` in the
/// literal driver argv even when the remaining flags move into a response file.
#[allow(
    clippy::disallowed_methods,
    reason = "#2027: the compiler spawn module owns SpawnSpec construction"
)]
pub(in crate::daemon) fn internal_scan_spawn_with_prefix(
    compiler: &Path,
    family: CompilerFamily,
    driver_prefix: &[&str],
    scan_args: &[String],
    cwd: Option<&Path>,
    response_file_dir: Option<&Path>,
) -> std::io::Result<InternalScanSpawn> {
    let args = scan_safe_args(family, scan_args);
    let response_file = match response_file_dir {
        Some(directory) => {
            crate::compiler::response_file::write_response_file_if_needed(&args, directory, family)?
        }
        None => None,
    };
    let mut spec = kernal_api::SpawnSpec::new(compiler);
    if let Some(cwd) = cwd {
        spec = spec.current_dir(cwd);
    }
    let driver_args = scan_driver_args(
        driver_prefix,
        &args,
        response_file.as_ref().map(|file| file.at_arg()),
    );
    spec = spec.args(driver_args);
    Ok(InternalScanSpawn {
        spec,
        response_file,
    })
}

static SCAN_FAILURE_LOGGED: AtomicBool = AtomicBool::new(false);

/// Record that an internal scan failed and the compile is falling back.
/// The first failure warns; repeats log at debug so a broken toolchain does
/// not flood the daemon log with one line per compile.
pub(in crate::daemon) fn log_internal_scan_failure(scan: &str, error: &dyn std::fmt::Display) {
    if SCAN_FAILURE_LOGGED.swap(true, Ordering::Relaxed) {
        tracing::debug!(scan, %error, "internal compiler scan failed; compiling without it");
    } else {
        tracing::warn!(
            scan,
            %error,
            "internal compiler scan failed; compiling without it (further failures log at debug)"
        );
    }
}

#[cfg(test)]
#[path = "compiler_spawn_tests.rs"]
mod tests;

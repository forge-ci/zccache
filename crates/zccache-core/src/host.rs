//! zccache-owned host policy shared by core configuration and diagnostics.
//!
//! This module intentionally contains product policy only: environment-first
//! home selection, Defender PowerShell behavior, and legacy non-Windows
//! elevation semantics. Native target and elevation observations delegate to
//! kernal-api.

use std::ffi::OsStr;
use std::path::Path;

use crate::NormalizedPath;

pub use kernal_api::platform::host::{
    available_parallelism, target_is_linux as is_linux, target_is_macos as is_macos,
    target_is_windows as is_windows,
};

pub fn os() -> &'static str {
    kernal_api::platform::host::process_target().os
}

pub fn arch() -> &'static str {
    kernal_api::platform::host::process_target().architecture
}

/// Typed operating-system classification for a Rust/compiler target triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetOs {
    Windows,
    MacOs,
    Linux,
    Other,
}

/// Typed target triple classification (OS + ABI/environment where relevant).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetTriple {
    pub os: TargetOs,
    pub is_msvc: bool,
}

impl TargetTriple {
    /// Parse OS and MSVC-ABI classification from a target triple string.
    #[must_use]
    pub fn parse(triple: &str) -> Self {
        let mut os = TargetOs::Other;
        let mut is_msvc = false;
        let mut is_pc_vendor = false;
        let mut is_apple = false;
        for part in triple.split('-') {
            match part {
                "windows" => os = TargetOs::Windows,
                "darwin" | "ios" | "tvos" | "watchos" | "visionos" => os = TargetOs::MacOs,
                "apple" => is_apple = true,
                "linux" => os = TargetOs::Linux,
                "pc" => is_pc_vendor = true,
                "msvc" => is_msvc = true,
                _ => {}
            }
        }
        if is_apple && os == TargetOs::Other {
            os = TargetOs::MacOs;
        }
        Self {
            os,
            is_msvc: os == TargetOs::Windows && is_pc_vendor && is_msvc,
        }
    }

    /// Classification for the current host process.
    #[must_use]
    pub fn for_host() -> Self {
        let os = if is_windows() {
            TargetOs::Windows
        } else if is_macos() {
            TargetOs::MacOs
        } else if is_linux() {
            TargetOs::Linux
        } else {
            TargetOs::Other
        };
        Self {
            os,
            is_msvc: os == TargetOs::Windows,
        }
    }

    /// Classify an optional explicit `--target` triple, falling back to host.
    #[must_use]
    pub fn from_optional(triple: Option<&str>) -> Self {
        match triple {
            Some(value) => Self::parse(value),
            None => Self::for_host(),
        }
    }
}

/// Whether rustc names a target's libraries the MSVC way because its triple
/// ends in `-msvc`.
///
/// [`TargetTriple::is_msvc`] also requires Windows and the `pc` vendor; this
/// predicate accepts every vendor (`x86_64-win7-windows-msvc`).
#[must_use]
pub fn triple_has_msvc_suffix(triple: &str) -> bool {
    triple.ends_with("-msvc")
}

/// Preserve zccache's environment-first home namespace selection.
pub fn home_dir() -> Option<NormalizedPath> {
    crate::config::EnvKey::Home
        .get_os()
        .or_else(|| {
            is_windows()
                .then(|| crate::config::EnvKey::Userprofile.get_os())
                .flatten()
        })
        .map(NormalizedPath::new)
}

/// Opaque raw host inputs for native-CPU cache-key salting.
///
/// Labels, ordering, and the PID fallback are zccache cache-key
/// compatibility policy. Callers must hash the result before persistence.
#[must_use]
pub fn cpu_identity_material() -> String {
    let target_os = os();
    let (machine_id, host_label, hostname) = match TargetTriple::for_host().os {
        TargetOs::Linux => (
            std::fs::read_to_string("/etc/machine-id")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| value.trim().to_owned()),
            "HOSTNAME",
            crate::config::EnvKey::Hostname.get_os(),
        ),
        TargetOs::MacOs => (None, "HOSTNAME", crate::config::EnvKey::Hostname.get_os()),
        TargetOs::Windows => (
            None,
            "COMPUTERNAME",
            crate::config::EnvKey::Computername.get_os(),
        ),
        TargetOs::Other => (None, "HOSTNAME", crate::config::EnvKey::Hostname.get_os()),
    };
    let features = kernal_api::platform::host::cpu_compatibility_features();
    cpu_identity_material_from_parts(
        arch(),
        target_os,
        machine_id.as_deref(),
        host_label,
        hostname.as_deref(),
        std::process::id(),
        &features,
    )
}

fn cpu_identity_material_from_parts(
    architecture: &str,
    target_os: &str,
    machine_id: Option<&str>,
    host_label: &str,
    hostname: Option<&OsStr>,
    process_id: u32,
    features: &[&str],
) -> String {
    let mut material = format!("arch={architecture}\0os={target_os}");
    if let Some(machine_id) = machine_id.filter(|value| !value.is_empty()) {
        material.push_str("\0machine-id=");
        material.push_str(machine_id);
    }
    if let Some(hostname) = hostname {
        material.push('\0');
        material.push_str(host_label);
        material.push('=');
        material.push_str(&hostname.to_string_lossy());
    } else if machine_id.is_none_or(str::is_empty) {
        material.push_str("\0pid=");
        material.push_str(&process_id.to_string());
    }
    for feature in features {
        material.push_str("\0feature=");
        material.push_str(feature);
    }
    material
}

/// Preserve the legacy Defender exemption off Windows.
pub fn is_elevated() -> bool {
    if is_windows() {
        kernal_api::platform::host::is_elevated().unwrap_or(false)
    } else {
        true
    }
}

#[derive(Debug)]
pub enum DefenderError {
    Unsupported,
    PowerShellNotFound,
    CommandFailed {
        exit_code: Option<i32>,
        stderr: String,
    },
    OutputParse(String),
    Io(std::io::Error),
}

pub fn defender_exclusions() -> Result<Vec<NormalizedPath>, DefenderError> {
    if !is_windows() {
        return Err(DefenderError::Unsupported);
    }
    let raw = run_powershell(&[
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "(Get-MpPreference).ExclusionPath",
    ])?;
    Ok(raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(NormalizedPath::new)
        .collect())
}

pub fn add_defender_exclusion(path: &Path) -> Result<(), DefenderError> {
    mutate_defender("Add-MpPreference", path)
}

pub fn remove_defender_exclusion(path: &Path) -> Result<(), DefenderError> {
    mutate_defender("Remove-MpPreference", path)
}

fn mutate_defender(command: &str, path: &Path) -> Result<(), DefenderError> {
    if !is_windows() {
        return Err(DefenderError::Unsupported);
    }
    let quoted = format!("'{}'", path.to_string_lossy().replace('\'', "''"));
    run_powershell(&[
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &format!("{command} -ExclusionPath {quoted}"),
    ])?;
    Ok(())
}

fn run_powershell(args: &[&str]) -> Result<String, DefenderError> {
    let mut command = std::process::Command::new("powershell.exe");
    command.args(args);
    let output = kernal_api::platform::process::foreground_output(&mut command)
        .map_err(map_powershell_error)?;
    if !output.status.success() {
        return Err(DefenderError::CommandFailed {
            exit_code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    String::from_utf8(output.stdout).map_err(|error| DefenderError::OutputParse(error.to_string()))
}

fn map_powershell_error(error: std::io::Error) -> DefenderError {
    if error.kind() == std::io::ErrorKind::NotFound {
        DefenderError::PowerShellNotFound
    } else {
        DefenderError::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_identity_material_retains_labels_order_and_fallbacks() {
        let material = cpu_identity_material_from_parts(
            "x86_64",
            "linux",
            Some("machine"),
            "HOSTNAME",
            Some(OsStr::new("builder")),
            42,
            &["sse2", "avx2"],
        );
        assert_eq!(
            material,
            "arch=x86_64\0os=linux\0machine-id=machine\0HOSTNAME=builder\0feature=sse2\0feature=avx2"
        );
        assert_eq!(
            cpu_identity_material_from_parts(
                "x86_64",
                "windows",
                None,
                "COMPUTERNAME",
                None,
                42,
                &[],
            ),
            "arch=x86_64\0os=windows\0pid=42"
        );
    }

    #[test]
    fn cpu_identity_material_is_present_and_stable_within_a_process() {
        assert!(!cpu_identity_material().is_empty());
        assert_eq!(cpu_identity_material(), cpu_identity_material());
    }

    #[test]
    fn target_triple_parses_os_and_msvc() {
        let win_msvc = TargetTriple::parse("x86_64-pc-windows-msvc");
        assert_eq!(win_msvc.os, TargetOs::Windows);
        assert!(win_msvc.is_msvc);

        let win_gnu = TargetTriple::parse("x86_64-pc-windows-gnu");
        assert_eq!(win_gnu.os, TargetOs::Windows);
        assert!(!win_gnu.is_msvc);

        let mac = TargetTriple::parse("aarch64-apple-darwin");
        assert_eq!(mac.os, TargetOs::MacOs);
        assert!(!mac.is_msvc);

        let linux = TargetTriple::parse("x86_64-unknown-linux-musl");
        assert_eq!(linux.os, TargetOs::Linux);
        assert!(!linux.is_msvc);
    }
}

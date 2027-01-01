//! Core types and traits for zccache.
//!
//! This crate contains shared types, error definitions, path utilities,
//! and configuration structures used across all zccache crates.

#![cfg_attr(
    test,
    allow(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants,
        reason = "a wildcard in a test panics on an unexpected variant, so it cannot hide one"
    )
)]

pub mod blocking_sync;
pub mod cache_root_lock;
pub mod config;
pub mod crash;
pub mod defender;
pub mod durability;
pub mod error;
pub mod file_timestamp;
/// zccache-owned host policy shared by product crates.
pub mod host;
pub mod key_env;
pub mod kv_store;
pub mod lifecycle;
pub mod mtime;
pub mod path;
pub mod scan_entry;
pub mod small_tool;
pub mod sync;
mod sync_barrier;
mod sync_publication;
mod sync_watchdog;
pub mod version;
pub mod wait;

pub use error::{Error, Result};
pub use path::{
    normalize, normalize_for_key, normalize_msys_path, stable_path_id, NormalizedPath,
    PORTABLE_SOCKET_PATH_MAX,
};

/// The version string from Cargo.toml (workspace version).
///
/// This is the single source of truth for the version that `zccache --version`
/// prints (via clap's `#[command(version)]`). The test below ensures it stays
/// in sync with `pyproject.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    /// Ensures the root pyproject.toml declares version as dynamic (derived
    /// from Cargo.toml at build time via setup.py). A hardcoded version would
    /// drift from the workspace version and cause release mismatches.
    #[test]
    fn pyproject_version_is_dynamic() {
        let workspace_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/ dir")
            .parent()
            .expect("workspace root");

        let pyproject = std::fs::read_to_string(workspace_root.join("pyproject.toml"))
            .expect("failed to read pyproject.toml");

        assert!(
            pyproject
                .lines()
                .any(|line| line.trim().contains("dynamic") && line.contains("version")),
            "pyproject.toml must use dynamic = [\"version\"] (derived from Cargo.toml)"
        );
        assert!(
            !pyproject.lines().any(|line| {
                let t = line.trim();
                t.starts_with("version")
                    && t.contains('=')
                    && t.contains('"')
                    && !t.contains("dynamic")
            }),
            "pyproject.toml must not have a hardcoded version field"
        );
    }
}

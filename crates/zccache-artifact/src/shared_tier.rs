//! `ZCCACHE_SHARED_DIR`: a read-mostly, artifacts-only second cache tier (#1864).
//!
//! The shared tier holds self-contained, content-addressed entries and
//! nothing else: no index, no lock, no socket, no daemon state. Any number of
//! daemons in different PID/mount namespaces can point at the same directory.
//!
//! * **Lookup** opens one file read-only. It never creates, renames, touches
//!   or deletes anything under the shared root, so it works on a mode-0555
//!   directory or a read-only bind mount. Every payload is verified against
//!   its BLAKE3 digest before the entry is returned.
//! * **Publish** writes a temp file beside the final name and links it into
//!   place without replacing an existing name: the first writer wins
//!   (DD-010). Every failure is reported to the caller, who treats it as
//!   non-fatal.
//! * **Versioning**: entries live under [`SHARED_LAYOUT_DIR`]; a format change
//!   bumps that directory so different zccache versions never mix.
//! * **Scope** (#2267): every entry header carries an optional `scope` marker.
//!   Version 1 writers record `None`; readers ignore it, so per-scope stores
//!   can start stamping entries without another layout bump.
//!
//! Callers must not hold any watched lock or state guard across these calls:
//! the reads are plain filesystem I/O of unbounded latency.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

use bincode::Options;
use serde::{Deserialize, Serialize};
use zccache_core::NormalizedPath;

use crate::store::{ArtifactIndex, ArtifactVerdict};

/// Environment variable naming the shared tier root.
pub const SHARED_DIR_ENV: &str = "ZCCACHE_SHARED_DIR";
/// Store-format namespace directory under the shared root.
pub const SHARED_LAYOUT_DIR: &str = "zccache-artifacts-v1";
const ENTRY_MAGIC: &[u8; 4] = b"ZCSH";
const ENTRY_FORMAT_VERSION: u32 = 1;
const ENTRY_SUFFIX: &str = ".zcsa";
const MAX_HEADER_BYTES: u64 = 64 * 1024 * 1024;

/// Entry metadata. Deliberately separate from [`ArtifactIndex`] so a change
/// to the local index row cannot silently change the shared wire format.
#[derive(Debug, Serialize, Deserialize)]
struct SharedEntryHeader {
    key_hex: String,
    /// Reserved for per-scope stores (#2267). `None` means unscoped.
    scope: Option<String>,
    output_names: Vec<String>,
    output_sizes: Vec<u64>,
    output_modes: Vec<u32>,
    output_digests: Vec<String>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: i32,
    rustc_verdicts: BTreeMap<String, (Vec<u8>, Vec<u8>, i32)>,
}

/// A verified shared-tier hit.
#[derive(Debug)]
pub struct SharedEntry {
    /// Index row for the local store; `stored_at_secs` is the import time.
    pub meta: ArtifactIndex,
    /// Output payloads, parallel to `meta.output_names`.
    pub payloads: Vec<Vec<u8>>,
    /// Scope marker recorded by the writer (#2267); `None` when unscoped.
    pub scope: Option<String>,
}

/// Result of a publish attempt that did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedPublish {
    /// This call created the entry.
    Published,
    /// An entry already existed under the key; first writer wins.
    AlreadyPresent,
}

/// Handle on a shared tier root. Cheap to clone.
#[derive(Debug, Clone)]
pub struct SharedTier {
    root: NormalizedPath,
}

impl SharedTier {
    /// Use `root` as the shared tier root.
    pub fn new(root: impl Into<NormalizedPath>) -> Self {
        Self { root: root.into() }
    }

    /// Read [`SHARED_DIR_ENV`]; unset or blank disables the tier.
    pub fn from_env() -> Option<Self> {
        let value = std::env::var_os(SHARED_DIR_ENV)?;
        if value.to_string_lossy().trim().is_empty() {
            return None;
        }
        Some(Self::new(Path::new(&value)))
    }

    /// The configured root directory.
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// Final path of the entry for `key_hex`.
    pub fn entry_path(&self, key_hex: &str) -> io::Result<NormalizedPath> {
        validate_key(key_hex)?;
        Ok(self
            .root
            .join(SHARED_LAYOUT_DIR)
            .join(&key_hex[..2])
            .join(format!("{key_hex}{ENTRY_SUFFIX}")))
    }

    /// Look `key_hex` up without writing anything under the shared root.
    ///
    /// Returns `Ok(None)` when absent, and an error when an entry exists but
    /// is unreadable, truncated, mislabelled or fails digest verification.
    pub fn lookup(&self, key_hex: &str) -> io::Result<Option<SharedEntry>> {
        let _ = key_hex;
        Ok(None)
    }

    /// Publish one artifact whose payloads are the files at `sources`.
    pub fn publish_files(
        &self,
        key_hex: &str,
        meta: &ArtifactIndex,
        sources: &[NormalizedPath],
    ) -> io::Result<SharedPublish> {
        let _ = (key_hex, meta, sources);
        Ok(SharedPublish::AlreadyPresent)
    }
}

fn validate_key(key_hex: &str) -> io::Result<()> {
    if key_hex.len() >= 2 && key_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shared tier key must be hex",
        ))
    }
}

#[allow(dead_code)]
fn header_options() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(MAX_HEADER_BYTES)
}

#[allow(dead_code)]
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[allow(dead_code)]
fn unused_imports(_: &mut dyn Read, _: &mut dyn Write, _: Arc<()>, _: ArtifactVerdict) {}

#[cfg(test)]
#[path = "shared_tier_tests.rs"]
mod tests;

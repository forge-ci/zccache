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
use std::io::{self, Write};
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
        let value = zccache_core::config::EnvKey::ZccacheSharedDir.get_os()?;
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
        let path = self.entry_path(key_hex)?;
        let bytes = match std::fs::read(path.as_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        decode_entry(key_hex, &bytes).map(Some)
    }

    /// [`Self::lookup`] for a daemon running in `scope` (#2267): an entry
    /// stamped with a different scope is a miss. Unstamped (`shared`) entries
    /// serve every scope. Like `lookup`, this never writes.
    pub fn lookup_for_scope(
        &self,
        key_hex: &str,
        scope: Option<&str>,
    ) -> io::Result<Option<SharedEntry>> {
        Ok(self
            .lookup(key_hex)?
            .filter(|entry| entry.scope.is_none() || entry.scope.as_deref() == scope))
    }

    /// Publish one artifact whose payloads are the files at `sources`.
    ///
    /// The entry is assembled in a temp file in the destination shard and
    /// linked into place without replacing an existing name.
    pub fn publish_files(
        &self,
        key_hex: &str,
        meta: &ArtifactIndex,
        sources: &[NormalizedPath],
    ) -> io::Result<SharedPublish> {
        if self.entry_path(key_hex)?.as_path().exists() {
            return Ok(SharedPublish::AlreadyPresent);
        }
        let payloads = sources
            .iter()
            .map(|source| std::fs::read(source.as_path()))
            .collect::<io::Result<Vec<_>>>()?;
        self.publish(key_hex, meta, &payloads)
    }

    /// Publish one artifact from in-memory payloads (parallel to
    /// `meta.output_names`). First writer wins; nothing is ever replaced.
    pub fn publish(
        &self,
        key_hex: &str,
        meta: &ArtifactIndex,
        payloads: &[Vec<u8>],
    ) -> io::Result<SharedPublish> {
        self.publish_scoped(key_hex, meta, payloads, None)
    }

    /// [`Self::publish`], stamping the entry with `scope` (#2267). `None`
    /// is the `shared` marker: any scope may consume the entry.
    pub fn publish_scoped(
        &self,
        key_hex: &str,
        meta: &ArtifactIndex,
        payloads: &[Vec<u8>],
        scope: Option<&str>,
    ) -> io::Result<SharedPublish> {
        let path = self.entry_path(key_hex)?;
        if path.as_path().exists() {
            return Ok(SharedPublish::AlreadyPresent);
        }
        if payloads.len() != meta.output_sizes.len() || payloads.len() != meta.output_names.len() {
            return Err(invalid("shared tier publish: output count mismatch"));
        }
        if payloads
            .iter()
            .zip(&meta.output_sizes)
            .any(|(bytes, &size)| bytes.len() as u64 != size)
        {
            return Err(invalid("shared tier publish: payload size mismatch"));
        }
        let header = SharedEntryHeader {
            key_hex: key_hex.to_string(),
            scope: scope.map(str::to_string),
            output_names: meta.output_names.to_vec(),
            output_sizes: meta.output_sizes.clone(),
            output_modes: meta.output_modes.clone(),
            output_digests: payloads.iter().map(|bytes| digest_hex(bytes)).collect(),
            stdout: meta.stdout.to_vec(),
            stderr: meta.stderr.to_vec(),
            exit_code: meta.exit_code,
            rustc_verdicts: meta
                .rustc_verdicts
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        (v.stdout.to_vec(), v.stderr.to_vec(), v.exit_code),
                    )
                })
                .collect(),
        };
        let header_bytes = header_options()
            .serialize(&header)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let shard = path
            .as_path()
            .parent()
            .ok_or_else(|| invalid("shared tier entry has no parent"))?;
        std::fs::create_dir_all(shard)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".tmp-")
            .tempfile_in(shard)?;
        {
            let file = temp.as_file_mut();
            file.write_all(ENTRY_MAGIC)?;
            file.write_all(&ENTRY_FORMAT_VERSION.to_le_bytes())?;
            file.write_all(&(header_bytes.len() as u64).to_le_bytes())?;
            file.write_all(&header_bytes)?;
            for bytes in payloads {
                file.write_all(bytes)?;
            }
        }
        match temp.into_temp_path().persist_noclobber(path.as_path()) {
            Ok(_) => Ok(SharedPublish::Published),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(SharedPublish::AlreadyPresent)
            }
            Err(error) => Err(error.error),
        }
    }
}

fn digest_hex(bytes: &[u8]) -> String {
    kernal_api::hash::blake3_bytes(bytes).to_hex().to_string()
}

fn decode_entry(key_hex: &str, bytes: &[u8]) -> io::Result<SharedEntry> {
    const PREFIX: usize = 4 + 4 + 8;
    if bytes.len() < PREFIX || &bytes[..4] != ENTRY_MAGIC {
        return Err(invalid("shared tier entry: bad magic"));
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != ENTRY_FORMAT_VERSION {
        return Err(invalid("shared tier entry: unsupported format version"));
    }
    let header_len = u64::from_le_bytes(
        bytes[8..16]
            .try_into()
            .map_err(|_| invalid("shared tier entry: short header"))?,
    );
    if header_len > MAX_HEADER_BYTES || header_len > (bytes.len() - PREFIX) as u64 {
        return Err(invalid("shared tier entry: header length out of range"));
    }
    let header_end = PREFIX + header_len as usize;
    let header: SharedEntryHeader = header_options()
        .deserialize(&bytes[PREFIX..header_end])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if header.key_hex != key_hex {
        return Err(invalid("shared tier entry: key mismatch"));
    }
    let count = header.output_sizes.len();
    if header.output_names.len() != count
        || header.output_digests.len() != count
        || (!header.output_modes.is_empty() && header.output_modes.len() != count)
    {
        return Err(invalid("shared tier entry: inconsistent output table"));
    }
    let total: u64 = header
        .output_sizes
        .iter()
        .try_fold(0u64, |acc, &size| acc.checked_add(size))
        .ok_or_else(|| invalid("shared tier entry: size overflow"))?;
    if (bytes.len() - header_end) as u64 != total {
        return Err(invalid("shared tier entry: payload length mismatch"));
    }
    let mut offset = header_end;
    let mut payloads = Vec::with_capacity(count);
    for (&size, digest) in header.output_sizes.iter().zip(&header.output_digests) {
        let end = offset + size as usize;
        let payload = &bytes[offset..end];
        if &digest_hex(payload) != digest {
            return Err(invalid("shared tier entry: payload digest mismatch"));
        }
        payloads.push(payload.to_vec());
        offset = end;
    }
    let mut meta = ArtifactIndex::new(
        header.output_names,
        header.output_sizes,
        header.stdout,
        header.stderr,
        header.exit_code,
    );
    meta.output_modes = header.output_modes;
    meta.rustc_verdicts = header
        .rustc_verdicts
        .into_iter()
        .map(|(k, (stdout, stderr, exit_code))| {
            (
                k,
                ArtifactVerdict {
                    stdout: Arc::new(stdout),
                    stderr: Arc::new(stderr),
                    exit_code,
                },
            )
        })
        .collect();
    Ok(SharedEntry {
        meta,
        payloads,
        scope: header.scope,
    })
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

fn header_options() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(MAX_HEADER_BYTES)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[path = "shared_tier_tests.rs"]
mod tests;

//! Backward-compatible bincode decoding for prior [`ArtifactIndex`] row shapes.
//!
//! Bincode encodes structs positionally, so `#[serde(default)]` cannot append a
//! field compatibly. Each prior layout is decoded strictly (with
//! `reject_trailing_bytes`) and migrated into the current [`ArtifactIndex`].

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use bincode::Options;
use serde::{Deserialize, Serialize};

use super::{ArtifactIndex, ArtifactVerdict};
use crate::journal::decode_record;

/// Non-self-describing (`bincode`) serialization for `exclusive_repo_root`.
///
/// A raw `Option<NormalizedPath>` encodes `None` as a single `0u8` byte, so
/// truncating the last byte of a 1-row current snapshot would match
/// [`LegacyModesArtifactIndex`] byte-for-byte. Prefixing binary encodings with
/// a 4-byte magic marker makes truncation unambiguously fail all legacy
/// decoders while human-readable formats keep plain `Option<NormalizedPath>`.
pub(super) mod exclusive_repo_root_serde {
    use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
    use zccache_core::NormalizedPath;

    const BINARY_TAG: u32 = 0x5A43_4552; // "ZCER"

    pub(crate) fn serialize<S>(
        value: &Option<NormalizedPath>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if serializer.is_human_readable() {
            value.serialize(serializer)
        } else {
            (BINARY_TAG, value).serialize(serializer)
        }
    }

    pub(crate) fn deserialize<'de, D>(deserializer: D) -> Result<Option<NormalizedPath>, D::Error>
    where
        D: Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            Option::<NormalizedPath>::deserialize(deserializer)
        } else {
            let (tag, value) = <(u32, Option<NormalizedPath>)>::deserialize(deserializer)?;
            if tag != BINARY_TAG {
                return Err(de::Error::custom(format!(
                    "invalid exclusive_repo_root tag: {tag:#x}"
                )));
            }
            Ok(value)
        }
    }
}

/// Index shape before `exclusive_repo_root` was added (forge-ci/soldr#4536).
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct LegacyModesArtifactIndex {
    pub(super) output_names: Arc<[String]>,
    pub(super) output_sizes: Vec<u64>,
    pub(super) stdout: Arc<Vec<u8>>,
    pub(super) stderr: Arc<Vec<u8>>,
    pub(super) exit_code: i32,
    pub(super) total_size: u64,
    pub(super) stored_at_secs: u64,
    pub(super) rustc_verdicts: BTreeMap<String, ArtifactVerdict>,
    pub(super) output_modes: Vec<u32>,
}

impl From<LegacyModesArtifactIndex> for ArtifactIndex {
    fn from(legacy: LegacyModesArtifactIndex) -> Self {
        Self {
            output_names: legacy.output_names,
            output_sizes: legacy.output_sizes,
            stdout: legacy.stdout,
            stderr: legacy.stderr,
            exit_code: legacy.exit_code,
            total_size: legacy.total_size,
            stored_at_secs: legacy.stored_at_secs,
            rustc_verdicts: legacy.rustc_verdicts,
            output_modes: legacy.output_modes,
            exclusive_repo_root: None,
        }
    }
}

/// Index shape before linker output modes were retained.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct LegacyVerdictArtifactIndex {
    pub(super) output_names: Arc<[String]>,
    pub(super) output_sizes: Vec<u64>,
    pub(super) stdout: Arc<Vec<u8>>,
    pub(super) stderr: Arc<Vec<u8>>,
    pub(super) exit_code: i32,
    pub(super) total_size: u64,
    pub(super) stored_at_secs: u64,
    pub(super) rustc_verdicts: BTreeMap<String, ArtifactVerdict>,
}

impl From<LegacyVerdictArtifactIndex> for ArtifactIndex {
    fn from(legacy: LegacyVerdictArtifactIndex) -> Self {
        Self {
            output_names: legacy.output_names,
            output_sizes: legacy.output_sizes,
            stdout: legacy.stdout,
            stderr: legacy.stderr,
            exit_code: legacy.exit_code,
            total_size: legacy.total_size,
            stored_at_secs: legacy.stored_at_secs,
            rustc_verdicts: legacy.rustc_verdicts,
            output_modes: Vec::new(),
            exclusive_repo_root: None,
        }
    }
}

/// Artifact-index row written before verdicts became a second cache layer.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct LegacyArtifactIndex {
    pub(super) output_names: Arc<[String]>,
    pub(super) output_sizes: Vec<u64>,
    pub(super) stdout: Arc<Vec<u8>>,
    pub(super) stderr: Arc<Vec<u8>>,
    pub(super) exit_code: i32,
    pub(super) total_size: u64,
    pub(super) stored_at_secs: u64,
}

impl From<LegacyArtifactIndex> for ArtifactIndex {
    fn from(legacy: LegacyArtifactIndex) -> Self {
        Self {
            output_names: legacy.output_names,
            output_sizes: legacy.output_sizes,
            stdout: legacy.stdout,
            stderr: legacy.stderr,
            exit_code: legacy.exit_code,
            total_size: legacy.total_size,
            stored_at_secs: legacy.stored_at_secs,
            rustc_verdicts: BTreeMap::new(),
            output_modes: Vec::new(),
            exclusive_repo_root: None,
        }
    }
}

pub(super) fn decode_index_rows(bytes: &[u8]) -> bincode::Result<Vec<(String, ArtifactIndex)>> {
    match bincode::deserialize(bytes) {
        Ok(rows) => Ok(rows),
        Err(current_error) => {
            let strict = || {
                bincode::DefaultOptions::new()
                    .with_fixint_encoding()
                    .reject_trailing_bytes()
            };
            if let Ok(rows) = strict().deserialize::<Vec<(String, LegacyModesArtifactIndex)>>(bytes)
            {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.into()))
                    .collect());
            }
            if let Ok(rows) =
                strict().deserialize::<Vec<(String, LegacyVerdictArtifactIndex)>>(bytes)
            {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.into()))
                    .collect());
            }
            match strict().deserialize::<Vec<(String, LegacyArtifactIndex)>>(bytes) {
                Ok(rows) => Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.into()))
                    .collect()),
                Err(_) => Err(current_error),
            }
        }
    }
}

/// Decode a journal checkpoint record, falling back to legacy row shapes so
/// existing `.entries` journals upgrade seamlessly with zero cache loss.
pub(super) fn decode_checkpoint_rows(bytes: &[u8]) -> io::Result<Vec<(String, ArtifactIndex)>> {
    match decode_record::<Vec<(String, ArtifactIndex)>>(bytes) {
        Ok(rows) => Ok(rows),
        Err(current_error) => {
            if let Ok(rows) = decode_record::<Vec<(String, LegacyModesArtifactIndex)>>(bytes) {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.into()))
                    .collect());
            }
            if let Ok(rows) = decode_record::<Vec<(String, LegacyVerdictArtifactIndex)>>(bytes) {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.into()))
                    .collect());
            }
            if let Ok(rows) = decode_record::<Vec<(String, LegacyArtifactIndex)>>(bytes) {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.into()))
                    .collect());
            }
            Err(current_error)
        }
    }
}

/// Decode an incremental journal delta batch, migrating legacy row shapes.
pub(super) fn decode_delta_rows(bytes: &[u8]) -> io::Result<Vec<(String, Option<ArtifactIndex>)>> {
    match decode_record::<Vec<(String, Option<ArtifactIndex>)>>(bytes) {
        Ok(rows) => Ok(rows),
        Err(current_error) => {
            if let Ok(rows) =
                decode_record::<Vec<(String, Option<LegacyModesArtifactIndex>)>>(bytes)
            {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.map(Into::into)))
                    .collect());
            }
            if let Ok(rows) =
                decode_record::<Vec<(String, Option<LegacyVerdictArtifactIndex>)>>(bytes)
            {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.map(Into::into)))
                    .collect());
            }
            if let Ok(rows) = decode_record::<Vec<(String, Option<LegacyArtifactIndex>)>>(bytes) {
                return Ok(rows
                    .into_iter()
                    .map(|(key, meta)| (key, meta.map(Into::into)))
                    .collect());
            }
            Err(current_error)
        }
    }
}

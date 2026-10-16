//! Versioned file frame shared by zccache's bitcode-encoded persisted state.
//!
//! Every on-disk snapshot that used to be a bare bincode 1 blob (zccache#1948,
//! RUSTSEC-2025-0141) is now `magic (4 bytes) | version (u32 LE) | bitcode body`.
//! The explicit frame matters: bitcode is positional and does not promise a
//! stable wire format across releases, so the version must be bumped whenever
//! a persisted type or the bitcode pin changes. A legacy bincode file fails
//! the magic check deterministically ([`FrameError::BadMagic`]), and a stale
//! version fails with [`FrameError::VersionMismatch`]; callers keep their
//! existing discard-and-rebuild-cold behaviour for both. Codec choice and
//! measurements: `bench/persist-formats`.

use bitcode::{DecodeOwned, Encode};

/// Bytes occupied by the frame header (magic + version).
pub const FRAME_HEADER_LEN: usize = 8;

/// Why a framed blob could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// Shorter than the frame header, or the magic does not match (this is
    /// what a legacy bincode file looks like).
    #[error("bad magic or truncated header (not a current-format file)")]
    BadMagic,
    /// Magic matched but the format version is not the one this build reads.
    #[error("version mismatch: file={file}, expected={expected}")]
    VersionMismatch {
        /// Version recorded in the file.
        file: u32,
        /// Version this build reads.
        expected: u32,
    },
    /// The body failed to decode.
    #[error("body decode failed: {0}")]
    Decode(String),
}

impl From<FrameError> for std::io::Error {
    fn from(error: FrameError) -> Self {
        Self::other(error)
    }
}

/// The 8-byte `magic | version` header.
#[must_use]
pub fn frame_header(magic: [u8; 4], version: u32) -> [u8; FRAME_HEADER_LEN] {
    let v = version.to_le_bytes();
    [
        magic[0], magic[1], magic[2], magic[3], v[0], v[1], v[2], v[3],
    ]
}

/// Encode `value` behind a `magic | version` header.
#[must_use]
pub fn encode_framed<T: Encode + ?Sized>(magic: [u8; 4], version: u32, value: &T) -> Vec<u8> {
    let body = bitcode::encode(value);
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + body.len());
    out.extend_from_slice(&frame_header(magic, version));
    out.extend_from_slice(&body);
    out
}

/// Split and validate the header, returning the body.
pub fn open_frame(magic: [u8; 4], version: u32, bytes: &[u8]) -> Result<&[u8], FrameError> {
    let Some((header, body)) = bytes.split_at_checked(FRAME_HEADER_LEN) else {
        return Err(FrameError::BadMagic);
    };
    if header[..4] != magic {
        return Err(FrameError::BadMagic);
    }
    let file = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if file != version {
        return Err(FrameError::VersionMismatch {
            file,
            expected: version,
        });
    }
    Ok(body)
}

/// Decode the bitcode body of an already-validated frame.
pub fn decode_body<T: DecodeOwned>(body: &[u8]) -> Result<T, FrameError> {
    bitcode::decode(body).map_err(|e| FrameError::Decode(e.to_string()))
}

/// Decode a `magic | version | body` blob.
pub fn decode_framed<T: DecodeOwned>(
    magic: [u8; 4],
    version: u32,
    bytes: &[u8],
) -> Result<T, FrameError> {
    decode_body(open_frame(magic, version, bytes)?)
}

/// Split a [`std::time::SystemTime`] into `(secs, nanos)` since the Unix epoch.
/// Pre-epoch times clamp to the epoch; every persisted mtime is re-verified
/// against the live file before use, so a clamped value merely misses.
#[must_use]
pub fn system_time_parts(time: std::time::SystemTime) -> (u64, u32) {
    let d = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(std::time::Duration::ZERO);
    (d.as_secs(), d.subsec_nanos())
}

/// Inverse of [`system_time_parts`]. Out-of-range nanos carry into seconds
/// rather than panicking.
#[must_use]
pub fn system_time_from_parts(secs: u64, nanos: u32) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::new(secs, nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Default, bitcode::Encode, bitcode::Decode)]
    struct Probe {
        name: String,
        hash: [u8; 32],
        rows: Vec<(String, u64)>,
    }

    const MAGIC: [u8; 4] = *b"ZTST";

    fn probe() -> Probe {
        Probe {
            name: "x".into(),
            hash: [7; 32],
            rows: vec![("a".into(), 1), ("b".into(), 2)],
        }
    }

    #[test]
    fn round_trips() {
        let bytes = encode_framed(MAGIC, 3, &probe());
        assert_eq!(decode_framed::<Probe>(MAGIC, 3, &bytes).unwrap(), probe());
    }

    #[test]
    fn rejects_wrong_magic_version_and_short_input() {
        let bytes = encode_framed(MAGIC, 3, &probe());
        assert!(matches!(
            decode_framed::<Probe>(*b"NOPE", 3, &bytes),
            Err(FrameError::BadMagic)
        ));
        assert!(matches!(
            decode_framed::<Probe>(MAGIC, 4, &bytes),
            Err(FrameError::VersionMismatch {
                file: 3,
                expected: 4
            })
        ));
        assert!(matches!(
            decode_framed::<Probe>(MAGIC, 3, b"short"),
            Err(FrameError::BadMagic)
        ));
    }

    #[test]
    fn legacy_bincode_shaped_bytes_are_rejected() {
        // bincode 1 fixint of `{ version: 1u32, entries: Vec<_> (len 0) }`.
        let legacy = [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(decode_framed::<Probe>(MAGIC, 1, &legacy).is_err());
    }

    #[test]
    fn truncated_and_garbage_bodies_error_without_panicking() {
        let bytes = encode_framed(MAGIC, 3, &probe());
        for cut in 1..bytes.len() - FRAME_HEADER_LEN {
            // Must never panic; most cuts error, a few may still decode.
            let _ = decode_framed::<Probe>(MAGIC, 3, &bytes[..bytes.len() - cut]);
        }
        let mut garbage = frame_header(MAGIC, 3).to_vec();
        garbage.extend(std::iter::repeat_n(0xFF, 64));
        let _ = decode_framed::<Probe>(MAGIC, 3, &garbage);
    }
}

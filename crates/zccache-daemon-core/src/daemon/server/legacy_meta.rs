//! Read-only decoder for the pre-index legacy `.meta` artifact files.
//!
//! Before the artifact index existed each cached artifact was one `<key>.meta`
//! file holding a bincode 1 (fixint, little-endian) serialisation of
//! [`ArtifactData`]. `migrate_meta_files` still upgrades such files on the
//! first start after an upgrade, but zccache no longer depends on bincode
//! (RUSTSEC-2025-0141, zccache#1948) and nothing writes the format any more.
//! The layout is frozen, so this decodes it by hand, strictly and without
//! trusting any length prefix for allocation.
//!
//! Layout (all integers little-endian): `outputs: Vec<{ name: String,
//! payload: enum { 0 = Bytes(Vec<u8>), 1 = Path(String) } }>`,
//! `stdout: Vec<u8>`, `stderr: Vec<u8>`, `exit_code: i32`. A `Vec`/`String` is
//! a `u64` length followed by that many bytes (elements, for `Vec<output>`).
//! Anything else -- unknown variant, short input, invalid UTF-8 -- is `None`,
//! which `migrate_meta_files` already treats as "skip this file".

use super::*;

struct Cursor<'a> {
    rest: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(len)?;
        self.rest = tail;
        Some(head)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// A length prefix that cannot exceed the bytes still unread (every
    /// element occupies at least one byte), so it can never drive a huge
    /// allocation.
    fn len(&mut self) -> Option<usize> {
        let len = usize::try_from(self.u64()?).ok()?;
        (len <= self.rest.len()).then_some(len)
    }

    fn bytes(&mut self) -> Option<Vec<u8>> {
        let len = self.len()?;
        Some(self.take(len)?.to_vec())
    }

    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?).ok()
    }
}

/// Decode a legacy `.meta` file. Trailing bytes are tolerated, as they were by
/// the `bincode::deserialize` this replaces.
pub(super) fn decode_legacy_meta(data: &[u8]) -> Option<ArtifactData> {
    let mut cursor = Cursor { rest: data };
    let output_count = cursor.len()?;
    let mut outputs = Vec::with_capacity(output_count.min(1024));
    for _ in 0..output_count {
        let name = cursor.string()?;
        let payload = match cursor.u32()? {
            0 => ArtifactPayload::Bytes(Arc::new(cursor.bytes()?)),
            1 => ArtifactPayload::Path(NormalizedPath::from(cursor.string()?)),
            _ => return None,
        };
        outputs.push(ArtifactOutput { name, payload });
    }
    let stdout = Arc::new(cursor.bytes()?);
    let stderr = Arc::new(cursor.bytes()?);
    let exit_code = i32::from_le_bytes(cursor.take(4)?.try_into().ok()?);
    Some(ArtifactData {
        outputs,
        stdout,
        stderr,
        exit_code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
    }

    fn legacy_fixture() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&2u64.to_le_bytes());
        put_bytes(&mut out, b"a.o");
        out.extend_from_slice(&0u32.to_le_bytes());
        put_bytes(&mut out, b"object bytes");
        put_bytes(&mut out, b"b.d");
        out.extend_from_slice(&1u32.to_le_bytes());
        put_bytes(&mut out, b"/some/path");
        put_bytes(&mut out, b"out");
        put_bytes(&mut out, b"err");
        out.extend_from_slice(&(-2i32).to_le_bytes());
        out
    }

    #[test]
    fn decodes_the_frozen_bincode_layout() {
        let artifact = decode_legacy_meta(&legacy_fixture()).expect("fixture decodes");
        assert_eq!(artifact.outputs.len(), 2);
        assert_eq!(artifact.outputs[0].name, "a.o");
        assert_eq!(
            artifact.outputs[0].payload.as_bytes().map(|b| b.as_slice()),
            Some(&b"object bytes"[..])
        );
        assert!(matches!(
            artifact.outputs[1].payload,
            ArtifactPayload::Path(_)
        ));
        assert_eq!(artifact.stdout.as_slice(), b"out");
        assert_eq!(artifact.stderr.as_slice(), b"err");
        assert_eq!(artifact.exit_code, -2);
    }

    #[test]
    fn malformed_input_is_none_never_a_panic_or_huge_allocation() {
        let good = legacy_fixture();
        for cut in 0..good.len() {
            assert!(decode_legacy_meta(&good[..cut]).is_none(), "cut {cut}");
        }
        // A length prefix far beyond the data must not be trusted.
        assert!(decode_legacy_meta(&u64::MAX.to_le_bytes()).is_none());
        // Unknown payload variant.
        let mut bad = Vec::new();
        bad.extend_from_slice(&1u64.to_le_bytes());
        put_bytes(&mut bad, b"x");
        bad.extend_from_slice(&9u32.to_le_bytes());
        assert!(decode_legacy_meta(&bad).is_none());
    }
}

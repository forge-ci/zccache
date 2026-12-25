//! Recognizes the metadata stub `-Zembed-metadata=no` leaves inside an rlib.
//!
//! Nightly Cargo compiles every library that way: the full metadata exists only
//! in the `.rmeta`, and `rustc -Zls` crashes on the `.rlib`. The stub still
//! records the crate hash, which proves that an `.rmeta` describes the same
//! compilation. Anything but the exact layout below is reported as "no stub".

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const ARCHIVE_MAGIC: &[u8] = b"!<arch>\n";
const MEMBER_HEADER_LEN: usize = 60;
const MEMBER: &[u8] = b"lib.rmeta";
/// rustc writes `lib.rmeta` first; symbol and name tables may precede it.
const MAX_MEMBERS: usize = 8;
/// A stub is a few hundred bytes plus its object-file wrapper.
const MAX_STUB_LEN: u64 = 64 * 1024;

/// `rustc_metadata::rmeta::METADATA_HEADER` for metadata version 12. Fixed-size
/// fields follow: root position (u64), unhashed root position (u64), crate hash
/// (u128), all little-endian. A stub has no unhashed root, so that field is 0.
const METADATA_HEADER: &[u8] = b"rust\0\0\0\x0c";
const FIXED_LEN: usize = 8 + 8 + 8 + 16;

/// The crate hash of the metadata stub in `rlib`, or `None` if it has none.
pub(super) fn crate_hash(rlib: &Path) -> std::io::Result<Option<u128>> {
    let mut file = std::fs::File::open(rlib)?;
    let mut magic = [0; ARCHIVE_MAGIC.len()];
    if read_full(&mut file, &mut magic)? < magic.len() || magic != ARCHIVE_MAGIC {
        return Ok(None);
    }
    let mut offset = ARCHIVE_MAGIC.len() as u64;
    for _ in 0..MAX_MEMBERS {
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [0; MEMBER_HEADER_LEN];
        if read_full(&mut file, &mut header)? < header.len() || header[58..] != *b"`\n" {
            return Ok(None);
        }
        let Some(size) = decimal(&header[48..58]) else {
            return Ok(None);
        };
        // BSD archives store the name in front of the member's own bytes.
        let inline_name = header[..16].strip_prefix(b"#1/").and_then(decimal);
        let is_metadata = match inline_name {
            Some(len) if len <= 256 && len <= size => {
                let mut name = vec![0; len as usize];
                read_full(&mut file, &mut name)? == name.len() && name_is_metadata(&name)
            }
            Some(_) => return Ok(None),
            None => name_is_metadata(&header[..16]),
        };
        if is_metadata {
            let len = size - inline_name.unwrap_or(0);
            if len > MAX_STUB_LEN {
                return Ok(None);
            }
            let mut member = vec![0; len as usize];
            if read_full(&mut file, &mut member)? < member.len() {
                return Ok(None);
            }
            return Ok(stub_hash(&member));
        }
        let Some(next) = size
            .checked_add(size % 2)
            .and_then(|padded| offset.checked_add(MEMBER_HEADER_LEN as u64 + padded))
        else {
            return Ok(None);
        };
        offset = next;
    }
    Ok(None)
}

fn read_full(file: &mut std::fs::File, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn decimal(field: &[u8]) -> Option<u64> {
    std::str::from_utf8(field).ok()?.trim_end().parse().ok()
}

/// GNU and COFF end the name with `/`; BSD pads it with NUL bytes or spaces.
fn name_is_metadata(name: &[u8]) -> bool {
    name.strip_prefix(MEMBER)
        .is_some_and(|rest| rest.iter().all(|byte| matches!(byte, b'/' | b' ' | 0)))
}

/// The metadata sits in a section of a small object file, so find its header.
fn stub_hash(member: &[u8]) -> Option<u128> {
    let mut found = member
        .windows(METADATA_HEADER.len())
        .enumerate()
        .filter(|(_, window)| *window == METADATA_HEADER)
        .map(|(start, _)| start);
    let start = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let fields = member.get(start..start + FIXED_LEN)?;
    let root = u64::from_le_bytes(fields[8..16].try_into().ok()?);
    let unhashed_root = u64::from_le_bytes(fields[16..24].try_into().ok()?);
    if root == 0 || unhashed_root != 0 {
        return None;
    }
    Some(u128::from_le_bytes(fields[24..40].try_into().ok()?))
}

#[cfg(test)]
#[path = "library_stub_tests.rs"]
mod tests;

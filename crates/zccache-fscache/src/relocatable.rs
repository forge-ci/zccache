//! Location-independent identity for Cargo `deps/lib*.so` dylibs (zccache#2269).
//!
//! Some host linkers (the NixOS cc/ld wrapper) add a `DT_RUNPATH` entry for
//! every `-L` directory, so a proc-macro dylib built in checkout A embeds
//! `<A>/target/debug/deps` and differs from the same unit built in checkout B
//! only in that string. Every downstream crate then keys a different input
//! hash per checkout. This identity hashes each ELF section's content in
//! order, with `<...>/deps` runpath components replaced by a placeholder and
//! the `DT_STRSZ` value zeroed. Every other byte of every section stays
//! keyed, so any code, data, relocation or symbol difference still re-keys.
//! Files that are not plain little-endian ELF64 keep their raw content hash.

use std::path::Path;

use zccache_hash::{ContentHash, StreamHasher};

const DOMAIN: &[u8] = b"zccache-relocatable-elf-dylib-v1\0";
const DT_NULL: u64 = 0;
const DT_STRSZ: u64 = 10;
const DT_RPATH: u64 = 15;
const DT_RUNPATH: u64 = 29;
const SHT_NOBITS: u32 = 8;

/// Whether `path` is a Cargo dependency dylib eligible for this identity.
#[must_use]
pub fn is_candidate(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with("lib")
        && name.ends_with(".so")
        && path
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|parent| parent == "deps")
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

struct Section<'a> {
    name: &'a [u8],
    kind: u32,
    flags: u64,
    data: &'a [u8],
}

fn sections(bytes: &[u8]) -> Option<Vec<Section<'_>>> {
    // ELF64, little-endian, ET_DYN.
    if bytes.get(..4)? != b"\x7fELF" || *bytes.get(4)? != 2 || *bytes.get(5)? != 1 {
        return None;
    }
    if u16_at(bytes, 16)? != 3 {
        return None;
    }
    let shoff = usize::try_from(u64_at(bytes, 0x28)?).ok()?;
    let shentsize = usize::from(u16_at(bytes, 0x3a)?);
    let shnum = usize::from(u16_at(bytes, 0x3c)?);
    let shstrndx = usize::from(u16_at(bytes, 0x3e)?);
    if shentsize < 64 || shnum == 0 || shstrndx >= shnum {
        return None;
    }
    let mut raw = Vec::with_capacity(shnum);
    for index in 0..shnum {
        let base = shoff.checked_add(index.checked_mul(shentsize)?)?;
        let name = u32_at(bytes, base)? as usize;
        let kind = u32_at(bytes, base + 4)?;
        let flags = u64_at(bytes, base + 8)?;
        let offset = usize::try_from(u64_at(bytes, base + 0x18)?).ok()?;
        let size = usize::try_from(u64_at(bytes, base + 0x20)?).ok()?;
        let data = if kind == SHT_NOBITS {
            &[][..]
        } else {
            bytes.get(offset..offset.checked_add(size)?)?
        };
        raw.push((name, kind, flags, data));
    }
    let names = raw[shstrndx].3;
    raw.into_iter()
        .map(|(name, kind, flags, data)| {
            let tail = names.get(name..)?;
            let end = tail.iter().position(|byte| *byte == 0)?;
            Some(Section {
                name: &tail[..end],
                kind,
                flags,
                data,
            })
        })
        .collect()
}

fn normalized_runpath(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    for (index, component) in value.split(|byte| *byte == b':').enumerate() {
        if index > 0 {
            out.push(b':');
        }
        if component.ends_with(b"/deps") {
            out.extend_from_slice(b"<cargo-deps>");
        } else {
            out.extend_from_slice(component);
        }
    }
    out
}

/// The metadata-cache identity of `file`'s bytes for a file that lives at
/// `class_path`: the relocatable identity for a candidate dylib, otherwise
/// the raw content hash. Use this wherever a copy is compared against a hash
/// the metadata cache produced for `class_path`.
pub fn file_identity(class_path: &Path, file: &Path) -> std::io::Result<ContentHash> {
    let bytes = std::fs::read(file)?;
    if is_candidate(class_path) {
        if let Some(identity) = identity(&bytes) {
            return Ok(identity);
        }
    }
    Ok(zccache_hash::hash_bytes(&bytes))
}

/// The relocatable identity, or `None` when `bytes` is not a dylib this
/// module models (the caller then keeps the raw content hash).
#[must_use]
pub fn identity(bytes: &[u8]) -> Option<ContentHash> {
    let sections = sections(bytes)?;
    let dynamic = sections
        .iter()
        .find(|section| section.name == b".dynamic")?;
    let dynstr = sections.iter().find(|section| section.name == b".dynstr")?;
    let mut runpaths = Vec::new();
    for entry in dynamic.data.as_chunks::<16>().0 {
        let tag = u64::from_le_bytes(entry[..8].try_into().ok()?);
        let value = u64::from_le_bytes(entry[8..].try_into().ok()?);
        if tag == DT_NULL {
            break;
        }
        if tag == DT_RPATH || tag == DT_RUNPATH {
            runpaths.push(usize::try_from(value).ok()?);
        }
    }
    if runpaths.is_empty() {
        return None;
    }
    // Rewrite each runpath string; a runpath that is not the table's final
    // string would shift later offsets, which then simply stay keyed.
    let mut strings = Vec::with_capacity(dynstr.data.len());
    let mut cursor = 0;
    runpaths.sort_unstable();
    for start in runpaths {
        let tail = dynstr.data.get(start..)?;
        let end = start + tail.iter().position(|byte| *byte == 0)?;
        if start < cursor {
            continue;
        }
        strings.extend_from_slice(&dynstr.data[cursor..start]);
        strings.extend(normalized_runpath(&dynstr.data[start..end]));
        cursor = end;
    }
    strings.extend_from_slice(&dynstr.data[cursor..]);

    let mut hasher = StreamHasher::new();
    hasher.update(DOMAIN);
    hasher.update(bytes.get(..20)?);
    for section in &sections {
        hasher.update(&(section.name.len() as u64).to_le_bytes());
        hasher.update(section.name);
        hasher.update(&section.kind.to_le_bytes());
        hasher.update(&section.flags.to_le_bytes());
        if section.name == b".dynstr" {
            hasher.update(&(strings.len() as u64).to_le_bytes());
            hasher.update(&strings);
        } else if section.name == b".dynamic" {
            hasher.update(&(section.data.len() as u64).to_le_bytes());
            for entry in section.data.as_chunks::<16>().0 {
                let tag = u64::from_le_bytes(entry[..8].try_into().ok()?);
                hasher.update(&entry[..8]);
                if tag == DT_STRSZ {
                    hasher.update(&[0; 8]);
                } else {
                    hasher.update(&entry[8..]);
                }
            }
        } else {
            hasher.update(&(section.data.len() as u64).to_le_bytes());
            hasher.update(section.data);
        }
    }
    Some(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal ET_DYN with `.dynstr` (runpath last) and `.dynamic`.
    fn dylib(runpath: &str, code: &[u8]) -> Vec<u8> {
        let mut dynstr = b"\0libstd.so\0".to_vec();
        let runpath_offset = dynstr.len() as u64;
        dynstr.extend_from_slice(runpath.as_bytes());
        dynstr.push(0);
        let mut dynamic = Vec::new();
        for (tag, value) in [
            (1u64, 1u64),
            (DT_STRSZ, dynstr.len() as u64),
            (DT_RUNPATH, runpath_offset),
            (DT_NULL, 0),
        ] {
            dynamic.extend_from_slice(&tag.to_le_bytes());
            dynamic.extend_from_slice(&value.to_le_bytes());
        }
        let shstrtab = b"\0.dynstr\0.dynamic\0.text\0.shstrtab\0".to_vec();
        let mut file = vec![0u8; 64];
        file[..4].copy_from_slice(b"\x7fELF");
        file[4] = 2;
        file[5] = 1;
        file[16] = 3;
        let place = |file: &mut Vec<u8>, data: &[u8]| {
            let offset = file.len();
            file.extend_from_slice(data);
            (offset as u64, data.len() as u64)
        };
        let s_dynstr = place(&mut file, &dynstr);
        let s_dynamic = place(&mut file, &dynamic);
        let s_text = place(&mut file, code);
        let s_shstr = place(&mut file, &shstrtab);
        let shoff = file.len() as u64;
        let headers = [
            (0u32, 0u32, (0u64, 0u64)),
            (1, 3, s_dynstr),
            (9, 6, s_dynamic),
            (18, 1, s_text),
            (24, 3, s_shstr),
        ];
        for (name, kind, (offset, size)) in headers {
            let mut header = vec![0u8; 64];
            header[..4].copy_from_slice(&name.to_le_bytes());
            header[4..8].copy_from_slice(&kind.to_le_bytes());
            header[0x18..0x20].copy_from_slice(&offset.to_le_bytes());
            header[0x20..0x28].copy_from_slice(&size.to_le_bytes());
            file.extend_from_slice(&header);
        }
        file[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
        file[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        file[0x3c..0x3e].copy_from_slice(&5u16.to_le_bytes());
        file[0x3e..0x40].copy_from_slice(&4u16.to_le_bytes());
        file
    }

    #[test]
    fn checkout_runpaths_share_identity_but_code_does_not() {
        let a = dylib("/nix/store/x/lib:/home/u/a/target/debug/deps", b"code");
        let b = dylib(
            "/nix/store/x/lib:/home/u/longer-b/target/proof/debug/deps",
            b"code",
        );
        assert_ne!(a, b);
        assert_eq!(identity(&a).unwrap(), identity(&b).unwrap());
        let other_code = dylib("/nix/store/x/lib:/home/u/a/target/debug/deps", b"edoc");
        assert_ne!(identity(&a).unwrap(), identity(&other_code).unwrap());
        let other_store = dylib("/nix/store/y/lib:/home/u/a/target/debug/deps", b"code");
        assert_ne!(identity(&a).unwrap(), identity(&other_store).unwrap());
    }

    #[test]
    fn non_elf_and_candidate_names() {
        assert!(identity(b"!<arch>\n").is_none());
        assert!(is_candidate(Path::new(
            "/t/debug/deps/libserde_derive-1.so"
        )));
        assert!(!is_candidate(Path::new("/t/debug/build/libx.so")));
        assert!(!is_candidate(Path::new("/t/debug/deps/libx.rlib")));
    }
}

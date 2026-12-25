#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

const HASH: u128 = 0x1e6a_0ceb_bc18_d9a4_8204_8a80_3bd0_cef7;

fn metadata(version: u8, unhashed_root: u64) -> Vec<u8> {
    let mut bytes = b"\x7fELF wrapper".to_vec();
    bytes.extend(b"rust\0\0\0");
    bytes.push(version);
    bytes.extend(86_u64.to_le_bytes());
    bytes.extend(unhashed_root.to_le_bytes());
    bytes.extend(HASH.to_le_bytes());
    bytes.extend(b"rustc 1.102.0-nightly");
    bytes
}

fn member(name: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        0,
        0,
        0,
        644,
        body.len()
    )
    .into_bytes();
    bytes.extend(body);
    if body.len() % 2 == 1 {
        bytes.push(b'\n');
    }
    bytes
}

fn read(members: &[Vec<u8>]) -> Option<u128> {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut bytes = ARCHIVE_MAGIC.to_vec();
    bytes.extend(members.concat());
    std::fs::write(file.path(), bytes).unwrap();
    crate_hash(file.path()).unwrap()
}

#[test]
fn reads_the_stub_hash_in_every_archive_flavour() {
    let stub = metadata(12, 0);
    assert_eq!(read(&[member("lib.rmeta/", &stub)]), Some(HASH));
    // An odd-sized symbol table in front exercises member padding.
    assert_eq!(
        read(&[member("/", b"odd"), member("lib.rmeta/", &stub)]),
        Some(HASH)
    );
    let mut bsd = b"lib.rmeta\0\0\0".to_vec();
    bsd.extend(&stub);
    assert_eq!(read(&[member("#1/12", &bsd)]), Some(HASH));
}

#[test]
fn anything_else_is_not_a_stub() {
    let stub = metadata(12, 0);
    for other in [
        metadata(12, 1970), // full metadata
        metadata(13, 0),    // a layout this code does not know
        [stub.clone(), stub.clone()].concat(),
        stub[..stub.len() - 40].to_vec(),
    ] {
        assert_eq!(read(&[member("lib.rmeta/", &other)]), None);
    }
    assert_eq!(read(&[member("lib.rmeta-link/", &stub)]), None);
    assert_eq!(read(&[]), None);
    let mut truncated = member("lib.rmeta/", &stub);
    truncated.truncate(truncated.len() - 30);
    assert_eq!(read(&[truncated]), None);
}

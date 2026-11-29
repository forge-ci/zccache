//! `zccache warm` delivery under each `ZCCACHE_MODE` (#1683).

use super::*;
use crate::core::config::MaterializationMode;

const BYTES: &[u8] = b"cached rlib bytes";

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("cache-blob");
    std::fs::write(&src, BYTES).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&src)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let dst = dir.path().join("libwarm.rlib");
    (dir, src, dst)
}

fn recent(path: &Path, now: std::time::SystemTime) -> bool {
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    modified.duration_since(now).is_ok() || now.duration_since(modified).unwrap().as_secs() < 2
}

fn same_file(a: &Path, b: &Path) -> bool {
    kernal_api::platform::fs::path_file::same_file(a, b).unwrap()
}

/// Every mode restores an independent, writable output and still stamp
/// the cache file as recently used (the eviction LRU signal), even when the
/// cache file is read-only.
#[test]
fn independent_modes_restore_a_private_output_and_touch_the_cache_file() {
    // #1792: AUTO (reflink-else-copy) restores a private output too, and
    // soldr#4382: warm never hardlinks into a target dir, so LINK and
    // REFLINK_OR_LINK_OR_COPY restore a private, writable output as well.
    for mode in MaterializationMode::ALL {
        for cache_readonly in [false, true] {
            let (_dir, src, dst) = fixture();
            kernal_api::platform::fs::set_readonly(&src, cache_readonly).unwrap();
            let now = std::time::SystemTime::now();
            deliver_warm_file(&src, &dst, mode, now).unwrap();
            assert!(
                !same_file(&src, &dst),
                "{mode}: output shares the cache inode"
            );
            assert_eq!(std::fs::read(&dst).unwrap(), BYTES);
            assert!(
                !std::fs::metadata(&dst).unwrap().permissions().readonly(),
                "{mode}"
            );
            assert!(
                recent(&src, now),
                "{mode}: the cache file (read-only: {cache_readonly}) must be stamped recently used"
            );
            std::fs::write(&dst, b"edited").unwrap();
            assert_eq!(
                std::fs::read(&src).unwrap(),
                BYTES,
                "{mode}: edit reached the cache"
            );
            kernal_api::platform::fs::set_readonly(&src, false).unwrap();
        }
    }
}

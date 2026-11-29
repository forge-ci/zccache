//! Per-file delivery for `zccache warm` under `ZCCACHE_MODE` (#1683).

use std::path::Path;

/// Deliver one `zccache warm` payload per `ZCCACHE_MODE` (#1683).
///
/// `zccache warm` restores rustc outputs into a cargo `target/`, so it never
/// hardlinks in any mode (soldr#4382): reflink where the volume can clone
/// (COPY excepted), else an independent copy. `LINK` and
/// `REFLINK_OR_LINK_OR_COPY` take AUTO's reflink-else-copy ladder.
///
/// `now` is zccache's LRU recency stamp for the cache file, not a cargo
/// freshness signal. A hardlinked output carries it to the shared inode; an
/// independent output gets the cache file stamped directly, through
/// `mtime::touch_cache_object`, which (unlike a read-only handle on Windows) also works
/// on a read-only cache file.
///
/// [`MaterializationMode::tiers_for_shareable`]: crate::core::config::MaterializationMode::tiers_for_shareable
pub(crate) fn deliver_warm_file(
    src: &Path,
    dst: &Path,
    mode: crate::core::config::MaterializationMode,
    now: std::time::SystemTime,
) -> std::io::Result<()> {
    use crate::core::config::MaterializationMode;
    let reflink = mode != MaterializationMode::Copy;
    let cloned = reflink && kernal_api::platform::fs::reflink_file(src, dst).is_ok();
    if !cloned {
        // A failed clone may leave a partial destination behind.
        let _ = std::fs::remove_file(dst);
        mode.copy_file(src, dst)?;
    }
    let stamp = crate::core::mtime::FileTime::from_system_time(now);
    kernal_api::platform::fs::set_readonly(dst, false)?;
    let _ = crate::core::mtime::touch_cache_object(src, stamp);
    // The output carries the cache object's mtime (#1771 contract). The object
    // was just stamped `now`, so every mode agrees.
    let _ = crate::core::mtime::stamp_mtime(dst, stamp);
    Ok(())
}

#[cfg(test)]
#[path = "tests/warm_delivery.rs"]
mod tests;

//! Detect inputs that changed while their compile was running (soldr#5971).
//!
//! Most inputs are only known, and hashed, after the compiler exits. If one
//! changed in between, the hash describes the new text but the output came
//! from the old one. Storing that pair would replay the old output for the new
//! source until the cache is cleared, so such a compile must not be stored.

use crate::daemon::compile_journal::{miss_reason, record_miss_reason};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The first input whose mtime or ctime falls between `started` and now.
///
/// Call this after hashing, with a `started` taken before the first hash and
/// before the compiler ran. Timestamps in the future are ignored: they were
/// set by hand and say nothing about an edit.
///
/// Windows has no ctime here, so a change that also restores the old mtime is
/// missed there.
pub(super) fn input_changed_since<'a, P: AsRef<Path> + 'a>(
    inputs: impl IntoIterator<Item = &'a P>,
    started: SystemTime,
) -> Option<&'a Path> {
    let started = since_epoch(started);
    inputs.into_iter().map(AsRef::as_ref).find(|path| {
        let Ok(metadata) = std::fs::metadata(path) else {
            // A vanished input has no hash either; the store handles that.
            return false;
        };
        let now = since_epoch(SystemTime::now());
        let change_ns = crate::fscache::FileIdentity::from_metadata(&metadata).change_ns;
        metadata
            .modified()
            .ok()
            .map(since_epoch)
            .into_iter()
            .chain([Duration::from_nanos(change_ns)])
            .any(|time| time >= started && time <= now)
    })
}

/// Make a compile that was not stored visible: a daemon warning, and its own
/// `miss_reason` in the compile journal, which the build reports count.
pub(super) fn report_refused_store(source: &Path, changed: &Path) {
    tracing::warn!(
        source = %source.display(),
        changed = %changed.display(),
        "not caching this compile: an input changed while it ran (soldr#5971)"
    );
    record_miss_reason(miss_reason::INPUT_CHANGED_DURING_COMPILE);
}

fn since_epoch(time: SystemTime) -> Duration {
    time.duration_since(UNIX_EPOCH).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn write(dir: &Path, name: &str, mtime: SystemTime) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, name).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(mtime))
            .unwrap();
        path
    }

    #[test]
    fn reports_an_input_written_after_the_start() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let second = Duration::from_secs(1);
        // Far enough ahead that a slow host cannot reach it mid-test.
        let later = now + HOUR;
        let edited = write(tmp.path(), "edited.rs", now);
        assert_eq!(input_changed_since([&edited], later), None);
        assert_eq!(
            input_changed_since([&edited], now - second),
            Some(edited.as_path())
        );

        // The mtime was put back, so only the ctime tells.
        let restored = write(tmp.path(), "restored.rs", now - HOUR);
        assert_eq!(
            input_changed_since([&restored], now - second).is_some(),
            !zccache_core::host::is_windows()
        );
    }

    #[test]
    fn a_future_mtime_is_not_an_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let future = write(tmp.path(), "future.rs", now + 2 * HOUR);
        assert_eq!(input_changed_since([&future], now + HOUR), None);
    }

    #[test]
    fn a_missing_input_is_left_to_the_hash_phase() {
        let missing = std::path::PathBuf::from("no-such-input.rs");
        assert_eq!(input_changed_since([&missing], UNIX_EPOCH), None);
    }
}

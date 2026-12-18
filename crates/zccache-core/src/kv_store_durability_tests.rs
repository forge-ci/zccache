//! Durability under sustained load (zccache#2443).
//!
//! The daemon passes its live in-flight compile count to
//! [`FjallMetadataStore::checkpoint_idle`]. Before #2443 a non-zero count only
//! ever reached the page cache, so a host that never went idle had an unbounded
//! power-loss window. These tests pin the bound and the two fjall properties the
//! bound relies on.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::*;

const REPO: &str = "https://github.com/forge-ci/zccache.git";

fn store_with_lag(dir: &Path, max_durable_lag: Duration) -> FjallMetadataStore {
    let cfg = FjallStoreConfig {
        max_durable_lag,
        ..FjallStoreConfig::default()
    };
    FjallMetadataStore::open(dir, cfg).expect("open fjall")
}

#[test]
fn busy_checkpoint_within_the_lag_only_buffers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_with_lag(dir.path(), Duration::from_secs(3600));
    store.put_depgraph_entry(REPO, b"ctx", b"val").expect("put");

    assert!(!store.checkpoint_idle(4).expect("busy checkpoint"));
    assert_eq!(store.sync_flush_count(), 0, "no fsync inside the lag");
    assert!(store.buffered_flush_count() >= 1, "busy path still buffers");
}

#[test]
fn busy_checkpoint_past_the_lag_syncs_the_journal_without_waiting_for_idle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_with_lag(dir.path(), Duration::ZERO);
    store.put_depgraph_entry(REPO, b"ctx", b"val").expect("put");

    assert!(
        store.checkpoint_idle(4).expect("busy checkpoint"),
        "an overdue store must sync while compiles are in flight"
    );
    assert_eq!(store.sync_flush_count(), 1);

    // The bounded sync is journal-only: memtables stay unrotated, so the next
    // idle moment still runs the full rotation + sync.
    assert!(store.checkpoint_idle(0).expect("idle checkpoint"));
    assert_eq!(store.sync_flush_count(), 2);

    // Nothing dirty: neither path does any work.
    assert!(!store.checkpoint_idle(4).expect("clean busy checkpoint"));
    assert!(!store.checkpoint_idle(0).expect("clean idle checkpoint"));
    assert_eq!(store.sync_flush_count(), 2);
}

#[test]
fn a_bounded_sync_restarts_the_lag_clock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_with_lag(dir.path(), Duration::from_secs(3600));
    store.put_depgraph_entry(REPO, b"ctx", b"val").expect("put");
    assert!(store.durable_lag() < Duration::from_secs(3600));
    store.sync_durable().expect("sync");
    let after_sync = store.durable_lag();
    assert!(
        after_sync < Duration::from_secs(60),
        "a durable sync must reset the lag clock, got {after_sync:?}"
    );
}

fn journal_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).expect("read_dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jnl") {
                found.push(path);
            }
        }
    }
    found
}

fn journal_id(path: &Path) -> u64 {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.parse().ok())
        .expect("fjall journals are named <id>.jnl")
}

/// Bytes LZ4 cannot shrink, so the journal record is as long as the value.
fn incompressible(len: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(len + 32);
    let mut block = *kernal_api::hash::blake3_bytes(b"zccache#2443").as_bytes();
    while bytes.len() < len {
        bytes.extend_from_slice(&block);
        block = *kernal_api::hash::blake3_bytes(&block).as_bytes();
    }
    bytes.truncate(len);
    bytes
}

/// A power cut can leave the active journal ending mid-record. fjall must
/// recover by truncating to the last valid record; refusing to open would make
/// `open_daemon_kv` fall back to legacy persistence behind a single `warn!`.
#[test]
fn a_torn_journal_tail_recovers_by_truncation_not_refusal() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let store = store_with_lag(dir.path(), Duration::from_secs(3600));
        store
            .put_depgraph_entry(REPO, b"durable", b"kept")
            .expect("put durable");
        store.sync_durable().expect("durable point");
        store
            .put_depgraph_entry(REPO, b"torn", &incompressible(8192))
            .expect("put torn");
        store.flush_buffered().expect("buffer torn record");
    }

    // The active journal has the highest id; `sync_durable` sealed the older one.
    let journal = journal_files(dir.path())
        .into_iter()
        .max_by_key(|path| journal_id(path))
        .expect("an active journal exists");
    // fjall preallocates journals (zero-filled), so the written records end at
    // the last non-zero byte, not at the file length.
    let mut bytes = fs::read(&journal).expect("read journal");
    let written = bytes
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |last| last + 1);
    assert!(
        written > 8192,
        "journal holds the torn record ({written} bytes)"
    );
    // A torn write: the second half of the last record never reached disk, and
    // the sector holding its first half carries garbage after a short prefix.
    let torn_at = written - 4096;
    bytes[torn_at..written].fill(0);
    bytes[torn_at..torn_at + 37].fill(0xA5);
    fs::write(&journal, &bytes).expect("write torn journal");

    let reopened = store_with_lag(dir.path(), Duration::from_secs(3600));
    assert_eq!(
        reopened
            .get_depgraph_entry(REPO, b"durable")
            .expect("read durable"),
        Some(b"kept".to_vec()),
        "records before the durable point survive a torn tail"
    );
    assert_eq!(
        reopened
            .get_depgraph_entry(REPO, b"torn")
            .expect("read torn"),
        None,
        "the torn record is dropped, not half-applied"
    );
    reopened
        .put_depgraph_entry(REPO, b"after", b"writable")
        .expect("store stays writable after recovery");
}

/// The busy path never rotates memtables, so bounding the journal while a host
/// never goes idle rests on fjall's own size-triggered memtable rotation and
/// sealed-journal reclamation (`worker_threads(1)`).
#[test]
fn journal_space_is_reclaimed_without_an_idle_checkpoint() {
    const VALUE_BYTES: usize = 256 * 1024;
    const TOTAL_BYTES: usize = 160 * 1024 * 1024;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = store_with_lag(dir.path(), Duration::from_secs(3600));

    let value = vec![0x5Au8; VALUE_BYTES];
    for index in 0..TOTAL_BYTES / VALUE_BYTES {
        let key = format!("ctx-{index:08}");
        store
            .put_depgraph_batch(REPO, &[(key.as_bytes(), value.as_slice())])
            .expect("put");
        assert!(!store.checkpoint_idle(1).expect("busy checkpoint"));
    }

    let deadline = Instant::now() + Duration::from_secs(60);
    while store.outstanding_flushes() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let journal_bytes = store.journal_disk_space_bytes().expect("journal size");
    assert!(
        journal_bytes < (TOTAL_BYTES as u64) / 2,
        "fjall must reclaim sealed journals under sustained load \
         (journal={journal_bytes} bytes after {TOTAL_BYTES} written, journals={})",
        store.journal_count()
    );
    assert_eq!(store.sync_flush_count(), 0, "no idle sync ran");
}

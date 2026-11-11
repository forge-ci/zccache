//! Batch artifact-index deltas into checksummed per-entry disk commits.

use super::*;

pub(super) enum IndexWriterCommand {
    Insert(String, ArtifactIndex),
    /// Refresh retention age without replacing newer artifact metadata.
    Touch(String, u64),
    Remove(Vec<String>),
    Clear(kernal_api::async_engine::OneshotSender<()>),
    Flush(kernal_api::async_engine::OneshotSender<bool>),
    /// Blocking startup reconciliation needs proof that queued rows are committed.
    FlushForReconciliation(std::sync::mpsc::SyncSender<bool>),
}

/// Commit queued entries every 100 ms by default. Each entry is an atomic,
/// checksummed KV publication; a killed process loses only uncommitted work.
/// The in-memory lookup path performs no additional filesystem operations.
/// Override with `ZCCACHE_WAL_FLUSH_MS`.
pub(super) fn wal_flush_interval() -> std::time::Duration {
    let ms: u64 = std::env::var("ZCCACHE_WAL_FLUSH_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100);
    std::time::Duration::from_millis(ms.max(1))
}

/// Maximum queued entries before committing early, independent of total store size.
pub(super) fn wal_max_pending() -> usize {
    std::env::var("ZCCACHE_WAL_MAX_PENDING")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2048)
        .max(1)
}

/// Background index-writer task.
///
/// Acts as an in-memory WAL in front of the on-disk bincode blob:
///   * persist tasks push `(key, ArtifactIndex)` into the channel; they don't
///     wait for the disk write (cheap send).
///   * this task drains the channel into an in-memory `HashMap` (the WAL),
///     dedup'ing repeat keys.
///   * the WAL is flushed to disk on a timer (`ZCCACHE_WAL_FLUSH_MS`, default
///     5 s) or eagerly when it exceeds a size budget
///     (`ZCCACHE_WAL_MAX_PENDING`, default 2048).
///   * each flush applies the batch to `ArtifactStore` (in-memory DashMap)
///     and then snapshots the whole map atomically via `ArtifactStore::flush`
///     (tmp file + rename). One sequential write per flush window.
///   * channel close signals a final flush + clean exit (used by graceful
///     shutdown).
///
/// Reads don't consult the WAL: the daemon's authoritative in-memory state
/// lives in `state.artifacts` (a `DashMap` populated synchronously by the
/// persist call-sites themselves), and the on-disk blob is consulted only at
/// startup via `load_all()`. Entries that haven't yet flushed are still
/// visible to the running daemon; they're just at risk of being lost across
/// an abrupt crash (where the files-on-disk are durable but the next
/// session's `load_all()` won't see them, forcing a one-time re-miss).
pub(super) async fn run_index_writer(
    mut rx: kernal_api::async_engine::UnboundedReceiver<IndexWriterCommand>,
    store: Arc<ArtifactStore>,
    shutdown: Arc<kernal_api::async_engine::Notify>,
) {
    use std::collections::HashMap;
    let flush_interval = wal_flush_interval();
    let max_pending = wal_max_pending();
    let mut wal: HashMap<String, ArtifactIndex> = HashMap::with_capacity(max_pending);
    let mut ticker = kernal_api::async_engine::PeriodicTimer::new_unbounded(flush_interval)
        .expect("WAL flush interval must be valid inside the daemon runtime");
    // Don't immediately fire on the first tick — wait one interval.
    ticker.set_missed_tick_behavior(kernal_api::async_engine::MissedTickBehavior::Delay);
    ticker.tick().await;

    // Retain the registered shutdown edge across idle receive timeouts and
    // timer wins; recreating this waiter can lose notify_waiters delivery.
    let shutdown_wait = shutdown.notified();
    let mut shutdown_wait = std::pin::pin!(shutdown_wait);
    shutdown_wait.as_mut().enable();
    loop {
        let winner = {
            let message = rx.recv_within(zccache_core::wait::LIFECYCLE_POLL);
            let tick = ticker.tick();
            let mut message = std::pin::pin!(message);
            let mut tick = std::pin::pin!(tick);
            kernal_api::fair_race!(
                (message.as_mut()),
                (tick.as_mut()),
                (shutdown_wait.as_mut()),
            )
            .await
        };
        match winner {
            kernal_api::async_engine::FairRace3::First(msg) => {
                match msg {
                    Ok(command) => {
                        process_index_writer_command(command, &store, &mut wal, max_pending).await;
                        // Drain whatever else is already queued in this tick.
                        while let Ok(command) = rx.try_recv() {
                            process_index_writer_command(command, &store, &mut wal, max_pending)
                                .await;
                        }
                    }
                    Err(kernal_api::async_engine::RecvTimeoutError::TimedOut) => continue,
                    Err(kernal_api::async_engine::RecvTimeoutError::Disconnected) => {
                        // Channel closed (last sender dropped). Final flush.
                        flush_wal_to_disk(&store, &mut wal).await;
                        return;
                    }
                }
            }
            kernal_api::async_engine::FairRace3::Second(()) => {
                if !wal.is_empty() || store.has_pending_entries() || store.needs_checkpoint() {
                    flush_wal_to_disk(&store, &mut wal).await;
                }
            }
            kernal_api::async_engine::FairRace3::Third(()) => {
                // Daemon-initiated graceful shutdown. Drain anything still
                // queued and flush before the runtime aborts us.
                while let Ok(command) = rx.try_recv() {
                    process_index_writer_command(command, &store, &mut wal, max_pending).await;
                }
                tracing::info!(
                    pending = wal.len(),
                    "index-writer shutdown signal received, draining and flushing"
                );
                flush_wal_to_disk(&store, &mut wal).await;
                return;
            }
        }
    }
}

async fn process_index_writer_command(
    command: IndexWriterCommand,
    store: &Arc<ArtifactStore>,
    wal: &mut std::collections::HashMap<String, ArtifactIndex>,
    max_pending: usize,
) {
    match command {
        IndexWriterCommand::Insert(k, v) => {
            wal.insert(k, v);
            if wal.len() >= max_pending {
                flush_wal_to_disk(store, wal).await;
            }
        }
        IndexWriterCommand::Touch(k, stored_at_secs) => {
            if let Some(meta) = wal.get_mut(&k) {
                meta.stored_at_secs = meta.stored_at_secs.max(stored_at_secs);
            } else if let Some(mut meta) = store.get(&k) {
                meta.stored_at_secs = meta.stored_at_secs.max(stored_at_secs);
                wal.insert(k, meta);
            }
            if wal.len() >= max_pending {
                flush_wal_to_disk(store, wal).await;
            }
        }
        IndexWriterCommand::Remove(keys) => {
            for key in &keys {
                wal.remove(key);
            }
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            let removed = store.remove_batch(&refs);
            match Arc::clone(store).flush_incremental_async().await {
                Ok(()) => tracing::info!(removed, "artifact-index removals flushed to disk"),
                Err(error) => {
                    tracing::warn!(removed, %error, "artifact-index removal flush failed")
                }
            }
        }
        IndexWriterCommand::Clear(ack) => {
            wal.clear();
            store.clear();
            if let Err(error) = Arc::clone(store).flush_incremental_async().await {
                tracing::warn!(%error, "cleared artifact index flush failed");
            }
            let _ = ack.send(());
        }
        IndexWriterCommand::Flush(ack) => {
            let committed = flush_wal_to_disk(store, wal).await;
            let _ = ack.send(committed);
        }
        IndexWriterCommand::FlushForReconciliation(ack) => {
            let committed = flush_wal_to_disk(store, wal).await;
            let _ = ack.try_send(committed);
        }
    }
}

pub(super) async fn flush_index_writer(
    tx: &kernal_api::async_engine::UnboundedSender<IndexWriterCommand>,
    timeout: std::time::Duration,
) -> bool {
    flush_index_writer_result(tx, timeout).await.is_ok()
}

pub(super) async fn flush_index_writer_result(
    tx: &kernal_api::async_engine::UnboundedSender<IndexWriterCommand>,
    timeout: std::time::Duration,
) -> Result<(), shutdown_completion::ShutdownError> {
    use shutdown_completion::ShutdownError;
    let (ack_tx, ack_rx) = kernal_api::async_engine::oneshot_channel();
    tx.send(IndexWriterCommand::Flush(ack_tx))
        .map_err(|_| ShutdownError::Persistence)?;
    match kernal_api::async_engine::timeout(timeout, ack_rx).await {
        Ok(Ok(true)) => Ok(()),
        Ok(_) => Err(ShutdownError::Persistence),
        Err(_) => Err(ShutdownError::BudgetExceeded),
    }
}

pub(super) async fn clear_index_writer(
    tx: &kernal_api::async_engine::UnboundedSender<IndexWriterCommand>,
    timeout: std::time::Duration,
) -> bool {
    let (ack_tx, ack_rx) = kernal_api::async_engine::oneshot_channel();
    if tx.send(IndexWriterCommand::Clear(ack_tx)).is_err() {
        return false;
    }
    matches!(
        kernal_api::async_engine::timeout(timeout, ack_rx).await,
        Ok(Ok(()))
    )
}

pub(super) async fn flush_wal_to_disk(
    store: &Arc<ArtifactStore>,
    wal: &mut std::collections::HashMap<String, ArtifactIndex>,
) -> bool {
    if wal.is_empty() && !store.has_pending_entries() && !store.needs_checkpoint() {
        return true;
    }
    let drained: Vec<(String, ArtifactIndex)> = wal.drain().collect();
    let count = drained.len();
    // Apply the batch to the in-memory store synchronously (cheap), then
    // do the disk write off the runtime thread so the flush doesn't block
    // request handlers.
    store.insert_many(drained);
    let res = if store.needs_checkpoint() {
        Arc::clone(store).flush_async().await
    } else {
        Arc::clone(store).flush_incremental_async().await
    };
    match res {
        Ok(()) => {
            tracing::info!(committed = count, "WAL flushed to disk");
            true
        }
        Err(e) => {
            tracing::warn!(count, "WAL flush to disk failed: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wal_timer_accepts_a_legacy_long_interval_without_env_mutation() {
        let mut timer = kernal_api::async_engine::PeriodicTimer::new_unbounded(
            std::time::Duration::from_secs(366 * 24 * 60 * 60),
        )
        .expect("legacy WAL intervals above the policy-bounded timer limit remain valid");
        timer.set_missed_tick_behavior(kernal_api::async_engine::MissedTickBehavior::Delay);
    }

    #[tokio::test]
    async fn access_touch_merges_into_newest_pending_verdict_row() {
        let temp = tempfile::tempdir().expect("temporary index directory");
        let store = Arc::new(ArtifactStore::open_empty(&temp.path().join("index.bin")));
        let mut wal = std::collections::HashMap::new();
        let key = "b".repeat(64);
        let mut stale = ArtifactIndex::new(
            vec!["output.rmeta".to_string()],
            vec![4096],
            Vec::new(),
            Vec::new(),
            0,
        );
        stale.stored_at_secs = 10;
        store.insert(&key, &stale);

        let mut newest = stale;
        newest.rustc_verdicts.insert(
            "dylint".to_string(),
            ArtifactVerdict {
                stdout: Arc::new(Vec::new()),
                stderr: Arc::new(b"lint verdict".to_vec()),
                exit_code: 1,
            },
        );
        process_index_writer_command(
            IndexWriterCommand::Insert(key.clone(), newest),
            &store,
            &mut wal,
            usize::MAX,
        )
        .await;
        process_index_writer_command(
            IndexWriterCommand::Touch(key.clone(), 20),
            &store,
            &mut wal,
            usize::MAX,
        )
        .await;

        let pending = wal.get(&key).unwrap();
        assert_eq!(pending.stored_at_secs, 20);
        assert_eq!(pending.rustc_verdicts.len(), 1);
        assert_eq!(pending.output_names.as_ref(), &["output.rmeta"]);
    }

    #[tokio::test]
    async fn remove_cancels_pending_insert_and_persists_deletion() {
        let temp = tempfile::tempdir().expect("temporary index directory");
        let index_path = temp.path().join("index.bin");
        let store = Arc::new(ArtifactStore::open_empty(&index_path));
        let mut wal = std::collections::HashMap::new();
        let key = "a".repeat(64);
        let meta = ArtifactIndex::new(
            vec!["output.o".to_string()],
            vec![4096],
            Vec::new(),
            Vec::new(),
            0,
        );

        process_index_writer_command(
            IndexWriterCommand::Insert(key.clone(), meta),
            &store,
            &mut wal,
            usize::MAX,
        )
        .await;
        assert!(wal.contains_key(&key));

        process_index_writer_command(
            IndexWriterCommand::Remove(vec![key.clone()]),
            &store,
            &mut wal,
            usize::MAX,
        )
        .await;

        assert!(!wal.contains_key(&key));
        assert!(store.get(&key).is_none());
        let reopened = ArtifactStore::open(&index_path).expect("reopen persisted index");
        assert!(reopened.get(&key).is_none());
    }
}

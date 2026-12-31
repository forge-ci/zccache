//! Embedded (in-process) `EmbeddedDaemon`: construction, background cache
//! loads, the compile entrypoint, and flush/shutdown. Split out of
//! `lifecycle.rs` to keep each server file under the 1k-LOC budget.
//!
//! The bind-first / load-in-background startup ordering these methods rely on
//! is the same #640/#784 invariant the daemon binary uses; see `loaders`.

use super::*;
use crate::daemon::compile_journal::capture_passthrough_reason;

/// zccache#940 — monotonic per-process compile counter for the inner
/// diagnostic trace. Resets across process restarts by design (the
/// trace file is process-scoped). Hosts that need durable ids should
/// cross-correlate by `ts_ns` against their own audit log.
static INNER_COMPILE_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_inner_compile_id() -> String {
    let n = INNER_COMPILE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("z{n:08x}")
}

const EMBEDDED_PUBLICATION_BARRIER_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);
const EMBEDDED_FLUSH_MAINTENANCE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(250);
const DEFAULT_EMBEDDED_SHUTDOWN_DRAIN_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(15);

fn parse_shutdown_drain_deadline(raw: Option<&str>) -> std::time::Duration {
    raw.and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(DEFAULT_EMBEDDED_SHUTDOWN_DRAIN_DEADLINE)
}

fn embedded_shutdown_drain_deadline() -> std::time::Duration {
    parse_shutdown_drain_deadline(
        zccache_core::config::EnvKey::ZccacheEmbeddedShutdownDeadlineSecs
            .var()
            .ok()
            .as_deref(),
    )
}

fn record_bounded_wait_timeout(
    cache_dir: &Path,
    step: &str,
    mode: &str,
    budget: std::time::Duration,
    elapsed_ns: u128,
) {
    let budget_ns = budget.as_nanos() as u64;
    let elapsed_ns = elapsed_ns as u64;
    tracing::warn!(
        event = "embedded_flush_bounded_wait_timeout",
        step,
        mode,
        budget_ns,
        elapsed_ns,
        "embedded flush/shutdown bounded wait expired"
    );
    crate::core::lifecycle::write_event_in_cache_root(
        cache_dir,
        crate::core::lifecycle::EVENT_EMBEDDED_FLUSH_STEP_TIMEOUT,
        serde_json::json!({
            "step": step,
            "mode": mode,
            "budget_ns": budget_ns,
            "elapsed_ns": elapsed_ns,
        }),
    );
}

/// Place blocking embedded work on the host-selected runtime when one exists.
///
/// The ambient path preserves the historical behavior for hosts that do not
/// provide a runtime hook. Keeping this at the daemon boundary prevents a
/// startup or flush operation from silently escaping the host's chosen
/// blocking lane while its async siblings honor it.
pub(super) fn launch_embedded_blocking<F, R>(
    runtime_handle: Option<&kernal_api::async_engine::RuntimeHandle>,
    operation: F,
) -> kernal_api::async_engine::Task<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match runtime_handle {
        Some(handle) => handle.launch_blocking(operation),
        None => kernal_api::async_engine::launch_blocking(operation),
    }
}

impl EmbeddedDaemon {
    #[cfg(test)]
    pub(crate) fn test_launch_blocking<F, R>(
        &self,
        operation: F,
    ) -> kernal_api::async_engine::Task<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let root = self
            .state
            .cache_root_lock
            .lease_for(STATE_TIMEOUT)
            .expect("test work requires native cache-root ownership");
        self.state.launch_blocking_with_root(root, operation)
    }

    #[cfg(test)]
    pub(crate) fn test_active_cache_requests(&self) -> usize {
        self.state.active_cache_requests()
    }

    #[cfg(test)]
    pub(crate) async fn start(
        endpoint: String,
        cache_dir: crate::core::NormalizedPath,
        runtime_handle: Option<kernal_api::async_engine::RuntimeHandle>,
        maintenance_policy: MaintenancePolicy,
    ) -> Result<Self, crate::ipc::IpcError> {
        Self::start_with_maintenance(
            endpoint,
            cache_dir,
            None,
            runtime_handle,
            maintenance_policy,
            true,
            None,
        )
        .await
    }

    pub(crate) async fn start_with_maintenance(
        endpoint: String,
        cache_dir: crate::core::NormalizedPath,
        staging_root: Option<&crate::core::NormalizedPath>,
        runtime_handle: Option<kernal_api::async_engine::RuntimeHandle>,
        maintenance_policy: MaintenancePolicy,
        automatic_maintenance: bool,
        host_admission_classifier: Option<
            Arc<dyn super::compile_resource_gate::HostAdmissionClassifier>,
        >,
    ) -> Result<Self, crate::ipc::IpcError> {
        let backend_identity = crate::ipc::current_backend_identity(&endpoint)
            .map_err(|err| super::lifecycle::daemon_identity_error(&endpoint, &err))?;
        let (state, index_writer_rx) = new_shared_state(
            &endpoint,
            &cache_dir,
            staging_root,
            backend_identity,
            host_admission_classifier,
            runtime_handle.clone(),
        )
        .map_err(|error| super::lifecycle::cache_root_error(&cache_dir, &error))?;
        // Arm the startup depgraph-load gate as early as possible — before
        // this state can serve any compile. The shared `dep_graph_load_complete`
        // flag inits `true` ("assume loaded"); the standalone daemon flips it
        // to `false` via `mark_dep_graph_load_pending()` before offloading the
        // `depgraph.bin` load, but the embedded service never did. So
        // `wait_for_startup_depgraph_load` in the compile pipeline was a no-op
        // and the first warm compiles after a `soldr load` raced the empty
        // default graph, taking a `CacheVerdict::Cold` (miss) until the
        // background load swapped the restored graph in. The depgraph load in
        // `start_background_tasks` flips this back to `true` + notifies waiters.
        state
            .dep_graph_load_complete
            .store(false, std::sync::atomic::Ordering::Release);

        let mut daemon = Self {
            state,
            maintenance_policy,
            runtime_handle: runtime_handle.clone(),
            index_writer_rx: Some(index_writer_rx),
            index_writer_handle: AsyncState::new(None),
            maintenance_handle: AsyncState::new(None),
            depgraph_maintenance_handle: AsyncState::new(None),
            depgraph_load_handle: AsyncState::new(None),
            maintenance_tasks: Vec::new(),
            shutdown_drain_deadline: embedded_shutdown_drain_deadline(),
        };
        daemon
            .start_background_tasks(runtime_handle, automatic_maintenance)
            .await;
        Ok(daemon)
    }

    async fn start_background_tasks(
        &mut self,
        runtime_handle: Option<kernal_api::async_engine::RuntimeHandle>,
        automatic_maintenance: bool,
    ) {
        if let Some(rx) = self.index_writer_rx.take() {
            let store = Arc::clone(&self.state.artifact_store);
            let shutdown = Arc::clone(&self.state.index_writer_shutdown);
            #[expect(
                clippy::expect_used,
                reason = "startup owns the cache root lock before launching the writer"
            )]
            let root = self
                .state
                .cache_root_lock
                .lease_for(STATE_TIMEOUT)
                .expect("index writer startup requires an owned cache root");
            let kv_state = Some(Arc::downgrade(&self.state));
            let task = run_index_writer_with_shared(rx, store, shutdown, root, None, kv_state);
            // zccache#922: when the embedded host supplied a canonical handle,
            // route the persistent index-writer spawn through it. Otherwise
            // fall back to the ambient runtime (the calling runtime is the
            // only one available when `runtime_handle.is_none()`, and the
            // ambient resolves to it).
            let handle = match &runtime_handle {
                Some(h) => h.launch(task),
                None => kernal_api::async_engine::launch(task),
            };
            self.index_writer_handle
                .with_for(STATE_TIMEOUT, |slot| *slot = Some(handle))
                .await;
        }

        let mut timer = super::embedded_bringup::BringupTimer::new();
        let state = Arc::clone(&self.state);
        let artifact_load = timer
            .phase(
                "artifact_index",
                launch_embedded_blocking(runtime_handle.as_ref(), move || {
                    if let Err(error) = state.staging.cleanup_abandoned() {
                        tracing::debug!(%error, "abandoned private staging cleanup skipped");
                    }
                    let kv = state.kv_store_if_open();
                    if let Err(e) =
                        kv_checkpoint::load_artifact_store(kv.as_deref(), &state.artifact_store)
                    {
                        tracing::warn!(
                            "embedded artifact index load failed, continuing empty: {e}"
                        );
                    }
                    // #1157: same recovery as the standalone daemon's
                    // `ArtifactStoreLoader` — run it before snapshotting into
                    // `state.artifacts` so rebuilt entries are published together
                    // with the ones that loaded normally.
                    super::index_reconcile::reconcile_corrupt_index(
                        &state.artifact_store,
                        state.artifact_dir.as_path(),
                        state.cache_dir.as_path(),
                        super::index_reconcile::reconcile_budget(),
                    );
                    let entries = state.artifact_store.load_all();
                    let count = entries.len();
                    for (key, meta) in entries {
                        state
                            .artifacts
                            .entry(key)
                            .or_insert_with(|| CachedArtifact::from_index(meta));
                    }
                    state.artifacts_loaded.store(true, Ordering::Release);
                    state.artifact_store_loaded.store(true, Ordering::Release);
                    count
                }),
            )
            .await
            .unwrap_or(0);
        if artifact_load > 0 {
            tracing::info!(loaded = artifact_load, "embedded artifact index restored");
        }
        super::embedded_bringup::load_persisted_caches(
            &mut timer,
            &self.state,
            runtime_handle.as_ref(),
        )
        .await;

        // #1652: the depgraph scales with every context the host ever compiled
        // and is the one phase that can take tens of seconds. Load it after
        // readiness; compiles wait on `dep_graph_load_complete`.
        let depgraph_load = Some(super::embedded_bringup::spawn_depgraph_load(
            Arc::clone(&self.state),
            embedded_depgraph_file_path(&self.state),
            runtime_handle.as_ref(),
        ));
        self.depgraph_load_handle
            .with_for(STATE_TIMEOUT, |slot| *slot = depgraph_load)
            .await;

        // #1160: start the SAME schedule the standalone daemon starts. Before
        // this, embedded ran no periodic task at all beyond the disk loop, so
        // every in-memory budget was dead code inside a long-lived host, the
        // depgraph was persisted only when the host called `flush()`, and
        // interrupted-write staged temps were never reclaimed.
        //
        // `automatic_maintenance == false` means the host owns the *disk*
        // passes (`MaintenanceOwnership::Host`) and drives them through
        // `maintain_disk`. It does not mean the host owns memory eviction or
        // depgraph persistence — no API exposes those — so only the disk
        // member is suppressed.
        let started = MaintenanceSchedule::new(
            Arc::clone(&self.state),
            self.maintenance_policy,
            ServiceMode::Embedded,
        )
        .with_runtime_handle(runtime_handle)
        .with_disk_maintenance(automatic_maintenance)
        .start();
        tracing::debug!(
            tasks = ?started.started,
            "embedded maintenance schedule started"
        );
        self.maintenance_handle
            .with_for(STATE_TIMEOUT, |slot| *slot = started.disk_maintenance)
            .await;
        self.depgraph_maintenance_handle
            .with_for(STATE_TIMEOUT, |slot| *slot = started.depgraph_save)
            .await;
        self.maintenance_tasks = started.started;
        timer.ready(&self.state);
    }

    pub(crate) async fn compile(
        &self,
        request: EmbeddedCompileRequest,
    ) -> Result<EmbeddedCompileResult, String> {
        self.state
            .last_activity
            .store(now_secs(), Ordering::Relaxed);
        // zccache#940: per-compile id for the diagnostic trace. The
        // embedded daemon does not yet surface an audit id through
        // EmbeddedCompileRequest, so we generate a monotonic per-process
        // counter here. Hosts that already track their own per-compile
        // id (soldr's `c<N>` scheme) get a parallel namespace; the two
        // sides can be cross-correlated by timestamp.
        let compile_id = next_inner_compile_id();
        let total = std::time::Instant::now();
        // soldr#1286: capture journal metadata BEFORE the handler consumes
        // the request so embedded compiles land in compile_journal.jsonl
        // exactly like daemon-IPC compiles do (connection.rs journal block).
        // Without this the embedded backend — the only compile path for
        // soldr since zccache became an embedded service — was invisible
        // to hit/miss telemetry: `zccache analyze`, dashboards, and
        // post-mortem scripts saw zero rustc records.
        let journal_ctx = JournalContext::new(
            request.compiler.to_string_lossy().into_owned(),
            request.args.clone(),
            request.cwd.to_string_lossy().into_owned(),
            // Executor requests carry private cold env! inputs. Keep the full
            // execution environment transient, including diagnostic copies.
            if crate::embedded::executor::current().is_some() {
                None
            } else {
                request.env.clone()
            },
            None,
        );
        // zccache#940: open the inner-trace scope so the deep pipeline seams
        // (input_hash, cache_lookup, cache_load, rustc_spawn/wait, output_read,
        // cache_store) attribute their sub-phase records to this compile_id.
        // No-op unless ZCCACHE_INNER_TRACE is set; the IPC wrapper path does
        // not open a scope, so only embedded compiles emit sub-phase records.
        let (
            ((mut response, passthrough_reason), attributed_miss_reason, context_key, child_memory),
            recorded_admission,
        ) = super::test_harness_admission::scope(
            request.test_harness_admission,
            Box::pin(capture_miss_reason(Box::pin(capture_passthrough_reason(
                super::inner_trace::scope(
                    compile_id.clone(),
                    super::compile_resource_gate::HOST_ADMISSION_CLASS.scope(
                        request.host_admission_class,
                        handle_compile_ephemeral(
                            &self.state,
                            std::process::id(),
                            &request.cwd,
                            &request.compiler,
                            &request.args,
                            &request.cwd,
                            request.env,
                            request.stdin,
                        ),
                    ),
                ),
            )))),
        )
        .await;
        let admission = recorded_admission.decision_or_default(attributed_miss_reason);
        crate::compile_trace::record(
            "embedded_daemon_compile",
            total.elapsed().as_micros() as u64,
            &compile_id,
        );
        // Journal the outcome (hit/miss/error + miss_reason) on the same
        // background-thread writer the daemon path uses. `log` never
        // blocks, so the embedded hot path pays only the context capture
        // above plus serde serialization — parity with the IPC path's
        // accepted cost (issue #459).
        if let Some((outcome, exit_code, default_reason)) = extract_outcome(&response) {
            let termination_signal = crate::daemon::compile_journal::termination_signal(&response);
            let latency_ns = total.elapsed().as_nanos();
            let miss_reason = super::connection::compile_miss_reason(
                &journal_ctx,
                outcome,
                attributed_miss_reason.or(default_reason),
                latency_ns,
                self.state.cache_dir.as_path(),
            );
            if miss_reason == Some(miss_reason::UNKNOWN) {
                super::connection::append_unknown_miss_warning(
                    &mut response,
                    &journal_ctx,
                    latency_ns,
                );
            }
            let mut entry =
                JournalEntry::new(journal_ctx, outcome, exit_code, latency_ns, miss_reason)
                    .with_passthrough_reason(passthrough_reason)
                    .with_context_key(context_key)
                    .with_termination_signal(termination_signal)
                    .with_child_memory(child_memory);
            entry.execution = Some(crate::embedded::executor::execution());
            self.state.journal.log(&entry, None);
        }
        match response {
            Response::CompileResult {
                exit_code,
                stdout,
                stderr,
                cached,
            } => {
                crate::compile_trace::record(
                    if cached {
                        "embedded_outcome_cached"
                    } else {
                        "embedded_outcome_miss"
                    },
                    0,
                    &compile_id,
                );
                Ok(EmbeddedCompileResult {
                    execution: crate::embedded::executor::execution(),
                    exit_code,
                    stdout,
                    stderr,
                    cached,
                    child_memory,
                    admission,
                    logical_artifact_bytes: recorded_admission.logical_artifact_bytes,
                })
            }
            Response::Error { message } => {
                crate::compile_trace::record("embedded_outcome_error", 0, &compile_id);
                Err(message)
            }
            other @ (Response::Pong
            | Response::ShuttingDown
            | Response::Status(_)
            | Response::LookupResult(_)
            | Response::StoreResult(_)
            | Response::SessionStarted { .. }
            | Response::SessionEnded { .. }
            | Response::LinkResult { .. }
            | Response::Cleared { .. }
            | Response::SessionStatsResult { .. }
            | Response::FingerprintCheckResult { .. }
            | Response::FingerprintAck
            | Response::RustArtifactList { .. }
            | Response::GenericToolExecResult { .. }
            | Response::Backpressure { .. }
            | Response::ReleaseWorktreeHandlesResult { .. }
            | Response::ExecProbeResult { .. }
            | Response::ExecStoreAck { .. }
            | Response::CompileProgress { .. }) => {
                Err(format!("unexpected embedded compile response: {other:?}"))
            }
        }
    }

    pub(crate) fn set_max_memory_bytes(&self, max_memory_bytes: u64) {
        self.state
            .max_memory_bytes
            .store(max_memory_bytes, Ordering::Relaxed);
    }

    pub(crate) fn max_memory_bytes(&self) -> u64 {
        self.state.max_memory_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn set_checkpoint_sync(&self, enabled: bool) {
        self.state.checkpoint_sync.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn checkpoint_sync(&self) -> bool {
        self.state.checkpoint_sync.load(Ordering::Relaxed)
    }

    pub(crate) async fn stats(&self) -> EmbeddedStatsSnapshot {
        EmbeddedStatsSnapshot {
            status: status_snapshot(&self.state).await,
            phase_profile: self.state.profiler.totals_snapshot().into(),
        }
    }

    pub(crate) async fn maintain_disk(
        &self,
        kind: MaintenanceKind,
    ) -> std::io::Result<DiskMaintenanceReport> {
        maintain_state_disk(
            Arc::clone(&self.state),
            self.maintenance_policy,
            kind,
            self.runtime_handle.as_ref(),
        )
        .await
    }

    pub(crate) async fn flush(&self) -> EmbeddedFlushReport {
        let maint_started = std::time::Instant::now();
        let _maintenance_guard = match self
            .state
            .disk_maintenance
            .try_acquire_for(EMBEDDED_FLUSH_MAINTENANCE_TIMEOUT)
            .await
        {
            Ok(guard) => Some(guard),
            Err(_) => {
                record_bounded_wait_timeout(
                    self.state.cache_dir.as_path(),
                    "disk_maintenance_acquire",
                    "flush",
                    EMBEDDED_FLUSH_MAINTENANCE_TIMEOUT,
                    maint_started.elapsed().as_nanos(),
                );
                None
            }
        };
        flush_embedded_state(
            &self.state,
            self.runtime_handle.as_ref(),
            &self.index_writer_handle,
            false,
            EMBEDDED_PUBLICATION_BARRIER_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn shutdown(&self) -> EmbeddedFlushReport {
        self.state.shutdown_requested.store(true, Ordering::Release);
        let maintenance_step = self.stop_maintenance_task().await;
        let drain_deadline = self.shutdown_drain_deadline;
        let drain_started = std::time::Instant::now();
        let maint_started = std::time::Instant::now();
        let maintenance_guard = self
            .state
            .disk_maintenance
            .try_acquire_for(drain_deadline)
            .await
            .ok();
        let maintenance_acquire_step = if maintenance_guard.is_none() {
            let elapsed_ns = maint_started.elapsed().as_nanos();
            record_bounded_wait_timeout(
                self.state.cache_dir.as_path(),
                "disk_maintenance_acquire",
                "shutdown",
                drain_deadline,
                elapsed_ns,
            );
            Some(EmbeddedFlushStepReport {
                step: "disk_maintenance_acquire".to_owned(),
                outcome: FlushStepOutcome::TimedOut,
                elapsed_ns,
            })
        } else {
            None
        };
        let remaining_drain = drain_deadline
            .saturating_sub(drain_started.elapsed())
            .max(std::time::Duration::from_millis(1));
        let mut report = flush_embedded_state(
            &self.state,
            self.runtime_handle.as_ref(),
            &self.index_writer_handle,
            true,
            remaining_drain,
        )
        .await;
        drop(maintenance_guard);
        if let Some(step) = maintenance_acquire_step {
            report.steps.insert(0, step);
        }
        report.steps.insert(0, maintenance_step);
        let _ = std::fs::remove_dir_all(&self.state.depfile_tmpdir);
        if report.steps.iter().any(|step| {
            step.step == "durability_flush" && matches!(step.outcome, FlushStepOutcome::Completed)
        }) {
            self.state.release_kv_store();
            self.state.cache_root_lock.release();
        }
        report
    }

    async fn stop_maintenance_task(&self) -> EmbeddedFlushStepReport {
        let started = std::time::Instant::now();
        // `notify_one` retains a permit if the maintenance loop is between
        // polls. The latched shutdown flag remains the authoritative stop
        // condition.
        self.state.shutdown.notify_one();
        let handle = self
            .maintenance_handle
            .with_for(STATE_TIMEOUT, Option::take)
            .await;
        let disk_outcome = match handle {
            Some(handle) => join_task(handle, "embedded maintenance").await,
            None => FlushStepOutcome::Completed,
        };
        let depgraph_handle = self
            .depgraph_maintenance_handle
            .with_for(STATE_TIMEOUT, Option::take)
            .await;
        let depgraph_outcome = match depgraph_handle {
            Some(handle) => join_task(handle, "embedded depgraph maintenance").await,
            None => FlushStepOutcome::Completed,
        };
        // #1652: the final flush saves the depgraph only once its startup load
        // has installed; wait for that load so a quick shutdown keeps it.
        let load_handle = self
            .depgraph_load_handle
            .with_for(STATE_TIMEOUT, Option::take)
            .await;
        let load_outcome = match load_handle {
            Some(handle) => join_task(handle, "embedded depgraph load").await,
            None => FlushStepOutcome::Completed,
        };
        let outcome = disk_outcome.combine(depgraph_outcome).combine(load_outcome);
        EmbeddedFlushStepReport {
            step: "maintenance_shutdown".to_owned(),
            outcome,
            elapsed_ns: started.elapsed().as_nanos(),
        }
    }
}

async fn join_task(task: kernal_api::async_engine::Task<()>, task_name: &str) -> FlushStepOutcome {
    match task.await {
        Ok(()) => FlushStepOutcome::Completed,
        Err(error) => FlushStepOutcome::Failed(format!("{task_name} task failed: {error}")),
    }
}

async fn stop_index_writer_task(
    shutdown: &kernal_api::async_engine::Notify,
    handle: Option<kernal_api::async_engine::Task<()>>,
) -> Option<EmbeddedFlushStepReport> {
    let started = std::time::Instant::now();
    // `notify_one` retains a permit when the writer is between polls. Using
    // `notify_waiters` here can lose the signal in the small window after the
    // preceding Flush acknowledgement and before the writer reaches select!,
    // leaving graceful shutdown to time out on an otherwise healthy writer.
    shutdown.notify_one();
    let handle = handle?;
    let outcome = join_task(handle, "index writer").await;
    Some(EmbeddedFlushStepReport {
        step: "index_writer_shutdown".to_owned(),
        outcome,
        elapsed_ns: started.elapsed().as_nanos(),
    })
}

async fn status_snapshot(state: &SharedState) -> crate::protocol::DaemonStatus {
    let snap = state.stats.snapshot();
    let dg = state.dep_graph.load().stats();
    let artifact_count = state.artifacts.len() as u64;
    let cache_size_bytes: u64 = state
        .artifacts
        .iter()
        .map(|entry| entry.value().meta.total_size)
        .sum();
    let metadata_entries = state.cache_system.metadata().len() as u64;
    let private_daemon = state.private_daemon.snapshot().await;
    crate::protocol::DaemonStatus {
        version: crate::core::VERSION.to_string(),
        daemon_namespace: state.daemon_namespace.clone(),
        endpoint: state.endpoint.clone(),
        private_daemon,
        artifact_count,
        cache_size_bytes,
        metadata_entries,
        uptime_secs: now_secs().saturating_sub(state.start_time),
        cache_hits: snap.hits,
        cache_misses: snap.misses,
        total_compilations: snap.compilations,
        non_cacheable: snap.non_cacheable,
        compile_errors: snap.compile_errors,
        compile_errors_cached: snap.compile_errors_cached,
        time_saved_ms: snap.time_saved_ms(),
        total_links: snap.link_total,
        link_hits: snap.link_hits,
        link_misses: snap.link_misses,
        link_non_cacheable: snap.link_non_cacheable,
        dep_graph_contexts: dg.context_count as u64,
        dep_graph_files: dg.file_count as u64,
        sessions_total: snap.sessions_total,
        sessions_active: state.sessions.active_count() as u64,
        cache_dir: state.cache_dir.clone(),
        dep_graph_version: crate::depgraph::DEPGRAPH_VERSION,
        dep_graph_disk_size: embedded_depgraph_file_path(state)
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0),
        dep_graph_persisted: state.dep_graph_persisted.load(Ordering::Acquire),
        watcher_active: state.watcher_active.load(Ordering::Acquire),
        watcher_degradations: state.watcher_degradations.load(Ordering::Relaxed),
        index_writer_gone: state.index_writer_gone.load(Ordering::Relaxed),
        materialization: materialization_status(state.materialization_mode_default.get()),
    }
}

/// Await one persistence step to quiescence and preserve its result.
///
/// `spawn_blocking` work cannot be cancelled by dropping its Tokio join
/// future. Returning on a timer would therefore allow an older save to race a
/// later flush or cache archive. Persistence remains owned until completion;
/// callers can bound the IPC wait without detaching the daemon-side write.
async fn flush_step<F>(step: &str, fut: F) -> EmbeddedFlushStepReport
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let started = std::time::Instant::now();
    let outcome = match fut.await {
        Ok(()) => FlushStepOutcome::Completed,
        Err(error) => FlushStepOutcome::Failed(error),
    };
    let elapsed_ns = started.elapsed().as_nanos();
    match &outcome {
        FlushStepOutcome::Completed => {}
        FlushStepOutcome::Failed(error) => {
            tracing::warn!(
                event = "embedded_flush_step_failed",
                step,
                %error,
                "embedded flush persistence step failed"
            );
            crate::core::lifecycle::write_event(
                "embedded_flush_step_failed",
                serde_json::json!({
                    "step": step,
                    "error": error,
                }),
            );
        }
        FlushStepOutcome::TimedOut => unreachable!("owned persistence steps are not abandoned"),
    }
    EmbeddedFlushStepReport {
        step: step.to_owned(),
        outcome,
        elapsed_ns,
    }
}

/// Last-resort persistence for a service dropped without `shutdown()`.
///
/// Persistence otherwise lives only in the explicit `flush()` / `shutdown()`
/// paths, so a host error, early return, or panic-unwind that drops the handle
/// discarded the index, depgraph and metadata outright — the same end state as
/// SIGKILL, on the primary embedded compile path (#1162 finding 3).
///
/// This is deliberately *not* a graceful shutdown. It skips the coordination
/// `flush_embedded_state` does — draining pending writes, taking the
/// publication guard — because both are async and `Drop` cannot await. What it
/// can do is call the persistence primitives, which are all synchronous, and
/// that is enough to turn total loss into a checkpoint.
///
/// Loaded-gates are honoured for the same reason `run()` honours them: writing
/// a partially loaded snapshot over a good on-disk one would trade this bug for
/// a worse one.
fn drop_time_checkpoint(state: &SharedState) {
    let mut persisted = Vec::new();

    // Every write below is gated on its own loaded-flag, not just metadata's.
    // `ArtifactStore::flush` serializes the *whole* in-memory map over
    // `index.bin`, so flushing a store whose on-disk entries have not been
    // merged in yet would replace a populated index with an empty one — total
    // cache loss, strictly worse than the unshut-drop this function exists to
    // survive. The same argument applies to the depgraph snapshot.
    //
    // Today `start()` awaits all five loads before the handle exists, so these
    // flags are always true here. They are checked anyway because that is a
    // *non-local* invariant: `new_shared_state` already opens the index empty
    // and merges it in the background (#784 phase 2d), and the moment that
    // treatment reaches the embedded path an ungated flush here would silently
    // destroy the accumulated index. Cheap gate, unbounded downside.
    let has_dirty_state = (state.artifact_store_loaded.load(Ordering::Acquire)
        && !state.artifact_store.is_empty())
        || (state.dep_graph_load_complete.load(Ordering::Acquire)
            && state.with_depgraph_snapshot(|dg| dg.stats().context_count > 0))
        || (state.metadata_cache_loaded.load(Ordering::Acquire)
            && !state.cache_system.metadata().is_empty());
    let kv = if has_dirty_state {
        state.kv_store()
    } else {
        state.kv_store_if_open()
    };
    if has_dirty_state || kv.is_some() {
        if state.artifact_store_loaded.load(Ordering::Acquire)
            && kv_checkpoint::sync_artifact_store(kv.as_deref(), &state.artifact_store).is_ok()
        {
            persisted.push("index");
        }

        if state.dep_graph_load_complete.load(Ordering::Acquire) {
            let depgraph_path = depgraph_file_path_for_cache_dir(&state.cache_dir);
            if kv.is_none() {
                if let Some(parent) = depgraph_path.parent() {
                    std::fs::create_dir_all(parent).ok();
                }
            }
            // zccache#1661: a failed save is logged and the drop carries on to the
            // metadata snapshot; it must never abort the rest of the recovery.
            match state.with_depgraph_snapshot(|dg| {
                kv_checkpoint::save_depgraph(kv.as_deref(), dg, &depgraph_path, 0)
            }) {
                Ok(()) => persisted.push("depgraph"),
                Err(error) => tracing::warn!(
                    path = %depgraph_path.display(),
                    "embedded drop: depgraph save failed, continuing: {error}"
                ),
            }
        }

        if state.metadata_cache_loaded.load(Ordering::Acquire)
            && kv_checkpoint::save_metadata(
                kv.as_deref(),
                state.cache_system.metadata(),
                state.metadata_path.as_path(),
            )
            .is_ok()
        {
            persisted.push("metadata");
        }
        let _ = kv_checkpoint::checkpoint_idle(kv.as_deref(), 0);
    }
    drop(kv);
    state.release_kv_store();
    if let Err(error) = state.record_checkpoint_files().and_then(|()| {
        state
            .checkpoint_flush
            .handle()
            .flush_blocking(crate::core::wait::HELPER_JOIN)
    }) {
        tracing::warn!(%error, "embedded drop checkpoint flush failed");
    }

    // Loud, per the "no silent degradation" rule: reaching here at all means a
    // host dropped the service without shutting it down, which is a bug in the
    // host worth surfacing even though we recovered the state.
    crate::core::lifecycle::write_event_in_cache_root(
        state.cache_dir.as_path(),
        crate::core::lifecycle::EVENT_EMBEDDED_DROPPED_WITHOUT_SHUTDOWN,
        serde_json::json!({
            "persisted": persisted,
            "pid": std::process::id(),
        }),
    );
    tracing::warn!(
        persisted = ?persisted,
        "embedded service dropped without shutdown(); persisted a best-effort checkpoint"
    );
}

impl Drop for EmbeddedDaemon {
    fn drop(&mut self) {
        // `shutdown()` latches this before its final flush, so the graceful
        // path skips the checkpoint instead of writing everything twice.
        if self.state.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        drop_time_checkpoint(&self.state);
    }
}

async fn flush_embedded_state(
    state: &Arc<SharedState>,
    runtime_handle: Option<&kernal_api::async_engine::RuntimeHandle>,
    index_writer_handle: &AsyncState<Option<kernal_api::async_engine::Task<()>>>,
    shutdown_writer: bool,
    drain_budget: std::time::Duration,
) -> EmbeddedFlushReport {
    let drain_started = std::time::Instant::now();
    let started = std::time::Instant::now();
    let pending_timeout = if shutdown_writer {
        drain_budget
    } else {
        std::time::Duration::from_secs(30)
    };
    let pending_writes_drained =
        pending_writes::await_all(&state.pending_cache_writes, pending_timeout).await;
    let mut steps = Vec::with_capacity(10);
    steps.push(drain_step(
        "pending_writes",
        pending_writes_drained,
        started,
    ));

    let started = std::time::Instant::now();
    let publication_timeout = if shutdown_writer {
        drain_budget
            .saturating_sub(drain_started.elapsed())
            .max(std::time::Duration::from_millis(1))
    } else {
        drain_budget
    };
    let publication_guard = state
        .artifact_publication
        .try_drain_for(publication_timeout)
        .await
        .ok();
    if publication_guard.is_none() {
        record_bounded_wait_timeout(
            state.cache_dir.as_path(),
            "publication_barrier",
            if shutdown_writer { "shutdown" } else { "flush" },
            publication_timeout,
            started.elapsed().as_nanos(),
        );
    }
    steps.push(drain_step(
        "publication_barrier",
        publication_guard.is_some(),
        started,
    ));
    let Some(_publication_guard) = publication_guard else {
        return EmbeddedFlushReport {
            pending_writes_drained,
            index_writer_drained: false,
            steps,
            artifact_entries: state.artifact_store.len() as u64,
            metadata_entries: state.cache_system.metadata().len() as u64,
        };
    };

    let started = std::time::Instant::now();
    let index_flush =
        flush_index_writer_result(&state.index_writer_tx, std::time::Duration::from_secs(30)).await;
    let index_writer_drained = index_flush.is_ok();
    let outcome = match index_flush {
        Ok(()) => FlushStepOutcome::Completed,
        Err(shutdown_completion::ShutdownError::BudgetExceeded) => FlushStepOutcome::TimedOut,
        Err(shutdown_completion::ShutdownError::Persistence) => {
            FlushStepOutcome::Failed("artifact index writer flush failed".to_owned())
        }
    };
    steps.push(EmbeddedFlushStepReport {
        step: "index_writer_flush".to_owned(),
        outcome,
        elapsed_ns: started.elapsed().as_nanos(),
    });
    if !index_writer_drained {
        tracing::warn!(?index_flush, "artifact index writer flush did not complete");
    }

    if shutdown_writer {
        if let Some(step) = stop_index_writer_task(
            state.index_writer_shutdown.as_ref(),
            index_writer_handle
                .with_for(STATE_TIMEOUT, Option::take)
                .await,
        )
        .await
        {
            steps.push(step);
        }
    }

    let mut any_persisted = false;

    let artifact_entries = state.artifact_store.len() as u64;
    let artifact_dirty =
        state.artifact_store.is_dirty() || state.artifact_store.has_pending_entries();
    if artifact_dirty {
        any_persisted = true;
    }
    let artifact_state = Arc::clone(state);
    steps.push(
        flush_step("artifact_store", async move {
            if !artifact_dirty {
                return Ok(());
            }
            if artifact_state.artifact_store.is_empty()
                && artifact_state.kv_store_if_open().is_none()
            {
                Ok(())
            } else if artifact_state.kv_store().is_some() {
                launch_embedded_blocking(runtime_handle, move || {
                    kv_checkpoint::save_embedded_artifact_store(&artifact_state)
                })
                .await
                .map_err(|error| format!("artifact store kv sync failed: {error}"))?
            } else {
                Arc::clone(&artifact_state.artifact_store)
                    .flush_async()
                    .await
                    .map_err(|error| error.to_string())
            }
        })
        .await,
    );

    let metadata_entries = state.cache_system.metadata().len() as u64;
    if state.metadata_cache_loaded.load(Ordering::Acquire) {
        let metadata_dirty = state.cache_system.metadata().take_dirty();
        if metadata_dirty {
            any_persisted = true;
        }
        let metadata_state = Arc::clone(state);
        steps.push(
            flush_step("metadata", async move {
                if !metadata_dirty {
                    return Ok(());
                }
                launch_embedded_blocking(runtime_handle, move || {
                    kv_checkpoint::save_embedded_metadata(&metadata_state)
                })
                .await
                .map_err(|error| format!("metadata save task failed: {error}"))?
            })
            .await,
        );
    }

    if state.compiler_hash_cache_loaded.load(Ordering::Acquire) {
        let compiler_dirty = state.compiler_hash_cache.take_dirty();
        if compiler_dirty {
            any_persisted = true;
        }
        let compiler_state = Arc::clone(state);
        steps.push(
            flush_step("compiler_hash", async move {
                if !compiler_dirty {
                    return Ok(());
                }
                launch_embedded_blocking(runtime_handle, move || {
                    kv_checkpoint::save_embedded_compiler_hashes(&compiler_state)
                })
                .await
                .map_err(|error| format!("compiler hash save task failed: {error}"))?
            })
            .await,
        );
    }

    if state.system_includes_loaded.load(Ordering::Acquire) {
        let includes = state
            .system_includes
            .with_for(STATE_TIMEOUT, |includes| {
                includes.take_dirty().then(|| includes.clone())
            })
            .await;
        if includes.is_some() {
            any_persisted = true;
        }
        let includes_state = Arc::clone(state);
        steps.push(
            flush_step("system_includes", async move {
                let Some(includes) = includes else {
                    return Ok(());
                };
                launch_embedded_blocking(runtime_handle, move || {
                    kv_checkpoint::save_embedded_system_includes(&includes_state, &includes)
                })
                .await
                .map_err(|error| format!("system includes save task failed: {error}"))?
            })
            .await,
        );
    }

    // These snapshots are independent of the depgraph load. Persist them
    // before the potentially long startup-load wait so a short host exit
    // budget can keep their latest state even when the graph is still loading.
    let depgraph_path = embedded_depgraph_file_path(state);
    let depgraph_state = Arc::clone(state);
    let depgraph_persisted = Arc::new(AtomicBool::new(false));
    let depgraph_persisted_step = Arc::clone(&depgraph_persisted);
    steps.push(
        flush_step("depgraph", async move {
            if !super::embedded_bringup::await_depgraph_load(&depgraph_state).await {
                tracing::warn!(
                    "startup depgraph load still pending; flush keeps the on-disk graph"
                );
                return Ok(());
            }
            let dg = depgraph_state.dep_graph.load_full();
            if !dg.take_dirty() && !dg.has_pending_contexts() {
                return Ok(());
            }
            depgraph_persisted_step.store(true, Ordering::Release);
            let save_state = Arc::clone(&depgraph_state);
            run_depgraph_save_with(depgraph_state, runtime_handle, move |dg| {
                kv_checkpoint::save_embedded_depgraph(&save_state, dg, depgraph_path.as_path())
            })
            .await
            .map_err(|error| format!("depgraph save task failed: {error}"))?
        })
        .await,
    );
    if depgraph_persisted.load(Ordering::Acquire) {
        any_persisted = true;
    }

    if any_persisted {
        if let Some(kv) = state.kv_store_if_open() {
            let _ = launch_embedded_blocking(runtime_handle, move || {
                kv_checkpoint::checkpoint_idle(Some(&kv), 0)
            })
            .await;
        }
    }

    steps.push(
        flush_step("durability_flush", async {
            if !any_persisted {
                return Ok(());
            }
            state
                .record_checkpoint_files()
                .map_err(|error| error.to_string())?;
            state
                .checkpoint_flush
                .handle()
                .flush(crate::core::wait::HELPER_JOIN)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
        .await,
    );

    EmbeddedFlushReport {
        pending_writes_drained,
        index_writer_drained,
        steps,
        artifact_entries,
        metadata_entries,
    }
}

fn embedded_depgraph_file_path(state: &SharedState) -> crate::core::NormalizedPath {
    depgraph_file_path_for_cache_dir(&state.cache_dir)
}

fn drain_step(step: &str, drained: bool, started: std::time::Instant) -> EmbeddedFlushStepReport {
    EmbeddedFlushStepReport {
        step: step.to_owned(),
        outcome: if drained {
            FlushStepOutcome::Completed
        } else {
            FlushStepOutcome::TimedOut
        },
        elapsed_ns: started.elapsed().as_nanos(),
    }
}

#[cfg(test)]
#[path = "tests/embedded_flush_ownership.rs"]
mod flush_ownership_tests;

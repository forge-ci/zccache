//! Session-start, session-end, session-stats subcommands and their JSON helpers.

use crate::core::NormalizedPath;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;

use super::super::session_end_idempotent;
use super::util::{format_duration_ms, print_json, resolve_endpoint, LOST_CONNECTION_MSG};
use crate::cli::runtime::ensure_daemon;

#[derive(serde::Serialize)]
struct SessionStartedOutput<'a> {
    session_id: &'a str,
    started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    journal_path: Option<String>,
}

/// `status` of a `session-stats --json` document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum SessionStatsStatus {
    Ok,
    Unavailable,
    Error,
    NotTracked,
}

#[derive(serde::Serialize)]
struct SessionStatsUnavailablePayload<'a> {
    status: SessionStatsStatus,
    session_id: &'a str,
    reason: &'a str,
}

#[derive(serde::Serialize)]
struct SessionStatsErrorPayload<'a> {
    status: SessionStatsStatus,
    session_id: &'a str,
    error: &'a str,
}

#[derive(serde::Serialize)]
struct SessionStatsNotTrackedPayload<'a> {
    status: SessionStatsStatus,
    session_id: &'a str,
    message: &'static str,
}

#[derive(serde::Serialize)]
struct PhaseProfileSummaryPayload<'a> {
    hit_count: u64,
    miss_count: u64,
    parse_args_ns: u64,
    build_context_ns: u64,
    hash_source_ns: u64,
    hash_headers_ns: u64,
    depgraph_check_ns: u64,
    request_cache_lookup_ns: u64,
    cross_root_validate_ns: u64,
    artifact_lookup_ns: u64,
    write_output_ns: u64,
    bookkeeping_ns: u64,
    total_hit_ns: u64,
    compiler_exec_ns: u64,
    include_scan_ns: u64,
    hash_all_ns: u64,
    artifact_store_ns: u64,
    total_miss_ns: u64,
    staged: &'a crate::protocol::StagedProfileSummary,
}

impl<'a> From<&'a crate::protocol::PhaseProfileSummary> for PhaseProfileSummaryPayload<'a> {
    fn from(p: &'a crate::protocol::PhaseProfileSummary) -> Self {
        Self {
            hit_count: p.hit_count,
            miss_count: p.miss_count,
            parse_args_ns: p.parse_args_ns,
            build_context_ns: p.build_context_ns,
            hash_source_ns: p.hash_source_ns,
            hash_headers_ns: p.hash_headers_ns,
            depgraph_check_ns: p.depgraph_check_ns,
            request_cache_lookup_ns: p.request_cache_lookup_ns,
            cross_root_validate_ns: p.cross_root_validate_ns,
            artifact_lookup_ns: p.artifact_lookup_ns,
            write_output_ns: p.write_output_ns,
            bookkeeping_ns: p.bookkeeping_ns,
            total_hit_ns: p.total_hit_ns,
            compiler_exec_ns: p.compiler_exec_ns,
            include_scan_ns: p.include_scan_ns,
            hash_all_ns: p.hash_all_ns,
            artifact_store_ns: p.artifact_store_ns,
            total_miss_ns: p.total_miss_ns,
            staged: &p.staged,
        }
    }
}

#[derive(serde::Serialize)]
struct SessionStatsPayload<'a> {
    status: SessionStatsStatus,
    session_id: &'a str,
    duration_ms: u64,
    compilations: u64,
    hits: u64,
    misses: u64,
    non_cacheable: u64,
    errors: u64,
    errors_cached: u64,
    time_saved_ms: u64,
    unique_sources: u64,
    bytes_read: u64,
    bytes_written: u64,
    hit_rate: Option<f64>,
    lookup_outcomes: &'a crate::protocol::LookupOutcomes,
    phase_profile: Option<PhaseProfileSummaryPayload<'a>>,
}

impl<'a> SessionStatsPayload<'a> {
    fn from_stats(session_id: &'a str, stats: &'a crate::protocol::SessionStats) -> Self {
        let total = stats.hits + stats.misses;
        let hit_rate = if total > 0 {
            Some(stats.hits as f64 / total as f64)
        } else {
            None
        };
        Self {
            status: SessionStatsStatus::Ok,
            session_id,
            duration_ms: stats.duration_ms,
            compilations: stats.compilations,
            hits: stats.hits,
            misses: stats.misses,
            non_cacheable: stats.non_cacheable,
            errors: stats.errors,
            errors_cached: stats.errors_cached,
            time_saved_ms: stats.time_saved_ms,
            unique_sources: stats.unique_sources,
            bytes_read: stats.bytes_read,
            bytes_written: stats.bytes_written,
            hit_rate,
            lookup_outcomes: &stats.lookup_outcomes,
            phase_profile: stats
                .phase_profile
                .as_ref()
                .map(PhaseProfileSummaryPayload::from),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SessionStartPrivateOptions {
    pub(crate) cache_dir: Option<NormalizedPath>,
    pub(crate) private_daemon: bool,
    pub(crate) daemon_name: Option<String>,
    pub(crate) owner_pids: Vec<u32>,
    pub(crate) private_env: Vec<(String, String)>,
}

impl SessionStartPrivateOptions {
    fn enabled(&self) -> bool {
        self.private_daemon
            || self.daemon_name.is_some()
            || !self.owner_pids.is_empty()
            || !self.private_env.is_empty()
    }

    pub(crate) fn ensure_private_identity(&mut self, explicit_endpoint: Option<&str>) {
        if !self.enabled() || self.daemon_name.is_some() {
            return;
        }

        let raw_name = explicit_endpoint
            .map(|endpoint| format!("endpoint-{endpoint}"))
            .unwrap_or_else(|| format!("private-{}", std::process::id()));
        self.daemon_name = crate::core::config::sanitize_daemon_namespace(&raw_name)
            .or_else(|| Some(format!("private-{}", std::process::id())));
    }
}

struct ScopedDaemonEnv {
    cache_dir: Option<OsString>,
    daemon_namespace: Option<OsString>,
}

impl ScopedDaemonEnv {
    fn apply(options: &SessionStartPrivateOptions) -> Self {
        let previous = Self {
            cache_dir: zccache_core::config::EnvKey::ZccacheCacheDir.get_os(),
            daemon_namespace: zccache_core::config::EnvKey::ZccacheDaemonNamespace.get_os(),
        };
        if let Some(cache_dir) = options.cache_dir.as_ref() {
            zccache_core::config::EnvKey::ZccacheCacheDir.set_var(cache_dir.as_os_str());
        }
        if let Some(name) = options.daemon_name.as_deref() {
            if let Some(namespace) = crate::core::config::sanitize_daemon_namespace(name) {
                zccache_core::config::EnvKey::ZccacheDaemonNamespace.set_var(namespace);
            }
        }
        previous
    }
}

impl Drop for ScopedDaemonEnv {
    fn drop(&mut self) {
        match &self.cache_dir {
            Some(value) => zccache_core::config::EnvKey::ZccacheCacheDir.set_var(value),
            None => zccache_core::config::EnvKey::ZccacheCacheDir.remove_var(),
        }
        match &self.daemon_namespace {
            Some(value) => zccache_core::config::EnvKey::ZccacheDaemonNamespace.set_var(value),
            None => zccache_core::config::EnvKey::ZccacheDaemonNamespace.remove_var(),
        }
    }
}

pub(crate) fn resolve_session_start_endpoint(
    explicit: Option<&str>,
    options: &SessionStartPrivateOptions,
) -> String {
    if let Some(endpoint) = explicit {
        return endpoint.to_string();
    }
    if let Some(name) = options.daemon_name.as_deref() {
        return crate::ipc::endpoint_for_private_daemon_name(
            options.cache_dir.as_ref().map(|p| p.as_path()),
            name,
        );
    }
    if let Some(cache_dir) = options.cache_dir.as_ref() {
        return crate::ipc::endpoint_for_cache_dir(cache_dir.as_path(), None);
    }
    resolve_endpoint(None)
}

pub(crate) fn parse_private_env_assignments(
    raw: &[String],
) -> Result<Vec<(String, String)>, String> {
    let mut parsed = Vec::with_capacity(raw.len());
    for assignment in raw {
        let Some((key, value)) = assignment.split_once('=') else {
            return Err(format!(
                "--private-env must be KEY=VALUE, got `{assignment}`"
            ));
        };
        if key.is_empty() {
            return Err("--private-env key must not be empty".to_string());
        }
        if key.contains('\0') || value.contains('\0') {
            return Err("--private-env must not contain NUL bytes".to_string());
        }
        parsed.push((key.to_string(), value.to_string()));
    }
    Ok(parsed)
}

pub(crate) async fn cmd_session_start(
    endpoint: &str,
    cwd: &Path,
    log: Option<&Path>,
    track_stats: bool,
    journal: Option<NormalizedPath>,
    profile: bool,
    private_options: SessionStartPrivateOptions,
) -> ExitCode {
    let _daemon_env = ScopedDaemonEnv::apply(&private_options);
    if let Err(e) = ensure_daemon(endpoint).await {
        eprintln!("zccache[err][D]: cannot start daemon at {endpoint}: {e}");
        return ExitCode::FAILURE;
    }

    let request = crate::protocol::Request::SessionStart {
        client_pid: std::process::id(),
        working_dir: cwd.into(),
        log_file: log.map(NormalizedPath::from),
        track_stats,
        journal_path: journal,
        profile,
        private_daemon: private_options.enabled().then(|| {
            crate::protocol::PrivateDaemonSessionOptions {
                daemon_name: private_options
                    .daemon_name
                    .as_deref()
                    .and_then(crate::core::config::sanitize_daemon_namespace),
                endpoint: Some(endpoint.to_string()),
                cache_dir: private_options.cache_dir.clone(),
                owner_pids: private_options.owner_pids.clone(),
                env: private_options.private_env.clone(),
            }
        }),
    };
    let recv_result = match crate::ipc::full_family_roundtrip(
        endpoint,
        &request,
        crate::ipc::DEFAULT_CLIENT_RECV_TIMEOUT,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("zccache[err][R]: daemon roundtrip failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    match recv_result {
        Some(crate::protocol::Response::SessionStarted {
            session_id,
            journal_path,
        }) => {
            // One-line JSON so scripts can parse both the session ID and start time:
            //   result=$(zccache session-start)
            let started_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let output = SessionStartedOutput {
                session_id: &session_id,
                started_at,
                journal_path: journal_path.as_ref().map(|jp| jp.display().to_string()),
            };
            if let Ok(line) = serde_json::to_string(&output) {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Some(crate::protocol::Response::Error { message }) => {
            eprintln!("session-start failed: {message}");
            ExitCode::FAILURE
        }
        None => {
            eprintln!("{LOST_CONNECTION_MSG}");
            ExitCode::FAILURE
        }
        Some(other) => {
            eprintln!("zccache[err][U]: unexpected response from daemon: {other:?}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn cmd_session_end(endpoint: &str, session_id: String, json: bool) -> ExitCode {
    // Thin wrapper around the shared library entry point. All daemon
    // callers (CLI, soldr, future tools) must agree on what "the daemon
    // is gone" means — see `session_end_idempotent` for the contract
    // and issue #159 for why this lives in the library.
    match session_end_idempotent(endpoint, &session_id) {
        Ok(Some(s)) => {
            if json {
                print_session_stats_json(&session_id, &s);
            } else {
                print_session_stats_human(&session_id, &s, "complete");
            }
            ExitCode::SUCCESS
        }
        // `Ok(None)` covers both:
        //   - daemon was unreachable (already logged by the library), and
        //   - daemon was reached but had no stats for this session.
        // Both are no-op successes.
        Ok(None) => {
            if json {
                print_session_stats_unavailable_json(&session_id, "stats_unavailable");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            if json {
                print_session_stats_error_json(&session_id, &e.to_string());
            } else {
                eprintln!("zccache: session-end failed: {e}");
            }
            ExitCode::FAILURE
        }
    }
}

pub(crate) async fn cmd_session_stats(endpoint: &str, session_id: String, json: bool) -> ExitCode {
    let request = crate::protocol::Request::SessionStats {
        session_id: session_id.clone(),
    };
    let recv_result = match crate::ipc::full_family_roundtrip(
        endpoint,
        &request,
        crate::ipc::DEFAULT_CLIENT_RECV_TIMEOUT,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let message = format!("zccache: daemon roundtrip failed: {e}");
            if json {
                print_session_stats_error_json(&session_id, &message);
            } else {
                eprintln!("{message}");
            }
            return ExitCode::FAILURE;
        }
    };
    match recv_result {
        Some(crate::protocol::Response::SessionStatsResult { stats }) => {
            if let Some(s) = stats {
                if json {
                    print_session_stats_json(&session_id, &s);
                } else {
                    print_session_stats_human(&session_id, &s, "active");
                }
            } else if json {
                print_session_stats_unavailable_json(&session_id, "stats_not_enabled");
            } else {
                eprintln!("Session {session_id}: stats tracking not enabled");
            }
            ExitCode::SUCCESS
        }
        Some(crate::protocol::Response::Error { message }) => {
            if json {
                print_session_stats_error_json(&session_id, &message);
            } else {
                eprintln!("session-stats failed: {message}");
            }
            ExitCode::FAILURE
        }
        None => {
            let message = LOST_CONNECTION_MSG;
            if json {
                print_session_stats_error_json(&session_id, message);
            } else {
                eprintln!("{message}");
            }
            ExitCode::FAILURE
        }
        Some(other) => {
            let message = format!("zccache: unexpected response from daemon: {other:?}");
            if json {
                print_session_stats_error_json(&session_id, &message);
            } else {
                eprintln!("{message}");
            }
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn print_session_stats_human(
    session_id: &str,
    stats: &crate::protocol::SessionStats,
    state: &str,
) {
    let total = stats.hits + stats.misses;
    let hit_rate = if total > 0 {
        format!("{:.1}%", stats.hits as f64 / total as f64 * 100.0)
    } else {
        "n/a".to_string()
    };
    let label = if state == "active" {
        format!(
            "Session {session_id} (active, {})",
            format_duration_ms(stats.duration_ms)
        )
    } else {
        format!(
            "Session {session_id} {state} ({})",
            format_duration_ms(stats.duration_ms)
        )
    };
    eprintln!("{label}");
    eprintln!(
        "  {} compilations: {} hits, {} misses, {} non-cacheable, {} cached errors",
        stats.compilations, stats.hits, stats.misses, stats.non_cacheable, stats.errors_cached
    );
    eprintln!("  Hit rate: {hit_rate}");
    if stats.time_saved_ms > 0 {
        eprintln!("  Time saved: ~{}", format_duration_ms(stats.time_saved_ms));
    }
    if !crate::core::defender::is_quiet_env() {
        let depgraph_exists = crate::depgraph::depgraph_file_path().exists();
        let verbose = summary_verbose_env();
        for warning in session_summary_warnings(stats, depgraph_exists, verbose) {
            eprintln!("  {}", warning.render(std::io::stderr().is_terminal()));
        }
    }
}

pub(crate) fn print_session_stats_json(session_id: &str, stats: &crate::protocol::SessionStats) {
    print_json(&SessionStatsPayload::from_stats(session_id, stats));
}

pub(crate) fn print_session_stats_unavailable_json(session_id: &str, reason: &str) {
    print_json(&SessionStatsUnavailablePayload {
        status: SessionStatsStatus::Unavailable,
        session_id,
        reason,
    });
}

pub(crate) fn print_session_stats_error_json(session_id: &str, error: &str) {
    print_json(&SessionStatsErrorPayload {
        status: SessionStatsStatus::Error,
        session_id,
        error,
    });
}

#[cfg(test)]
pub(crate) fn session_stats_unavailable_json(session_id: &str, reason: &str) -> serde_json::Value {
    serde_json::to_value(SessionStatsUnavailablePayload {
        status: SessionStatsStatus::Unavailable,
        session_id,
        reason,
    })
    .unwrap_or_default()
}

pub(crate) fn session_stats_error_json(session_id: &str, error: &str) -> serde_json::Value {
    serde_json::to_value(SessionStatsErrorPayload {
        status: SessionStatsStatus::Error,
        session_id,
        error,
    })
    .unwrap_or_default()
}

pub(crate) fn session_stats_json(
    session_id: &str,
    stats: &crate::protocol::SessionStats,
) -> serde_json::Value {
    serde_json::to_value(SessionStatsPayload::from_stats(session_id, stats)).unwrap_or_default()
}

const WASTED_DEPGRAPH_HIT_WARN_PCT: f64 = 10.0;
const COLD_SKIP_WARN_PCT: f64 = 50.0;
const CATASTROPHIC_HIT_RATE_WARN_PCT: f64 = 5.0;
const CATASTROPHIC_MIN_COMPILATIONS: u64 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSummaryWarning {
    message: String,
}

impl SessionSummaryWarning {
    fn new(message: String) -> Self {
        Self { message }
    }

    pub(crate) fn render(&self, color: bool) -> String {
        if color {
            format!("\x1b[33mWARNING: {}\x1b[0m", self.message)
        } else {
            format!("WARNING: {}", self.message)
        }
    }
}

pub(crate) fn session_summary_warnings(
    stats: &crate::protocol::SessionStats,
    depgraph_exists: bool,
    verbose: bool,
) -> Vec<SessionSummaryWarning> {
    let outcomes = &stats.lookup_outcomes;
    let total_lookups = outcomes
        .depgraph_hit_artifact_hit
        .saturating_add(outcomes.depgraph_hit_artifact_miss)
        .saturating_add(outcomes.depgraph_cold_skip)
        .saturating_add(outcomes.depgraph_other_miss.values().copied().sum::<u64>());
    let mut warnings = Vec::new();

    if let Some(pct) = percentage(outcomes.depgraph_hit_artifact_miss, total_lookups) {
        if pct > WASTED_DEPGRAPH_HIT_WARN_PCT {
            warnings.push(SessionSummaryWarning::new(format!(
                "{pct:.1}% of depgraph hits did not produce an artifact fetch; \
                 the cache is degraded (see #680 / #796 SI-3)"
            )));
        }
    }

    // #2462: only skips of contexts that predate the session point at the
    // classifier. A first build creates the graph file before this runs.
    if let Some(warning) = cold_skip_warning(outcomes, total_lookups, depgraph_exists) {
        warnings.push(SessionSummaryWarning::new(warning));
    }

    if depgraph_exists {
        let cacheable = stats.hits.saturating_add(stats.misses);
        if verbose && stats.compilations > CATASTROPHIC_MIN_COMPILATIONS && cacheable > 0 {
            let hit_rate = stats.hits as f64 / cacheable as f64 * 100.0;
            if hit_rate < CATASTROPHIC_HIT_RATE_WARN_PCT {
                warnings.push(SessionSummaryWarning::new(format!(
                    "catastrophic hit rate ({hit_rate:.1}%) over {} compilations; \
                     cache may be silently dead; capture last-session.log and file a bug",
                    stats.compilations
                )));
            }
        }
    }

    warnings
}

fn cold_skip_warning(
    outcomes: &crate::protocol::LookupOutcomes,
    total_lookups: u64,
    depgraph_exists: bool,
) -> Option<String> {
    use crate::protocol::DepgraphStart;
    let skipped = match outcomes.depgraph_start {
        DepgraphStart::Empty => return None,
        DepgraphStart::Populated => outcomes.depgraph_cold_skip_known,
        DepgraphStart::Unknown if depgraph_exists => outcomes.depgraph_cold_skip,
        DepgraphStart::Unknown => return None,
    };
    let pct = percentage(skipped, total_lookups).filter(|pct| *pct > COLD_SKIP_WARN_PCT)?;
    Some(if outcomes.depgraph_start == DepgraphStart::Populated {
        format!(
            "{pct:.1}% of lookups returned cold_skip for contexts already in the depgraph \
             at session start; the warm-cache classifier may be regressed (see #320 / #796 SI-2)"
        )
    } else {
        format!(
            "{pct:.1}% of lookups returned cold_skip; the depgraph state at session start is \
             unknown, and new contexts do this too, so this does not by itself show a \
             warm-cache regression (see #2462)"
        )
    })
}

fn percentage(part: u64, total: u64) -> Option<f64> {
    if total == 0 {
        return None;
    }
    Some(part as f64 / total as f64 * 100.0)
}

fn summary_verbose_env() -> bool {
    crate::core::config::summary_verbose_enabled()
}

pub(crate) async fn query_session_stats_json(
    endpoint: &str,
    session_id: &str,
) -> serde_json::Value {
    match query_session_stats(endpoint, session_id).await {
        Ok(Some(stats)) => session_stats_json(session_id, &stats),
        Ok(None) => serde_json::to_value(SessionStatsNotTrackedPayload {
            status: SessionStatsStatus::NotTracked,
            session_id,
            message: "session exists but stats tracking is not enabled",
        })
        .unwrap_or_default(),
        Err(err) => session_stats_error_json(session_id, &err),
    }
}

pub(crate) async fn query_session_stats(
    endpoint: &str,
    session_id: &str,
) -> Result<Option<crate::protocol::SessionStats>, String> {
    let request = crate::protocol::Request::SessionStats {
        session_id: session_id.to_string(),
    };
    let recv_result = crate::ipc::full_family_roundtrip(
        endpoint,
        &request,
        crate::ipc::DEFAULT_CLIENT_RECV_TIMEOUT,
    )
    .await
    .map_err(|err| format!("session stats daemon roundtrip failed: {err}"))?;
    match recv_result {
        Some(crate::protocol::Response::SessionStatsResult { stats }) => Ok(stats),
        Some(crate::protocol::Response::Error { message }) => Err(message),
        Some(other) => Err(format!("unexpected daemon response: {other:?}")),
        None => Err(LOST_CONNECTION_MSG.to_string()),
    }
}

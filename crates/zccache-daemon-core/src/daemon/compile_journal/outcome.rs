//! Map a [`crate::protocol::Response`] to a journal-ready tuple.

use serde::{Deserialize, Serialize};

use crate::protocol::Response;

use super::miss_reason;

/// Closed set of `outcome` values in the compile journal.
///
/// The serialized spellings are the journal schema (`docs/journal-schema.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalOutcome {
    Hit,
    Miss,
    Passthrough,
    Error,
    CachedError,
    LinkHit,
    LinkMiss,
}

impl JournalOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Passthrough => "passthrough",
            Self::Error => "error",
            Self::CachedError => "cached_error",
            Self::LinkHit => "link_hit",
            Self::LinkMiss => "link_miss",
        }
    }

    /// Parse the journal spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Hit,
            Self::Miss,
            Self::Passthrough,
            Self::Error,
            Self::CachedError,
            Self::LinkHit,
            Self::LinkMiss,
        ]
        .into_iter()
        .find(|outcome| outcome.as_str() == text)
    }

    /// Whether the row describes a cache miss, compile or link.
    #[must_use]
    pub const fn is_miss(self) -> bool {
        matches!(self, Self::Miss | Self::LinkMiss)
    }
}

/// Extract outcome string, exit code, and default miss reason from a Response.
///
/// Returns `None` for non-compile/link responses (Ping, Status, etc.). The
/// third tuple element is `Some(_)` only when the outcome is `"miss"` or
/// `"link_miss"` (issue #322 acceptance criteria #1: every miss carries a
/// reason). Concrete attributions (`context_not_found`, etc.) are layered
/// on by the compile-handler in follow-up work; this function is the
/// canonical *default* so the journal-writer cannot accidentally omit the
/// field.
pub fn extract_outcome(response: &Response) -> Option<(JournalOutcome, i32, Option<&'static str>)> {
    match response {
        Response::CompileResult {
            exit_code, cached, ..
        } => {
            if *exit_code != 0 {
                if *cached && *exit_code > 0 {
                    Some((JournalOutcome::CachedError, *exit_code, None))
                } else {
                    Some((JournalOutcome::Error, *exit_code, None))
                }
            } else if *cached {
                Some((JournalOutcome::Hit, *exit_code, None))
            } else {
                Some((JournalOutcome::Miss, *exit_code, Some(miss_reason::UNKNOWN)))
            }
        }
        Response::LinkResult {
            exit_code, cached, ..
        } => {
            if *exit_code != 0 {
                Some((JournalOutcome::Error, *exit_code, None))
            } else if *cached {
                Some((JournalOutcome::LinkHit, *exit_code, None))
            } else {
                Some((
                    JournalOutcome::LinkMiss,
                    *exit_code,
                    Some(miss_reason::UNKNOWN),
                ))
            }
        }
        Response::Error { .. } => Some((JournalOutcome::Error, -1, None)),
        Response::Pong
        | Response::ShuttingDown
        | Response::Status(_)
        | Response::LookupResult(_)
        | Response::StoreResult(_)
        | Response::SessionStarted { .. }
        | Response::SessionEnded { .. }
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
        | Response::CompileProgress { .. } => None,
    }
}

/// Return exact Unix compiler-signal metadata carried by a compile response.
/// Infrastructure errors remain signal-less even though their sentinel exit
/// code is also negative.
#[must_use]
pub fn termination_signal(response: &Response) -> Option<i32> {
    match response {
        Response::CompileResult { exit_code, .. } => {
            crate::platform::process::exit::termination_signal_from_exit_code(*exit_code)
        }
        Response::Pong
        | Response::ShuttingDown
        | Response::Status(_)
        | Response::LookupResult(_)
        | Response::StoreResult(_)
        | Response::SessionStarted { .. }
        | Response::SessionEnded { .. }
        | Response::LinkResult { .. }
        | Response::Error { .. }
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
        | Response::CompileProgress { .. } => None,
    }
}

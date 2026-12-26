//! Telling a finished session from one somebody is still using (#2510).

use std::time::{Duration, Instant};

use super::{Session, SessionId, SessionManager};

/// How long a live process can keep an idle session open. Bounded because a
/// PID is reused once its owner is gone.
pub const LIVE_CLIENT_REAP_CAP: Duration = Duration::from_secs(24 * 60 * 60);

/// A request running for a session. No reaper closes the session while one
/// exists, and dropping it counts as activity.
#[must_use = "the session is only held while this value lives"]
pub struct InFlight<'a> {
    manager: &'a SessionManager,
    id: SessionId,
}

impl SessionManager {
    /// Hold a session open for one request. `None` if it does not exist.
    pub fn begin_request(&self, id: SessionId) -> Option<InFlight<'_>> {
        // The entry guard excludes the reapers, which look at both maps.
        let _session = self.sessions.get_mut(&id)?;
        *self.in_flight.entry(id).or_insert(0) += 1;
        Some(InFlight { manager: self, id })
    }

    /// Remove sessions that have been idle longer than the timeout, keeping
    /// those with a request running or a client or owner that `is_alive`.
    pub fn cleanup_expired_unless<F>(&self, is_alive: F) -> Vec<Session>
    where
        F: Fn(u32) -> bool,
    {
        let now = Instant::now();
        let Some(cutoff) = now.checked_sub(self.idle_timeout) else {
            return Vec::new(); // timeout exceeds uptime; nothing can be expired
        };
        let mut expired = Vec::new();

        self.sessions.retain(|id, session| {
            if session.last_activity >= cutoff || self.in_flight.contains_key(id) {
                return true;
            }
            if held_by_live_process(session, &is_alive, now) {
                return true;
            }
            expired.push(session.clone());
            false
        });

        expired
    }
}

/// Whether a live client or owner still holds `session`. Both reapers ask
/// this, so that neither closes what the other keeps.
pub(super) fn held_by_live_process<F>(session: &Session, is_alive: &F, now: Instant) -> bool
where
    F: Fn(u32) -> bool,
{
    let within_cap = now
        .checked_sub(LIVE_CLIENT_REAP_CAP)
        .is_none_or(|cap| session.last_activity >= cap);
    let mut pids = session.owner_pids.iter().chain([&session.client_pid]);
    // PID 0 names no client, and unix reports it alive.
    within_cap && pids.any(|&pid| pid != 0 && is_alive(pid))
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        // Before the count goes, so no reaper sees the old time without it.
        self.manager.touch(&self.id);
        self.manager.in_flight.remove_if_mut(&self.id, |_, count| {
            *count -= 1;
            *count == 0
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::SessionConfig;
    use super::*;

    fn config() -> SessionConfig {
        SessionConfig {
            client_pid: 1234,
            working_dir: "/work".into(),
            log_file: None,
            track_stats: false,
            journal_path: None,
            profile: false,
            private_env: Vec::new(),
            owner_pids: Vec::new(),
        }
    }

    #[test]
    fn a_request_in_flight_keeps_its_session() {
        let sessions = SessionManager::new(Duration::ZERO);
        let id = sessions.create(config());
        let first = sessions.begin_request(id);
        let second = sessions.begin_request(id);
        drop(first);

        assert!(sessions.cleanup_expired().is_empty());
        assert!(sessions
            .cleanup_dead_pids_idle_for(|_| false, Duration::ZERO)
            .is_empty());

        // A killed request drops its guard, so it blocks nothing for ever.
        drop(second);
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(sessions.cleanup_expired().len(), 1);
    }

    #[test]
    fn an_idle_session_goes_only_when_its_client_is_gone() {
        let sessions = SessionManager::new(Duration::ZERO);
        sessions.create(config());
        std::thread::sleep(Duration::from_millis(2));

        assert!(sessions
            .cleanup_expired_unless(|pid| pid == 1234)
            .is_empty());
        assert_eq!(sessions.cleanup_expired_unless(|_| false).len(), 1);
    }
}

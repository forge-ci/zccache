//! Private bookkeeping for short critical sections, independent of async runtimes.
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Waiting,
    Holding,
}

/// What a registered thread waits for or holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitKind {
    Mutex,
    RwLockRead,
    RwLockWrite,
    State,
    StateBlocking,
    RecvFor,
    SendFor,
    JoinFor,
    FileLockFor,
}

impl std::fmt::Display for WaitKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Mutex => "Mutex",
            Self::RwLockRead => "RwLock(read)",
            Self::RwLockWrite => "RwLock(write)",
            Self::State => "State",
            Self::StateBlocking => "State(blocking)",
            Self::RecvFor => "wait::recv_for",
            Self::SendFor => "wait::send_for",
            Self::JoinFor => "wait::join_for",
            Self::FileLockFor => "wait::file_lock_for",
        })
    }
}

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    owner: usize,
    kind: WaitKind,
    phase: Phase,
    site: &'static Location<'static>,
    thread: String,
    since: Instant,
    limit: Duration,
    reported: bool,
}

fn registry() -> &'static Mutex<Vec<Entry>> {
    static REGISTRY: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
    &REGISTRY
}

fn with_entries<R>(operation: impl FnOnce(&mut Vec<Entry>) -> R) -> R {
    // The only raw bookkeeping mutex. No user code, I/O or waits run under it.
    operation(&mut registry().lock().unwrap_or_else(PoisonError::into_inner))
}

fn thread_name() -> String {
    let thread = std::thread::current();
    thread
        .name()
        .map_or_else(|| format!("{:?}", thread.id()), str::to_owned)
}

pub(crate) fn warn_acquisition(site: &Location<'_>, bound: Duration) {
    if !enabled() {
        return;
    }
    let entries = with_entries(|entries| entries.clone());
    let text = format!(
        "zccache: essential acquisition at {site} is still waiting after {bound:?}\n{}",
        report(&entries, Instant::now(), false)
    );
    warn(reporter(), text);
}

fn warn(sender: &SyncSender<Diagnostic>, text: String) {
    // Seen here, before the one-slot queue that may drop a report.
    #[cfg(test)]
    observers().retain(|observer| observer.send(text.clone()).is_ok());
    let _ = sender.try_send(Diagnostic {
        text,
        complete: None,
    });
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(crate::config::lock_watchdog_enabled)
}

struct Diagnostic {
    text: String,
    complete: Option<SyncSender<()>>,
}

/// Exactly one process-lifetime writer and one queued report. A stuck sink
/// cannot accumulate writers or block the monitor.
fn reporter() -> &'static SyncSender<Diagnostic> {
    static REPORTER: OnceLock<SyncSender<Diagnostic>> = OnceLock::new();
    REPORTER.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<Diagnostic>(1);
        let _worker = std::thread::Builder::new()
            .name("zccache-lock-diagnostics".into())
            .spawn(move || {
                loop {
                    let diagnostic = match receiver.recv_timeout(Duration::from_secs(1)) {
                        Ok(diagnostic) => diagnostic,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    };
                    // Direct I/O survives libtest capture. Only this dedicated
                    // writer can block on the sink.
                    deliver(diagnostic, &mut std::io::stderr(), |text| {
                        let _ = crate::crash::write_watchdog_dump(text);
                    });
                }
            });
        sender
    })
}

/// An acknowledged report is persisted first, then written, then confirmed.
fn deliver(diagnostic: Diagnostic, sink: &mut dyn std::io::Write, persist: impl FnOnce(&str)) {
    if diagnostic.complete.is_some() {
        persist(&diagnostic.text);
    }
    let _ = sink.write_all(diagnostic.text.as_bytes());
    if let Some(complete) = diagnostic.complete {
        let _ = complete.try_send(());
    }
}

#[cfg(test)]
fn observers() -> std::sync::MutexGuard<'static, Vec<mpsc::Sender<String>>> {
    static OBSERVERS: Mutex<Vec<mpsc::Sender<String>>> = Mutex::new(Vec::new());
    OBSERVERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Make `owner`'s held lock overdue and return the monitor thread's report of
/// it. Time is injected by backdating the registration, so nothing here
/// depends on how fast the host is (zccache#2511).
#[cfg(test)]
pub(crate) fn report_of_overdue_holder<T: ?Sized>(owner: &T) -> String {
    let (sender, reports) = mpsc::channel();
    observers().push(sender);
    let owner = std::ptr::from_ref(owner).cast::<()>() as usize;
    with_entries(|entries| {
        let held = entries
            .iter_mut()
            .find(|entry| entry.owner == owner && entry.phase == Phase::Holding)
            .expect("the holder is registered");
        held.since = held
            .since
            .checked_sub(held.limit)
            .expect("the host has been up longer than one hold budget");
        held.reported = false;
    });
    let ours = format!("owner={owner:#x} ");
    loop {
        // Only a hang guard: reached when no report ever comes.
        let text = crate::wait::recv_for(&reports, Duration::from_secs(60))
            .expect("the watchdog never reported the overdue holder");
        // A report lists every lock, so another test's holder can trigger one
        // that names ours before ours was found overdue: check our own line.
        let overdue = |line: &str| {
            let field = |name: &str| {
                line.split_whitespace()
                    .find_map(|word| word.strip_prefix(name)?.parse::<u128>().ok())
            };
            line.contains("Holding")
                && line.contains(&ours)
                && field("age_ns=") >= field("budget_ns=")
        };
        if text.contains("lock hold exceeded") && text.lines().any(overdue) {
            return text;
        }
    }
}

#[cfg(test)]
pub(crate) fn registered<T: ?Sized>(owner: &T) -> usize {
    let owner = std::ptr::from_ref(owner).cast::<()>() as usize;
    with_entries(|entries| entries.iter().filter(|entry| entry.owner == owner).count())
}

/// Owns one waiting/holding registration; cancellation and unwinding remove it.
#[derive(Debug)]
pub(crate) struct Ticket(u64);

impl Ticket {
    pub(crate) fn waiting<T: ?Sized>(
        owner: &T,
        kind: WaitKind,
        site: &'static Location<'static>,
    ) -> Self {
        Self::waiting_with_limit(owner, kind, site, super::sync::STATE_TIMEOUT)
    }

    pub(crate) fn waiting_with_limit<T: ?Sized>(
        owner: &T,
        kind: WaitKind,
        site: &'static Location<'static>,
        limit: Duration,
    ) -> Self {
        if !enabled() {
            return Self(0);
        }
        start();
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let entry = Entry {
            id,
            owner: std::ptr::from_ref(owner).cast::<()>() as usize,
            kind,
            phase: Phase::Waiting,
            site,
            thread: thread_name(),
            since: Instant::now(),
            limit,
            reported: false,
        };
        with_entries(|entries| entries.push(entry));
        Self(id)
    }

    pub(crate) fn holding(&mut self, limit: Duration) {
        if self.0 == 0 {
            return;
        }
        let thread = thread_name();
        with_entries(|entries| {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.id == self.0) {
                entry.phase = Phase::Holding;
                entry.since = Instant::now();
                entry.limit = limit;
                entry.reported = false;
                entry.thread = thread;
            }
        });
    }
}

#[cfg(test)]
#[path = "sync_watchdog_registry_tests.rs"]
mod tests;

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        with_entries(|entries| {
            if let Some(index) = entries.iter().position(|entry| entry.id == self.0) {
                entries.swap_remove(index);
            }
        });
    }
}

/// Formatting and stderr writes run outside the registry mutex.
fn report(entries: &[Entry], now: Instant, holding: bool) -> String {
    use std::fmt::Write;
    let phase = if holding { "hold" } else { "wait" };
    let mut text = format!("zccache: lock {phase} exceeded its budget. Registered sites:\n");
    for entry in entries {
        let _ = writeln!(
            text,
            "  {:?} {} owner={:#x} age_ns={} budget_ns={} at {} (thread {})",
            entry.phase,
            entry.kind,
            entry.owner,
            now.saturating_duration_since(entry.since).as_nanos(),
            entry.limit.as_nanos(),
            entry.site,
            entry.thread,
        );
    }
    text
}

/// Overdue holders and waiters are reported once each and never terminate the
/// process. A holder stuck in a kernel filesystem wait (for example a btrfs
/// log commit during a host I/O stall) cannot be cancelled by aborting; doing
/// so only adds a core dump to the stalled disk and drops warm daemon state.
fn decision(entries: &mut [Entry], now: Instant) -> Option<(bool, Vec<Entry>)> {
    let mut holding = false;
    let mut notify = false;
    for entry in entries.iter_mut() {
        if entry.reported || now.saturating_duration_since(entry.since) < entry.limit {
            continue;
        }
        entry.reported = true;
        notify = true;
        holding |= entry.phase == Phase::Holding;
    }
    notify.then(|| (holding, entries.to_vec()))
}

fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let sender = reporter().clone();
        if let Err(error) = std::thread::Builder::new()
            .name("zccache-lock-watchdog".into())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(100));
                let now = Instant::now();
                let observation = with_entries(|entries| decision(entries, now));
                if let Some((holding, entries)) = observation {
                    let text = report(&entries, now, holding);
                    warn(&sender, text);
                }
            })
        {
            warn(
                reporter(),
                format!("zccache: lock watchdog could not start: {error}\n"),
            );
        }
    });
}

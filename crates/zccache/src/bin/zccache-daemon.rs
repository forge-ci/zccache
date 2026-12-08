//! zccache daemon process.
//!
//! Thin shim (issue #997): the daemon `main` lives in the library at
//! [`zccache::daemon::entry`] so it can be invoked both here and from the
//! `zccache` binary's argv[0] multi-call dispatch (issue #998). This file
//! only installs the global allocator (which must live in the final binary,
//! not the library) and delegates.

#[global_allocator]
static GLOBAL: kernal_api::allocator::Allocator = kernal_api::allocator::Allocator::new();

fn main() -> std::process::ExitCode {
    // #2268: the daemon's `posix_spawn` helper is this executable re-run with
    // `KERNAL_API_SPAWN_HELPER`; enter its loop before any thread starts.
    kernal_api::spawn_helper::run_if_requested();
    if let Err(error) = zccache::dev_daemon_identity::initialize() {
        eprintln!("zccache-daemon: failed to establish development daemon identity: {error}");
        return std::process::ExitCode::FAILURE;
    }
    zccache::daemon::entry::run();
    std::process::ExitCode::SUCCESS
}

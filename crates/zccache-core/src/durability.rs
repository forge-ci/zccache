//! Coalesced disk barriers for explicit cache checkpoints.
//!
//! Ordinary cache publication uses the OS page cache. A checkpoint can
//! register its final paths here after closing and atomically renaming them.

use crate::NormalizedPath;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

/// Environment switch for checkpoint disk barriers.
pub const DURABILITY_ENV: &str = "ZCCACHE_DURABILITY";

/// Whether explicit checkpoints should fsync their files and directories.
///
/// `ZCCACHE_DURABILITY=none` keeps every checkpoint write (the files are still
/// rewritten and renamed into place) but skips the `fsync` barriers, for hosts
/// whose cache is disposable, such as CI runners. Unset, empty or
/// `checkpoint` keep the barriers; any other value keeps them and warns.
#[must_use]
pub fn checkpoint_sync_from_env() -> bool {
    checkpoint_sync_for(
        crate::config::EnvKey::ZccacheDurability
            .var()
            .ok()
            .as_deref(),
    )
}

#[must_use]
pub fn checkpoint_sync_for(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("" | "checkpoint") => true,
        Some("none") => false,
        Some(other) => {
            tracing::warn!(
                value = other,
                "unknown {DURABILITY_ENV} value; keeping checkpoint fsync (expected none or checkpoint)"
            );
            true
        }
    }
}

#[derive(Clone, Debug)]
pub struct AsyncFlushHandle {
    sender: mpsc::Sender<Command>,
}

/// Owns the flush worker and drains queued paths on drop. Stop producers
/// before the final drain so their writes are covered by its fence.
#[derive(Debug)]
pub struct FlushGuard(AsyncFlushHandle);

enum Command {
    File(NormalizedPath),
    Directory(NormalizedPath),
    Fence(mpsc::Sender<io::Result<usize>>),
    Stop(mpsc::Sender<io::Result<usize>>),
}

impl FlushGuard {
    pub fn new() -> io::Result<Self> {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("zccache-flush".into())
            .spawn(move || run_worker(receiver))?;
        Ok(Self(AsyncFlushHandle { sender }))
    }

    pub fn handle(&self) -> &AsyncFlushHandle {
        &self.0
    }

    pub async fn shutdown(&self, timeout: Duration) -> io::Result<usize> {
        self.0.flush(timeout).await
    }
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.wait_for(Command::Stop, crate::wait::HELPER_JOIN) {
            tracing::warn!(%error, "cache checkpoint flush worker did not drain cleanly");
        }
    }
}

impl AsyncFlushHandle {
    /// Register a writable checkpoint file. Its parent directory is synced
    /// after the files in the batch. Missing files may have been retired.
    pub fn record_file(&self, path: &Path) -> io::Result<()> {
        self.send(Command::File(NormalizedPath::new(path)))
    }

    pub fn record_directory(&self, path: &Path) -> io::Result<()> {
        self.send(Command::Directory(NormalizedPath::new(path)))
    }

    pub async fn flush(&self, timeout: Duration) -> io::Result<usize> {
        let handle = self.clone();
        kernal_api::async_engine::launch_blocking(move || handle.flush_blocking(timeout))
            .await
            .map_err(io::Error::other)?
    }

    pub fn flush_blocking(&self, timeout: Duration) -> io::Result<usize> {
        self.wait_for(Command::Fence, timeout)
    }

    fn send(&self, command: Command) -> io::Result<()> {
        self.sender
            .send(command)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "flush worker stopped"))
    }

    fn wait_for(
        &self,
        command: impl FnOnce(mpsc::Sender<io::Result<usize>>) -> Command,
        timeout: Duration,
    ) -> io::Result<usize> {
        let (done, result) = mpsc::channel();
        self.send(command(done))?;
        crate::wait::recv_for(&result, timeout).map_err(|error| {
            let kind = match error {
                mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
            };
            io::Error::new(kind, error)
        })?
    }
}

fn run_worker(receiver: mpsc::Receiver<Command>) {
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    loop {
        let command = match crate::wait::recv_for(&receiver, crate::wait::LIFECYCLE_POLL) {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Command::File(path) => {
                if let Some(parent) = path
                    .as_path()
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    directories.insert(NormalizedPath::new(parent));
                }
                files.insert(path);
            }
            Command::Directory(path) => {
                directories.insert(path);
            }
            Command::Fence(done) => complete_drain(done, drain(&mut files, &mut directories)),
            Command::Stop(done) => {
                drop(receiver);
                complete_drain(done, drain(&mut files, &mut directories));
                break;
            }
        }
    }
}

fn complete_drain(done: mpsc::Sender<io::Result<usize>>, result: io::Result<usize>) {
    if let Err(error) = done.send(result) {
        if let Err(error) = error.0 {
            tracing::warn!(%error, "cache checkpoint sync failed after caller left");
        }
    }
}

fn drain(
    files: &mut HashSet<NormalizedPath>,
    directories: &mut HashSet<NormalizedPath>,
) -> io::Result<usize> {
    let mut synced = 0;
    let mut failure = None;
    let mut record = |result: io::Result<()>, path: &NormalizedPath| match result {
        Ok(()) => synced += 1,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            failure.get_or_insert_with(|| {
                io::Error::new(error.kind(), format!("sync {}: {error}", path.display()))
            });
        }
    };
    for file in files.drain() {
        record(
            std::fs::OpenOptions::new()
                .write(true)
                .open(file.as_path())
                .and_then(|file| file.sync_all()),
            &file,
        );
    }
    let mut directories: Vec<_> = directories.drain().collect();
    directories.sort_unstable_by_key(|path| std::cmp::Reverse(path.as_path().components().count()));
    for directory in directories {
        record(
            kernal_api::platform::fs::sync_directory_if_supported(directory.as_path()),
            &directory,
        );
    }
    failure.map_or(Ok(synced), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_drains_and_deduplicates_checkpoints() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.bin");
        std::fs::write(&path, b"checkpoint").unwrap();
        let guard = FlushGuard::new().unwrap();
        for _ in 0..3 {
            guard.handle().record_file(&path).unwrap();
        }
        guard
            .handle()
            .record_file(&root.path().join("retired"))
            .unwrap();
        assert_eq!(guard.shutdown(crate::wait::HELPER_JOIN).await.unwrap(), 2);
        assert_eq!(guard.shutdown(crate::wait::HELPER_JOIN).await.unwrap(), 0);
    }

    #[test]
    fn durability_none_disables_only_on_the_exact_value() {
        assert!(checkpoint_sync_for(None));
        assert!(checkpoint_sync_for(Some("")));
        assert!(checkpoint_sync_for(Some("checkpoint")));
        assert!(!checkpoint_sync_for(Some("none")));
        assert!(!checkpoint_sync_for(Some(" none ")));
        assert!(checkpoint_sync_for(Some("off")));
    }

    #[test]
    fn drop_stops_worker_even_with_a_cloned_handle() {
        let guard = FlushGuard::new().unwrap();
        let handle = guard.handle().clone();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.bin");
        std::fs::write(&path, b"checkpoint").unwrap();
        handle.record_file(&path).unwrap();
        drop(guard);
        assert_eq!(
            handle
                .flush_blocking(crate::wait::HELPER_JOIN)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}

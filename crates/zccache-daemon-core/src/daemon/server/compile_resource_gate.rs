//! Build-wide admission for unusually memory-intensive compiler units.
//!
//! C libraries such as SQLite ship as one multi-megabyte translation unit.
//! Published Rust crates can have the same shape without a large root file:
//! zccache's release crate folds its internal workspace into one rustc unit.
//! Ordinary compiles take shared admission; either kind of amalgamation takes
//! a bounded chance at exclusive admission before the compiler child is spawned.
//! If active work does not drain by the deadline, the unit waits for shared
//! admission instead. The resource permit remains live through cache
//! hashing/publication after the bounded compiler slot is returned for a
//! single unit. A staged batch instead takes one permit before processing
//! its collected child outputs.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::core::sync::{Barrier, ReadPermit, WritePermit};

use crate::compiler::CompilerFamily;

use super::SharedState;

const EXCLUSIVE_ADMISSION_WAIT: Duration = Duration::from_secs(30);

kernal_api::task_local! {
    pub(super) static HOST_ADMISSION_CLASS: Option<u32> = HOST_ADMISSION_CLASS_TLS;
}

const AMALGAMATION_BYTES: u64 = 1_000_000;
const KNOWN_C_AMALGAMATIONS: &[&str] = &["sqlite3.c", "zstd.c", "rocksdb.cc"];
const KNOWN_RUST_AMALGAMATIONS: &[&str] = &["zccache", "zccache_cli_core", "zccache_daemon_core"];

/// Compiler facts and request context supplied to an embedded host policy.
///
/// This deliberately exposes neither the daemon's semaphore nor its resource
/// lock. The host can classify the child zccache is about to spawn, but only
/// zccache can acquire its canonical admission in the safe order.
#[derive(Clone, Copy)]
pub struct HostCompilerRequest<'a> {
    family: CompilerFamily,
    args: &'a [String],
    source: Option<&'a Path>,
    env: &'a [(String, String)],
    host_admission_class: Option<u32>,
    exclusive: bool,
}

impl std::fmt::Debug for HostCompilerRequest<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostCompilerRequest")
            .field("family", &self.family)
            .field("args", &self.args)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl<'a> HostCompilerRequest<'a> {
    fn new(family: CompilerFamily, args: &'a [String], source: Option<&'a Path>) -> Self {
        Self {
            family,
            args,
            source,
            env: &[],
            host_admission_class: HOST_ADMISSION_CLASS.try_with(|class| *class).ok().flatten(),
            exclusive: false,
        }
    }

    fn with_environment(mut self, env: Option<&'a [(String, String)]>) -> Self {
        self.env = env.unwrap_or_default();
        self
    }

    /// Read a request-local compiler variable before the child is spawned.
    #[must_use]
    pub fn env_value(&self, name: &str) -> Option<&'a str> {
        self.env
            .iter()
            .rev()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }

    #[must_use]
    pub fn family(&self) -> CompilerFamily {
        self.family
    }

    #[must_use]
    pub fn args(&self) -> &'a [String] {
        self.args
    }

    #[must_use]
    pub fn source(&self) -> Option<&'a Path> {
        self.source
    }

    /// Scheduling class set by the embedded host for this request.
    #[must_use]
    pub fn host_admission_class(&self) -> Option<u32> {
        self.host_admission_class
    }

    /// Effective exclusivity after combining the built-in and host
    /// classifiers. Populated for the host's `acquire` callback.
    #[must_use]
    pub fn is_exclusive(&self) -> bool {
        self.exclusive
    }
}

/// A host policy could not classify an otherwise valid compiler request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HostAdmissionError(String);

impl HostAdmissionError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Optional embedded-host classification layered onto zccache's own policy.
///
/// Called only for a request that has already missed every cache-hit path and
/// is immediately about to acquire zccache-owned compiler admission. A host
/// returns `true` only to request exclusive admission; it cannot acquire or
/// reorder zccache's synchronization primitives. Returning an error rejects
/// the compile before any admission permit is acquired.
pub trait HostAdmissionClassifier: Send + Sync + 'static {
    fn requires_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
    ) -> Result<bool, HostAdmissionError>;

    /// Acquire host-owned admission after the resource gate and before
    /// zccache's compiler capacity permit. The returned permit is retained
    /// through compiler exit. Existing classifiers remain no-op by default.
    fn acquire<'a>(
        &'a self,
        _request: HostCompilerRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<HostAdmissionPermit, HostAdmissionError>> + Send + 'a>>
    {
        Box::pin(async { Ok(HostAdmissionPermit::default()) })
    }
}

/// Type-erased host resource lease retained through compiler exit.
#[derive(Default)]
pub struct HostAdmissionPermit {
    _guard: Option<Box<dyn Send + Sync + 'static>>,
}

impl HostAdmissionPermit {
    #[must_use]
    pub fn new(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _guard: Some(Box::new(guard)),
        }
    }
}

/// Fair shared/exclusive admission around real compiler execution.
///
/// The canonical write-preferring lock prevents newly arriving ordinary compiles
/// from starving an amalgamation after it reaches the queue.
#[derive(Clone, Default)]
pub(super) struct CompileResourceGate {
    inner: Arc<Barrier>,
}

pub(super) enum CompileResourcePermit {
    /// Remote execution owns no local resource admission.
    Remote,
    Shared {
        _guard: ReadPermit,
    },
    Exclusive {
        _guard: WritePermit,
    },
}

/// Resource admission comes first, then the host's capacity lease. Waiters
/// at the fair resource gate therefore consume no compiler capacity.
pub(super) struct ResourceAdmission {
    pub(super) exclusive_requested: bool,
    host: HostAdmissionPermit,
    resource: CompileResourcePermit,
}

/// Owns a FIFO compiler slot and the earlier layers of admission.
pub(super) struct CompilerAdmission {
    _compile: super::compile_progress::CompileGateGuard,
    admission: ResourceAdmission,
}

impl CompilerAdmission {
    pub(super) fn is_exclusive(&self) -> bool {
        matches!(
            self.admission.resource,
            CompileResourcePermit::Exclusive { .. }
        )
    }

    /// Return scarce compiler capacity while preserving build-wide resource
    /// ownership for the request's hashing and publication phases.
    pub(super) fn release_compiler_slot(self) -> CompileResourcePermit {
        let Self {
            _compile: compile,
            admission: ResourceAdmission { host, resource, .. },
        } = self;
        drop(compile);
        drop(host);
        resource
    }
}

impl CompileResourceGate {
    pub(super) async fn acquire(&self, exclusive: bool) -> CompileResourcePermit {
        if exclusive {
            match self.inner.try_write_for(EXCLUSIVE_ADMISSION_WAIT).await {
                Ok(guard) => return CompileResourcePermit::Exclusive { _guard: guard },
                Err(_) => tracing::warn!(
                    wait_secs = EXCLUSIVE_ADMISSION_WAIT.as_secs(),
                    "compiler exclusive admission expired; waiting for shared admission"
                ),
            }
        }
        CompileResourcePermit::Shared {
            _guard: self
                .inner
                .read_for(crate::core::sync::OPERATION_TIMEOUT)
                .await,
        }
    }
}

pub(super) async fn acquire_compiler_admission(
    state: &SharedState,
    admission: ResourceAdmission,
) -> Result<(CompilerAdmission, Option<usize>), kernal_api::async_engine::SemaphoreAcquireTimedOut>
{
    let (compile, available_before) = super::compile_progress::acquire_compile_gate(
        state.compile_concurrency.as_ref(),
        &state.compile_queue,
        zccache_core::sync::OPERATION_TIMEOUT,
    )
    .await?;
    Ok((
        CompilerAdmission {
            _compile: compile,
            admission,
        },
        available_before,
    ))
}

/// Decide whether one compiler invocation must run without sibling compilers.
pub(super) fn requires_exclusive_access(
    family: CompilerFamily,
    args: &[String],
    source_path: &Path,
) -> bool {
    match family {
        CompilerFamily::Rustc => is_known_rust_amalgamation(args),
        CompilerFamily::Gcc | CompilerFamily::Clang | CompilerFamily::Msvc => {
            let known = source_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| KNOWN_C_AMALGAMATIONS.contains(&name));
            known
                || std::fs::metadata(source_path)
                    .is_ok_and(|metadata| metadata.len() >= AMALGAMATION_BYTES)
        }
        CompilerFamily::Rustfmt => false,
    }
}

fn is_known_rust_amalgamation(args: &[String]) -> bool {
    rust_crate_name(args).is_some_and(|name| KNOWN_RUST_AMALGAMATIONS.contains(&name))
        && rust_crate_types_are_non_linking(args)
        && !rust_emit_is_metadata_only(args)
}

/// Whether `--emit` requests only metadata (and optionally dep-info), i.e.
/// `cargo check`, `cargo clippy`, or `cargo dylint`. Such units perform no
/// LLVM codegen and do not need the 30s exclusive barrier drain (soldr#4519).
fn rust_emit_is_metadata_only(args: &[String]) -> bool {
    let mut saw_metadata = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg == "--emit" {
            let Some(value) = args.next() else {
                return false;
            };
            value.as_str()
        } else if let Some(value) = arg.strip_prefix("--emit=") {
            value
        } else {
            continue;
        };
        for part in value.split(',') {
            match part.split('=').next().unwrap_or(part).trim() {
                "metadata" => saw_metadata = true,
                "dep-info" => {}
                _ => return false,
            }
        }
    }
    saw_metadata
}

pub(super) fn rust_crate_types_are_non_linking(args: &[String]) -> bool {
    if args.iter().any(|arg| arg == "--test") {
        return false;
    }

    let mut saw_crate_type = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg == "--crate-type" {
            let Some(value) = args.next() else {
                return false;
            };
            value.as_str()
        } else if let Some(value) = arg.strip_prefix("--crate-type=") {
            value
        } else {
            continue;
        };

        for crate_type in value.split(',') {
            saw_crate_type = true;
            if !matches!(crate_type, "lib" | "rlib") {
                return false;
            }
        }
    }
    saw_crate_type
}

fn rust_crate_name(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--crate-name" {
            return args.next().map(String::as_str);
        }
        if let Some(name) = arg.strip_prefix("--crate-name=") {
            return Some(name);
        }
    }
    None
}

/// Classify an invocation when parsing fell back to direct execution.
pub(super) fn requires_exclusive_access_from_args(
    family: CompilerFamily,
    args: &[String],
    cwd: &Path,
) -> bool {
    if family == CompilerFamily::Rustc {
        return is_known_rust_amalgamation(args);
    }
    if !matches!(
        family,
        CompilerFamily::Gcc | CompilerFamily::Clang | CompilerFamily::Msvc
    ) {
        return false;
    }
    args.iter()
        .filter(|arg| {
            !(arg.starts_with('-') || family == CompilerFamily::Msvc && arg.starts_with('/'))
        })
        .filter_map(|arg| {
            let path = Path::new(arg);
            let extension = path.extension()?.to_str()?.to_ascii_lowercase();
            matches!(
                extension.as_str(),
                "c" | "cc" | "cpp" | "cxx" | "c++" | "m" | "mm"
            )
            .then_some(path)
        })
        .any(|path| {
            let source = if path.is_absolute() {
                crate::core::NormalizedPath::new(path)
            } else {
                crate::core::NormalizedPath::new(cwd).join(path)
            };
            requires_exclusive_access(family, args, &source)
        })
}

pub(super) fn requires_exclusive_access_for_misses<'a>(
    family: CompilerFamily,
    args: &[String],
    sources: impl IntoIterator<Item = Option<&'a Path>>,
) -> bool {
    sources
        .into_iter()
        .flatten()
        .any(|source| requires_exclusive_access(family, args, source))
}

/// Combine zccache's built-in predicate with an opt-in embedded-host policy.
///
/// Classify cache misses and take the resource gate before either capacity pool.
pub(super) async fn acquire_resource_admission(
    state: &SharedState,
    family: CompilerFamily,
    args: &[String],
    source: Option<&Path>,
    built_in: bool,
    client_env: Option<&[(String, String)]>,
) -> Result<ResourceAdmission, HostAdmissionError> {
    let mut request = HostCompilerRequest::new(family, args, source).with_environment(client_env);
    let exclusive = combines_exclusive_admission(
        built_in,
        state.host_admission_classifier.as_deref(),
        request,
    )?;
    request.exclusive = exclusive;
    let resource = state.compile_resource_gate.acquire(exclusive).await;
    let host = match state.host_admission_classifier.as_deref() {
        Some(classifier) => classifier.acquire(request).await?,
        None => HostAdmissionPermit::default(),
    };
    Ok(ResourceAdmission {
        exclusive_requested: exclusive,
        host,
        resource,
    })
}

fn combines_exclusive_admission(
    built_in: bool,
    classifier: Option<&dyn HostAdmissionClassifier>,
    request: HostCompilerRequest<'_>,
) -> Result<bool, HostAdmissionError> {
    let host = classifier
        .map(|classifier| classifier.requires_exclusive(&request))
        .transpose()?
        .unwrap_or(false);
    Ok(built_in || host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_policy_reads_request_environment_without_logging_values() {
        let env = [
            ("SOLDR_QUEUE".to_string(), "compile".to_string()),
            ("SOLDR_QUEUE".to_string(), "lint".to_string()),
        ];
        let request =
            HostCompilerRequest::new(CompilerFamily::Rustc, &[], None).with_environment(Some(&env));
        assert_eq!(request.env_value("SOLDR_QUEUE"), Some("lint"));
        assert_eq!(request.env_value("UNSET"), None);
        assert!(!format!("{request:?}").contains("SOLDR_QUEUE"));
    }

    #[test]
    fn the_published_zccache_crate_is_a_rust_amalgamation() {
        assert!(requires_exclusive_access(
            CompilerFamily::Rustc,
            &[
                "--crate-name".into(),
                "zccache".into(),
                "--crate-type=lib".into(),
            ],
            Path::new("/registry/zccache/src/lib.rs"),
        ));
    }

    #[test]
    fn the_large_vendored_zccache_engine_crates_are_rust_amalgamations() {
        for crate_name in ["zccache_cli_core", "zccache_daemon_core"] {
            assert!(requires_exclusive_access(
                CompilerFamily::Rustc,
                &[
                    format!("--crate-name={crate_name}"),
                    "--crate-type=lib".into(),
                ],
                Path::new("/vendor/zccache/src/lib.rs"),
            ));
        }
    }

    #[test]
    fn a_known_rust_binary_remains_shared_for_nested_linker_calls() {
        assert!(!requires_exclusive_access(
            CompilerFamily::Rustc,
            &["--crate-name=zccache".into(), "--crate-type=bin".into(),],
            Path::new("/registry/zccache/src/main.rs"),
        ));
    }

    #[test]
    fn a_known_rust_test_harness_remains_shared_for_nested_linker_calls() {
        assert!(!requires_exclusive_access(
            CompilerFamily::Rustc,
            &[
                "--crate-name=zccache".into(),
                "--crate-type=lib".into(),
                "--test".into(),
            ],
            Path::new("/registry/zccache/src/lib.rs"),
        ));
    }

    #[test]
    fn explicit_rlib_forms_are_exclusive() {
        for crate_type_args in [
            vec!["--crate-type=rlib".into()],
            vec!["--crate-type".into(), "rlib".into()],
            vec!["--crate-type=lib,rlib".into()],
        ] {
            let mut args = vec!["--crate-name=zccache".into()];
            args.extend(crate_type_args);
            assert!(requires_exclusive_access(
                CompilerFamily::Rustc,
                &args,
                Path::new("/registry/zccache/src/lib.rs"),
            ));
        }
    }

    #[test]
    fn any_linking_crate_type_keeps_a_mixed_invocation_shared() {
        for crate_types in ["lib,bin", "bin,lib", "lib,cdylib", "cdylib,lib"] {
            assert!(!requires_exclusive_access(
                CompilerFamily::Rustc,
                &[
                    "--crate-name=zccache".into(),
                    format!("--crate-type={crate_types}"),
                ],
                Path::new("/registry/zccache/src/lib.rs"),
            ));
        }
    }

    #[test]
    fn an_ordinary_rust_crate_remains_shared() {
        assert!(!requires_exclusive_access(
            CompilerFamily::Rustc,
            &["--crate-name=serde".into()],
            Path::new("/registry/serde/src/lib.rs"),
        ));
    }

    #[test]
    fn metadata_only_rust_amalgamations_remain_shared() {
        let src = Path::new("/vendor/zccache/src/lib.rs");
        for emit in [
            vec!["--emit=metadata"],
            vec!["--emit=dep-info,metadata"],
            vec!["--emit", "dep-info=/t/x.d,metadata=/t/x.rmeta"],
            vec!["--emit=dep-info", "--emit=metadata"],
        ] {
            let mut args = vec![
                "--crate-name=zccache_daemon_core".into(),
                "--crate-type=lib".into(),
            ];
            args.extend(emit.iter().map(|s| (*s).into()));
            assert!(
                !requires_exclusive_access(CompilerFamily::Rustc, &args, src),
                "{emit:?}"
            );
        }
        for emit in ["--emit=dep-info,metadata,link", "--emit=metadata,obj"] {
            let args = [
                "--crate-name=zccache_daemon_core".into(),
                "--crate-type=lib".into(),
                emit.into(),
            ];
            assert!(
                requires_exclusive_access(CompilerFamily::Rustc, &args, src),
                "{emit}"
            );
        }
    }

    struct KernalApiPolicy;

    impl HostAdmissionClassifier for KernalApiPolicy {
        fn requires_exclusive(
            &self,
            request: &HostCompilerRequest<'_>,
        ) -> Result<bool, HostAdmissionError> {
            Ok(request.family() == CompilerFamily::Rustc
                && rust_crate_name(request.args()) == Some("kernal_api"))
        }
    }

    struct FailingPolicy;

    impl HostAdmissionClassifier for FailingPolicy {
        fn requires_exclusive(
            &self,
            _request: &HostCompilerRequest<'_>,
        ) -> Result<bool, HostAdmissionError> {
            Err(HostAdmissionError::new("host policy unavailable"))
        }
    }

    #[test]
    fn host_only_rust_crate_can_request_exclusive_admission() {
        let args = [
            "--crate-name=kernal_api".to_string(),
            "--crate-type=lib".to_string(),
        ];
        let request =
            HostCompilerRequest::new(CompilerFamily::Rustc, &args, Some(Path::new("src/lib.rs")));
        assert!(!requires_exclusive_access(
            CompilerFamily::Rustc,
            request.args(),
            Path::new("src/lib.rs"),
        ));
        assert!(
            combines_exclusive_admission(false, Some(&KernalApiPolicy), request)
                .expect("host policy result")
        );
    }

    #[test]
    fn absent_host_policy_preserves_builtin_admission() {
        let args = ["--crate-name=ordinary".to_string()];
        let request = HostCompilerRequest::new(CompilerFamily::Rustc, &args, None);
        assert!(!combines_exclusive_admission(false, None, request).expect("no host policy"));

        let request = HostCompilerRequest::new(CompilerFamily::Rustc, &args, None);
        assert!(combines_exclusive_admission(true, None, request).expect("no host policy"));
    }

    #[test]
    fn builtin_and_host_policies_are_or_combined() {
        let args = ["--crate-name=ordinary".to_string()];
        let request = HostCompilerRequest::new(CompilerFamily::Rustc, &args, None);
        assert!(
            combines_exclusive_admission(true, Some(&KernalApiPolicy), request)
                .expect("combined result")
        );
    }

    #[test]
    fn failing_host_policy_rejects_before_admission() {
        let args = ["--crate-name=ordinary".to_string()];
        let error = combines_exclusive_admission(
            false,
            Some(&FailingPolicy),
            HostCompilerRequest::new(CompilerFamily::Rustc, &args, None),
        )
        .expect_err("a host classification failure must reject before admission");
        assert_eq!(error.to_string(), "host policy unavailable");

        let error = combines_exclusive_admission(
            true,
            Some(&FailingPolicy),
            HostCompilerRequest::new(CompilerFamily::Rustc, &args, None),
        )
        .expect_err("a built-in exclusive unit must not hide a host-policy failure");
        assert_eq!(error.to_string(), "host policy unavailable");
    }

    #[test]
    fn an_oversized_private_c_unit_is_detected_by_shape() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("private-amalgamation.c");
        std::fs::write(&source, vec![b'x'; AMALGAMATION_BYTES as usize])
            .expect("write source fixture");

        assert!(requires_exclusive_access(
            CompilerFamily::Clang,
            &[],
            &source,
        ));
    }

    #[test]
    fn a_small_known_c_amalgamation_is_still_recognized() {
        assert!(requires_exclusive_access(
            CompilerFamily::Gcc,
            &[],
            Path::new("sqlite3.c"),
        ));
    }

    #[tokio::test]
    async fn exclusive_admission_drains_shared_work_and_blocks_new_readers() {
        use std::time::Duration;

        let gate = CompileResourceGate::default();
        let first_shared = gate.acquire(false).await;

        let writer_gate = gate.clone();
        let (writer_acquired_tx, mut writer_acquired_rx) = tokio::sync::oneshot::channel();
        let (release_writer_tx, release_writer_rx) = tokio::sync::oneshot::channel();
        let writer = tokio::spawn(async move {
            let _permit = writer_gate.acquire(true).await;
            let _ = writer_acquired_tx.send(());
            let _ = release_writer_rx.await;
        });
        tokio::task::yield_now().await;

        let later_reader_gate = gate.clone();
        let (reader_acquired_tx, mut reader_acquired_rx) = tokio::sync::oneshot::channel();
        let reader = tokio::spawn(async move {
            let _permit = later_reader_gate.acquire(false).await;
            let _ = reader_acquired_tx.send(());
        });

        assert!(writer_acquired_rx.try_recv().is_err());
        assert!(reader_acquired_rx.try_recv().is_err());
        drop(first_shared);

        tokio::time::timeout(Duration::from_secs(1), &mut writer_acquired_rx)
            .await
            .expect("writer should acquire after the active reader drains")
            .expect("writer task should report acquisition");
        assert!(
            reader_acquired_rx.try_recv().is_err(),
            "a queued writer must block later readers"
        );

        let _ = release_writer_tx.send(());
        tokio::time::timeout(Duration::from_secs(1), reader_acquired_rx)
            .await
            .expect("reader should resume after exclusive work")
            .expect("reader task should report acquisition");
        writer.await.expect("writer task");
        reader.await.expect("reader task");
    }

    #[tokio::test(start_paused = true)]
    async fn exclusive_admission_falls_back_while_a_shared_compile_is_still_running() {
        use std::time::Duration;

        let gate = CompileResourceGate::default();
        let running = gate.acquire(false).await;

        let fallback = tokio::time::timeout(Duration::from_secs(31), gate.acquire(true))
            .await
            .expect("exclusive admission should fall back within 30 seconds");
        assert!(matches!(fallback, CompileResourcePermit::Shared { .. }));

        drop((running, fallback));
        assert!(matches!(
            gate.acquire(true).await,
            CompileResourcePermit::Exclusive { .. }
        ));
    }

    #[tokio::test]
    async fn ordinary_units_can_hold_shared_admission_together() {
        use std::time::Duration;

        let gate = CompileResourceGate::default();
        let _first = gate.acquire(false).await;
        tokio::time::timeout(Duration::from_secs(1), gate.acquire(false))
            .await
            .expect("ordinary compiles must not serialize");
    }

    #[tokio::test]
    async fn compiler_slot_can_be_released_while_resource_admission_remains_live() {
        use std::time::Duration;

        let semaphore = Arc::new(kernal_api::async_engine::Semaphore::new(1));
        let queue = Arc::new(crate::daemon::server::compile_progress::CompileQueueGauge::default());
        let resource_gate = CompileResourceGate::default();
        let (compile, _) = crate::daemon::server::compile_progress::acquire_compile_gate(
            Some(&semaphore),
            &queue,
            std::time::Duration::from_secs(10),
        )
        .await
        .expect("compile gate admission");
        struct DropProbe(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let host_live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let admission = CompilerAdmission {
            _compile: compile,
            admission: ResourceAdmission {
                exclusive_requested: false,
                host: HostAdmissionPermit::new(DropProbe(Arc::clone(&host_live))),
                resource: resource_gate.acquire(false).await,
            },
        };

        assert_eq!(semaphore.available_permits(), 0);
        assert!(host_live.load(std::sync::atomic::Ordering::SeqCst));
        let resource = admission.release_compiler_slot();
        assert!(
            !host_live.load(std::sync::atomic::Ordering::SeqCst),
            "host lease must drop at compiler exit"
        );
        assert_eq!(
            semaphore.available_permits(),
            1,
            "post-compiler work must not consume a compiler-capacity slot"
        );

        let exclusive_gate = resource_gate.clone();
        let mut exclusive = tokio::spawn(async move { exclusive_gate.acquire(true).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut exclusive)
                .await
                .is_err(),
            "exclusive compiler must wait for shared post-compiler work"
        );

        drop(resource);
        tokio::time::timeout(Duration::from_secs(1), exclusive)
            .await
            .expect("exclusive compiler should acquire after post-processing")
            .expect("exclusive task");
    }

    #[test]
    fn direct_rust_and_c_invocations_use_the_same_classifier() {
        assert!(requires_exclusive_access_from_args(
            CompilerFamily::Rustc,
            &[
                "--crate-name=zccache".into(),
                "--crate-type=lib".into(),
                "src/lib.rs".into(),
            ],
            Path::new("."),
        ));
        assert!(requires_exclusive_access_from_args(
            CompilerFamily::Clang,
            &["-c".into(), "sqlite3.c".into()],
            Path::new("."),
        ));
    }

    #[test]
    fn cached_amalgamation_does_not_make_an_ordinary_multi_source_miss_exclusive() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sqlite = temp.path().join("sqlite3.c");
        let ordinary = temp.path().join("ordinary.c");
        std::fs::write(&sqlite, "/* cached */").expect("write sqlite fixture");
        std::fs::write(&ordinary, "int ordinary(void) { return 0; }")
            .expect("write ordinary fixture");

        let args = vec!["-c".to_string()];
        assert!(!requires_exclusive_access_for_misses(
            CompilerFamily::Gcc,
            &args,
            [None, Some(ordinary.as_path())],
        ));
        assert!(requires_exclusive_access_for_misses(
            CompilerFamily::Gcc,
            &args,
            [Some(sqlite.as_path()), Some(ordinary.as_path())],
        ));
    }

    #[test]
    fn cache_hit_branches_precede_compiler_admission() {
        let pipeline = include_str!("handle_compile/pipeline/request.rs");
        let compile_miss = pipeline
            .find("run_compile_exec(CompileExecRequest")
            .expect("pipeline must dispatch real cache misses");
        for hit in [
            "try_request_cache_hit(",
            "try_fast_hit(",
            "try_depgraph_cached_hit(",
        ] {
            let last_hit = pipeline
                .rfind(hit)
                .unwrap_or_else(|| panic!("pipeline must retain its {hit} branch"));
            assert!(
                last_hit < compile_miss,
                "{hit} must return before compiler admission is reachable"
            );
        }
    }

    #[test]
    fn every_compile_spawn_surface_combines_host_policy_before_shared_admission() {
        for (name, source) in [
            (
                "single cache miss",
                include_str!("handle_compile/pipeline/compile_exec.rs"),
            ),
            (
                "direct fallback",
                include_str!("handle_compile_ephemeral.rs"),
            ),
            (
                "legacy multi-source",
                include_str!("handle_compile_multi.rs"),
            ),
            (
                "staged multi-source",
                include_str!("handle_compile_multi_staged.rs"),
            ),
        ] {
            assert!(
                source.contains("acquire_resource_admission("),
                "{name} compiler path bypasses the host policy"
            );
            assert!(
                source.contains("acquire_compiler_admission("),
                "{name} compiler path bypasses shared admission"
            );
            assert!(
                source.contains("release_compiler_slot()"),
                "{name} compiler path does not split compiler capacity from post-compiler resource ownership"
            );
        }
    }

    struct CapacityPolicy(Arc<kernal_api::async_engine::Semaphore>);

    impl HostAdmissionClassifier for CapacityPolicy {
        fn requires_exclusive(
            &self,
            _request: &HostCompilerRequest<'_>,
        ) -> Result<bool, HostAdmissionError> {
            Ok(false)
        }

        fn acquire<'a>(
            &'a self,
            _request: HostCompilerRequest<'a>,
        ) -> Pin<
            Box<dyn Future<Output = Result<HostAdmissionPermit, HostAdmissionError>> + Send + 'a>,
        > {
            Box::pin(async {
                self.0
                    .acquire_within(Duration::from_secs(2))
                    .await
                    .map(HostAdmissionPermit::new)
                    .map_err(|error| HostAdmissionError::new(error.to_string()))
            })
        }
    }

    #[tokio::test]
    async fn resource_waiters_leave_compiler_capacity_available() {
        use std::future::poll_fn;
        use std::task::Poll;

        const CAPACITY: usize = 4;
        let root = tempfile::tempdir().unwrap();
        let endpoint = crate::ipc::unique_test_endpoint();
        let identity = crate::ipc::current_backend_identity(&endpoint).unwrap();
        let (mut state, _index_writer_rx) = super::super::lifecycle::new_shared_state(
            &endpoint,
            &root.path().join("cache").into(),
            None,
            identity,
            None,
            None,
        )
        .unwrap();
        let slots = Arc::new(kernal_api::async_engine::Semaphore::new(CAPACITY));
        let host_slots = Arc::new(kernal_api::async_engine::Semaphore::new(CAPACITY));
        let config = Arc::get_mut(&mut state).unwrap();
        config.compile_concurrency = Some(Arc::clone(&slots));
        config.host_admission_classifier = Some(Arc::new(CapacityPolicy(Arc::clone(&host_slots))));

        tokio::time::timeout(Duration::from_secs(10), async {
            for _ in 0..16 {
                let exclusive = state.compile_resource_gate.acquire(true).await;
                let mut waiters: Vec<_> = (0..CAPACITY)
                    .map(|_| {
                        Box::pin(async {
                            let resource = acquire_resource_admission(
                                &state,
                                CompilerFamily::Rustc,
                                &[],
                                None,
                                false,
                                None,
                            )
                            .await
                            .unwrap();
                            acquire_compiler_admission(&state, resource)
                                .await
                                .unwrap()
                                .0
                        })
                    })
                    .collect();
                poll_fn(|cx| {
                    for waiter in &mut waiters {
                        assert!(waiter.as_mut().poll(cx).is_pending());
                    }
                    Poll::Ready(())
                })
                .await;
                assert_eq!(slots.available_permits(), CAPACITY);
                assert_eq!(host_slots.available_permits(), CAPACITY);
                drop(exclusive);

                let mut concurrent = Vec::new();
                for waiter in waiters {
                    concurrent.push(waiter.await);
                }
                assert_eq!(slots.available_permits(), 0);
                assert_eq!(host_slots.available_permits(), 0);
                drop(concurrent);
                assert_eq!(slots.available_permits(), CAPACITY);
                assert_eq!(host_slots.available_permits(), CAPACITY);
            }
        })
        .await
        .expect("mixed admission should finish within the test budget");
    }
}

//! Public embedded host-admission policy contract tests (zccache#1539).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::*;
use tempfile::TempDir;

type Workload = (Option<u16>, String);

struct CountingHostPolicy {
    calls: Arc<AtomicUsize>,
    acquires: Arc<AtomicUsize>,
    workloads: tokio::sync::mpsc::Sender<Workload>,
}

impl HostAdmissionClassifier for CountingHostPolicy {
    fn requires_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
    ) -> std::result::Result<bool, HostAdmissionError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let source = request
            .args()
            .iter()
            .find(|arg| arg.ends_with(".c"))
            .expect("source argument");
        self.workloads
            .try_send((request.workload(), source.clone()))
            .expect("one observation per miss");
        Ok(false)
    }

    fn acquire<'a>(
        &'a self,
        _request: HostCompilerRequest<'a>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<HostAdmissionPermit, HostAdmissionError>,
                > + Send
                + 'a,
        >,
    > {
        self.acquires.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(HostAdmissionPermit::default()) })
    }
}

async fn start_service_with_policy(
    temp: &TempDir,
    calls: Arc<AtomicUsize>,
    acquires: Arc<AtomicUsize>,
    workloads: tokio::sync::mpsc::Sender<Workload>,
) -> ZccacheService {
    let mut audit = AuditConfig::default();
    audit.mode = crate::audit::AuditMode::Off;
    ZccacheService::start_with_options_and_host_admission_classifier(
        ZccacheConfig {
            host: HostIdentity {
                product: "host-admission-policy-test".into(),
                instance_id: uuid::Uuid::new_v4().to_string(),
                workspace_id: "host-admission-policy-workspace".into(),
            },
            cache_root: temp.path().join("cache").into(),
            audit,
            limits: ServiceLimits::default(),
            runtime: RuntimeHooks::default(),
            cancellation: None,
        },
        ZccacheStartOptions::default(),
        Arc::new(CountingHostPolicy {
            calls,
            acquires,
            workloads,
        }),
    )
    .await
    .expect("service start")
}

#[tokio::test]
async fn host_policy_runs_for_a_miss_but_not_its_cache_hit() {
    let Some(compiler) = crate::test_support::find_clang() else {
        return;
    };
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("unit.c");
    let output = temp.path().join("unit.o");
    std::fs::write(&source, "int admission_policy_unit(void) { return 1; }\n")
        .expect("source fixture");
    let calls = Arc::new(AtomicUsize::new(0));
    let acquires = Arc::new(AtomicUsize::new(0));
    let (workloads, mut observed) = tokio::sync::mpsc::channel(2);
    let service =
        start_service_with_policy(&temp, Arc::clone(&calls), Arc::clone(&acquires), workloads)
            .await;
    let request = CompileRequest {
        audit: AuditContext::new(
            crate::audit::AuditId::new("host-policy-run").expect("id"),
            crate::audit::AuditId::new("host-policy-trace").expect("id"),
        ),
        compiler,
        args: vec![
            "-c".into(),
            source.to_string_lossy().into_owned(),
            "-o".into(),
            output.to_string_lossy().into_owned(),
        ],
        cwd: temp.path().into(),
        env: Vec::new(),
        stdin: Vec::new(),
    };

    let second_source = temp.path().join("second.c");
    let second_output = temp.path().join("second.o");
    std::fs::write(
        &second_source,
        "int second_admission_unit(void) { return 2; }\n",
    )
    .expect("second source fixture");
    let mut second = request.clone();
    second.args[1] = second_source.to_string_lossy().into_owned();
    second.args[3] = second_output.to_string_lossy().into_owned();

    let (first_miss, second_miss) = tokio::join!(
        service.compile_with_options(request.clone(), CompileOptions::new().with_workload(17)),
        service.compile_with_options(second, CompileOptions::new().with_workload(28)),
    );
    assert!(!first_miss.expect("first miss").response.cached);
    assert!(!second_miss.expect("second miss").response.cached);
    let mut observed = [observed.try_recv().unwrap(), observed.try_recv().unwrap()];
    observed.sort_unstable();
    assert_eq!(
        observed,
        [
            (Some(17), source.to_string_lossy().into_owned()),
            (Some(28), second_source.to_string_lossy().into_owned()),
        ],
    );
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "each miss invokes policy once"
    );
    assert_eq!(
        acquires.load(Ordering::Relaxed),
        2,
        "each miss acquires once"
    );

    std::fs::remove_file(&output).expect("remove cold output");
    let hit = service
        .compile_with_options(request, CompileOptions::new().with_workload(39))
        .await
        .expect("cache hit")
        .response;
    assert!(hit.cached, "second compile must replay the cached output");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "cache hit must bypass the host policy and compiler admission"
    );
    assert_eq!(
        acquires.load(Ordering::Relaxed),
        2,
        "cache hit must bypass host lease acquisition"
    );
    service
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("shutdown");
}

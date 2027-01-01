//! Typed environment-variable keys (forge-ci/zccache#2401, forge-ci/ci.yml#647).
//!
//! Every environment variable zccache reads, writes, or sets for a child is a
//! variant here. Raw `std::env::var*` / `set_var` / `Command::env("..")` calls
//! with string names are counted by `ci/env_access_ratchet.py`, which may only
//! shrink; this module is the adapter that ratchet exempts.

use std::ffi::{OsStr, OsString};

macro_rules! env_keys {
    ($($symbol:ident = $name:literal,)*) => {
        /// A registered environment variable.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum EnvKey {
            $(
                #[doc = concat!("`", $name, "`")]
                $symbol,
            )*
        }

        impl EnvKey {
            /// Every registered key.
            pub const ALL: &'static [EnvKey] = &[$(EnvKey::$symbol,)*];

            /// The exact environment-variable name.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(EnvKey::$symbol => $name,)*
                }
            }
        }
    };
}

env_keys! {
    ActionsCacheUrl = "ACTIONS_CACHE_URL",
    ActionsRuntimeToken = "ACTIONS_RUNTIME_TOKEN",
    Buildkite = "BUILDKITE",
    Cargo = "CARGO",
    CargoBuildRustcWrapper = "CARGO_BUILD_RUSTC_WRAPPER",
    CargoCfgTargetEnv = "CARGO_CFG_TARGET_ENV",
    CargoEncodedRustflags = "CARGO_ENCODED_RUSTFLAGS",
    CargoFeaturePython = "CARGO_FEATURE_PYTHON",
    CargoHome = "CARGO_HOME",
    CargoManifestDir = "CARGO_MANIFEST_DIR",
    CargoRegistryToken = "CARGO_REGISTRY_TOKEN",
    CargoNetOffline = "CARGO_NET_OFFLINE",
    CargoProfileDevDebug = "CARGO_PROFILE_DEV_DEBUG",
    CargoTargetDir = "CARGO_TARGET_DIR",
    CargoTermColor = "CARGO_TERM_COLOR",
    Cc = "CC",
    Ci = "CI",
    Circleci = "CIRCLECI",
    Computername = "COMPUTERNAME",
    Cxx = "CXX",
    DylintDriverPath = "DYLINT_DRIVER_PATH",
    DylintLibs = "DYLINT_LIBS",
    EmbeddedLanguage = "EMBEDDED_LANGUAGE",
    GhToken = "GH_TOKEN",
    ForgeNodeCacheJobStatus = "FORGE_NODE_CACHE_JOB_STATUS",
    GithubActions = "GITHUB_ACTIONS",
    GithubEventName = "GITHUB_EVENT_NAME",
    GithubOutput = "GITHUB_OUTPUT",
    GithubRefName = "GITHUB_REF_NAME",
    GithubRefType = "GITHUB_REF_TYPE",
    GithubRepository = "GITHUB_REPOSITORY",
    GithubRunAttempt = "GITHUB_RUN_ATTEMPT",
    GithubRunId = "GITHUB_RUN_ID",
    GithubSha = "GITHUB_SHA",
    GithubToken = "GITHUB_TOKEN",
    GithubWorkspace = "GITHUB_WORKSPACE",
    GithubStepSummary = "GITHUB_STEP_SUMMARY",
    GitlabCi = "GITLAB_CI",
    Home = "HOME",
    Hostname = "HOSTNAME",
    Include = "INCLUDE",
    InSoldrPid = "IN_SOLDR_PID",
    InSoldrRole = "IN_SOLDR_ROLE",
    JenkinsUrl = "JENKINS_URL",
    KernalApiCrashSpoolDir = "KERNAL_API_CRASH_SPOOL_DIR",
    KernalApiNoCrashHandler = "KERNAL_API_NO_CRASH_HANDLER",
    LdLibraryPath = "LD_LIBRARY_PATH",
    Lib = "LIB",
    LibclangPath = "LIBCLANG_PATH",
    Meson = "MESON",
    Ninja = "NINJA",
    NixLdLibraryPath = "NIX_LD_LIBRARY_PATH",
    NoColor = "NO_COLOR",
    OutDir = "OUT_DIR",
    Localappdata = "LOCALAPPDATA",
    NoFileWatching = "NO_FILE_WATCHING",
    Path = "PATH",
    PerfGuardRuntimeRootsFile = "PERF_GUARD_RUNTIME_ROOTS_FILE",
    PersistBenchFiles = "PERSIST_BENCH_FILES",
    PersistBenchJson = "PERSIST_BENCH_JSON",
    PersistBenchPayloadsPerJob = "PERSIST_BENCH_PAYLOADS_PER_JOB",
    PersistBenchTotalMb = "PERSIST_BENCH_TOTAL_MB",
    PersistBenchTrials = "PERSIST_BENCH_TRIALS",
    Protoc = "PROTOC",
    PsModulePath = "PSModulePath",
    RawTag = "RAW_TAG",
    RunnerName = "RUNNER_NAME",
    RunnerOs = "RUNNER_OS",
    RunningProcessDisable = "RUNNING_PROCESS_DISABLE",
    RunningProcessFakeBackend = "RUNNING_PROCESS_FAKE_BACKEND",
    RunningProcessOriginator = "RUNNING_PROCESS_ORIGINATOR",
    Rustc = "RUSTC",
    RustcBootstrap = "RUSTC_BOOTSTRAP",
    RustcWorkspaceWrapper = "RUSTC_WORKSPACE_WRAPPER",
    RustcWrapper = "RUSTC_WRAPPER",
    Rustdocflags = "RUSTDOCFLAGS",
    Rustflags = "RUSTFLAGS",
    RustupHome = "RUSTUP_HOME",
    RustupToolchain = "RUSTUP_TOOLCHAIN",
    RustBacktrace = "RUST_BACKTRACE",
    SccacheDir = "SCCACHE_DIR",
    SccacheServerPort = "SCCACHE_SERVER_PORT",
    SccacheServerUds = "SCCACHE_SERVER_UDS",
    Shell = "SHELL",
    SoldrAllowUnpinned = "SOLDR_ALLOW_UNPINNED",
    SoldrCacheDir = "SOLDR_CACHE_DIR",
    SoldrCacheEnabled = "SOLDR_CACHE_ENABLED",
    SoldrDylintToolchain = "SOLDR_DYLINT_TOOLCHAIN",
    SoldrLintNoCache = "SOLDR_LINT_NO_CACHE",
    SoldrLintParallelism = "SOLDR_LINT_PARALLELISM",
    SoldrLockWatchdog = "SOLDR_LOCK_WATCHDOG",
    SoldrPorcelain = "SOLDR_PORCELAIN",
    SoldrRemoteGateHost = "SOLDR_REMOTE_GATE_HOST",
    SoldrRemoteGateRef = "SOLDR_REMOTE_GATE_REF",
    SoldrRustcWrapper = "SOLDR_RUSTC_WRAPPER",
    SoldrSkipCargoRegistrySave = "SOLDR_SKIP_CARGO_REGISTRY_SAVE",
    SoldrTargetCacheTarThreads = "SOLDR_TARGET_CACHE_TAR_THREADS",
    SoldrZccacheMode = "SOLDR_ZCCACHE_MODE",
    SoldrVerdicts = "SOLDR_VERDICTS",
    SystemRoot = "SystemRoot",
    Target = "TARGET",
    TeamcityVersion = "TEAMCITY_VERSION",
    TfBuild = "TF_BUILD",
    TokioConsoleBind = "TOKIO_CONSOLE_BIND",
    User = "USER",
    Username = "USERNAME",
    Userprofile = "USERPROFILE",
    VirtualEnv = "VIRTUAL_ENV",
    XdgRuntimeDir = "XDG_RUNTIME_DIR",
    Zccache = "ZCCACHE_",
    ZccacheAzureSigningToken = "ZCCACHE_AZURE_SIGNING_TOKEN",
    XdgCacheHome = "XDG_CACHE_HOME",
    ZccacheAutoInstallSymbols = "ZCCACHE_AUTO_INSTALL_SYMBOLS",
    ZccacheBenchmarkPagesUrl = "ZCCACHE_BENCHMARK_PAGES_URL",
    ZccacheBenchmarkRawBaseUrl = "ZCCACHE_BENCHMARK_RAW_BASE_URL",
    ZccacheBenchRealExts = "ZCCACHE_BENCH_REAL_EXTS",
    ZccacheBenchRoot = "ZCCACHE_BENCH_ROOT",
    ZccacheBurstN = "ZCCACHE_BURST_N",
    ZccacheBusyFixturePidFile = "ZCCACHE_BUSY_FIXTURE_PID_FILE",
    ZccacheCacheDir = "ZCCACHE_CACHE_DIR",
    ZccacheCacheSizeBytes = "ZCCACHE_CACHE_SIZE_BYTES",
    ZccacheCacheSizePercent = "ZCCACHE_CACHE_SIZE_PERCENT",
    ZccacheCacheTestBins = "ZCCACHE_CACHE_TEST_BINS",
    ZccacheCiBin = "ZCCACHE_CI_BIN",
    ZccacheCiTimeoutSecs = "ZCCACHE_CI_TIMEOUT_SECS",
    ZccacheClientPid = "ZCCACHE_CLIENT_PID",
    ZccacheColocate = "ZCCACHE_COLOCATE",
    ZccacheCompilePriority = "ZCCACHE_COMPILE_PRIORITY",
    ZccacheCompilePriorityLink = "ZCCACHE_COMPILE_PRIORITY_LINK",
    ZccacheCompileProgressIntervalMs = "ZCCACHE_COMPILE_PROGRESS_INTERVAL_MS",
    ZccacheCowReadonly = "ZCCACHE_COW_READONLY",
    ZccacheDaemonNamespace = "ZCCACHE_DAEMON_NAMESPACE",
    ZccacheDaemonPid = "ZCCACHE_DAEMON_PID",
    ZccacheDaemonProfile = "ZCCACHE_DAEMON_PROFILE",
    ZccacheDaemonStateDir = "ZCCACHE_DAEMON_STATE_DIR",
    ZccacheDaemonWire = "ZCCACHE_DAEMON_WIRE",
    ZccacheDiagCwd = "ZCCACHE_DIAG_CWD",
    ZccacheDisable = "ZCCACHE_DISABLE",
    ZccacheDisableLinkRetry = "ZCCACHE_DISABLE_LINK_RETRY",
    ZccacheDisableMtimeFloor = "ZCCACHE_DISABLE_MTIME_FLOOR",
    ZccacheDownloadEndpoint = "ZCCACHE_DOWNLOAD_ENDPOINT",
    ZccacheDurability = "ZCCACHE_DURABILITY",
    ZccacheDylintExplain = "ZCCACHE_DYLINT_EXPLAIN",
    ZccacheDylintExplainTrace = "ZCCACHE_DYLINT_EXPLAIN_TRACE",
    ZccacheDylintCacheInputHash = "ZCCACHE_DYLINT_CACHE_INPUT_HASH",
    ZccacheEmbeddedShutdownDeadlineSecs = "ZCCACHE_EMBEDDED_SHUTDOWN_DEADLINE_SECS",
    ZccacheEndpoint = "ZCCACHE_ENDPOINT",
    ZccacheEphemeralLog = "ZCCACHE_EPHEMERAL_LOG",
    ZccacheExecCoalesceWaitMs = "ZCCACHE_EXEC_COALESCE_WAIT_MS",
    ZccacheFast = "ZCCACHE_FAST",
    ZccacheHashWorkers = "ZCCACHE_HASH_WORKERS",
    ZccacheHitTrace = "ZCCACHE_HIT_TRACE",
    ZccacheIndexReconcileBudgetMs = "ZCCACHE_INDEX_RECONCILE_BUDGET_MS",
    ZccacheInnerTrace = "ZCCACHE_INNER_TRACE",
    ZccacheInstallBaseUrl = "ZCCACHE_INSTALL_BASE_URL",
    ZccacheInstallVersion = "ZCCACHE_INSTALL_VERSION",
    ZccacheIssue1478CompatibilityTest = "ZCCACHE_ISSUE_1478_COMPATIBILITY_TEST",
    ZccacheKvRetirementExitChild = "ZCCACHE_KV_RETIREMENT_EXIT_CHILD",
    ZccacheLegacyPathValidate = "ZCCACHE_LEGACY_PATH_VALIDATE",
    ZccacheLineage = "ZCCACHE_LINEAGE",
    ZccacheLintSkipExtra = "ZCCACHE_LINT_SKIP_EXTRA",
    ZccacheLockWatchdog = "ZCCACHE_LOCK_WATCHDOG",
    ZccacheLogFile = "ZCCACHE_LOG_FILE",
    ZccacheLogFileMaxBytes = "ZCCACHE_LOG_FILE_MAX_BYTES",
    ZccacheMaxEquivalentContexts = "ZCCACHE_MAX_EQUIVALENT_CONTEXTS",
    ZccacheMaxParallelCompiles = "ZCCACHE_MAX_PARALLEL_COMPILES",
    ZccacheMode = "ZCCACHE_MODE",
    ZccacheMtimeToleranceNs = "ZCCACHE_MTIME_TOLERANCE_NS",
    ZccacheNativeCrashCapture = "ZCCACHE_NATIVE_CRASH_CAPTURE",
    ZccacheNoModifyPath = "ZCCACHE_NO_MODIFY_PATH",
    ZccacheNoSpawn = "ZCCACHE_NO_SPAWN",
    ZccacheNoUnlock = "ZCCACHE_NO_UNLOCK",
    ZccacheOwnerDeathTestHelper = "ZCCACHE_OWNER_DEATH_TEST_HELPER",
    ZccacheOwnerDeathTestPidFile = "ZCCACHE_OWNER_DEATH_TEST_PID_FILE",
    ZccachePackArtifacts = "ZCCACHE_PACK_ARTIFACTS",
    ZccacheParentPid = "ZCCACHE_PARENT_PID",
    ZccachePathRemap = "ZCCACHE_PATH_REMAP",
    ZccachePchMtimeReplay = "ZCCACHE_PCH_MTIME_REPLAY",
    ZccachePchTestsRequired = "ZCCACHE_PCH_TESTS_REQUIRED",
    ZccachePipePoolSize = "ZCCACHE_PIPE_POOL_SIZE",
    ZccachePostExitDrainMs = "ZCCACHE_POST_EXIT_DRAIN_MS",
    ZccacheProbeBypass = "ZCCACHE_PROBE_BYPASS",
    ZccacheProfileCcMiss = "ZCCACHE_PROFILE_CC_MISS",
    ZccacheProfileRustMiss = "ZCCACHE_PROFILE_RUST_MISS",
    ZccacheQuiet = "ZCCACHE_QUIET",
    ZccacheRecoveryBudgetMs = "ZCCACHE_RECOVERY_BUDGET_MS",
    ZccacheRequireChecksum = "ZCCACHE_REQUIRE_CHECKSUM",
    ZccacheRequireFsMatrix = "ZCCACHE_REQUIRE_FS_MATRIX",
    ZccacheRequireLargeCow = "ZCCACHE_REQUIRE_LARGE_COW",
    ZccacheReflinkE2eRoot = "ZCCACHE_REFLINK_E2E_ROOT",
    ZccacheReflinkE2eOtherRoot = "ZCCACHE_REFLINK_E2E_OTHER_ROOT",
    ZccacheRequireReflinkE2e = "ZCCACHE_REQUIRE_REFLINK_E2E",
    ZccacheRequireRefs = "ZCCACHE_REQUIRE_REFS",
    ZccacheRetirementExitChild = "ZCCACHE_RETIREMENT_EXIT_CHILD",
    ZccacheRustcProbeTimeoutMs = "ZCCACHE_RUSTC_PROBE_TIMEOUT_MS",
    ZccacheRustPlanRestoreVerifyBlake3 = "ZCCACHE_RUST_PLAN_RESTORE_VERIFY_BLAKE3",
    ZccacheRustPlanTarThreads = "ZCCACHE_RUST_PLAN_TAR_THREADS",
    ZccacheScanCorpusDir = "ZCCACHE_SCAN_CORPUS_DIR",
    ZccacheScanSystemHeaders = "ZCCACHE_SCAN_SYSTEM_HEADERS",
    ZccacheScope = "ZCCACHE_SCOPE",
    ZccacheSessionId = "ZCCACHE_SESSION_ID",
    ZccacheSharedDir = "ZCCACHE_SHARED_DIR",
    ZccacheSpawnStormBudgetSecs = "ZCCACHE_SPAWN_STORM_BUDGET_SECS",
    ZccacheSpawnStormN = "ZCCACHE_SPAWN_STORM_N",
    ZccacheSpawnWatchdogTestCase = "ZCCACHE_SPAWN_WATCHDOG_TEST_CASE",
    ZccacheStagedArtifacts = "ZCCACHE_STAGED_ARTIFACTS",
    ZccacheStagedReflinkDir = "ZCCACHE_STAGED_REFLINK_DIR",
    ZccacheStagingDir = "ZCCACHE_STAGING_DIR",
    ZccacheStallWindowMs = "ZCCACHE_STALL_WINDOW_MS",
    ZccacheStatusProbeTimeoutSecs = "ZCCACHE_STATUS_PROBE_TIMEOUT_SECS",
    ZccacheStopTimeoutSecs = "ZCCACHE_STOP_TIMEOUT_SECS",
    ZccacheStoreWorkers = "ZCCACHE_STORE_WORKERS",
    ZccacheStreamCaptureLimitBytes = "ZCCACHE_STREAM_CAPTURE_LIMIT_BYTES",
    ZccacheStrictPaths = "ZCCACHE_STRICT_PATHS",
    ZccacheSummaryVerbose = "ZCCACHE_SUMMARY_VERBOSE",
    ZccacheTest1976HoldPid = "ZCCACHE_TEST_1976_HOLD_PID",
    ZccacheTest2090HoldPid = "ZCCACHE_TEST_2090_HOLD_PID",
    ZccacheTestCargoRegistryEnvRestore = "ZCCACHE_TEST_CARGO_REGISTRY_ENV_RESTORE",
    ZccacheTestChildPidFile = "ZCCACHE_TEST_CHILD_PID_FILE",
    ZccacheTestChildRole = "ZCCACHE_TEST_CHILD_ROLE",
    ZccacheTestEntryWriter = "ZCCACHE_TEST_ENTRY_WRITER",
    ZccacheTestGenericLiveness = "ZCCACHE_TEST_GENERIC_LIVENESS",
    ZccacheTestGenericLivenessPid = "ZCCACHE_TEST_GENERIC_LIVENESS_PID",
    ZccacheTestIncrementalCrashRequest = "ZCCACHE_TEST_INCREMENTAL_CRASH_REQUEST",
    ZccacheTestPlantDir = "ZCCACHE_TEST_PLANT_DIR",
    ZccacheTestProbeChild = "ZCCACHE_TEST_PROBE_CHILD",
    ZccacheTestProbeReady = "ZCCACHE_TEST_PROBE_READY",
    ZccacheTestProbeRelease = "ZCCACHE_TEST_PROBE_RELEASE",
    ZccacheTestSymbolsNamespaceChild = "ZCCACHE_TEST_SYMBOLS_NAMESPACE_CHILD",
    ZccacheTokioConsoleOpen = "ZCCACHE_TOKIO_CONSOLE_OPEN",
    ZccacheWalFlushMs = "ZCCACHE_WAL_FLUSH_MS",
    ZccacheWalMaxPending = "ZCCACHE_WAL_MAX_PENDING",
    ZccacheWatchdogTestCase = "ZCCACHE_WATCHDOG_TEST_CASE",
    ZccacheWedgeProbeBudgetMs = "ZCCACHE_WEDGE_PROBE_BUDGET_MS",
    ZccacheWedgeRecvTimeoutSecs = "ZCCACHE_WEDGE_RECV_TIMEOUT_SECS",
    ZccacheWindowsPchGuard = "ZCCACHE_WINDOWS_PCH_GUARD",
    ZccacheWorktreeRoot = "ZCCACHE_WORKTREE_ROOT",
}

impl EnvKey {
    /// Look a key up by its exact name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|key| key.name() == name)
    }

    /// True when `os` equals this key's exact name.
    #[must_use]
    pub fn matches(self, os: &OsStr) -> bool {
        os == OsStr::new(self.name())
    }

    /// Read the raw OS value (`std::env::var_os`).
    #[must_use]
    pub fn get_os(self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    /// Read as UTF-8 with exactly `std::env::var`'s contract.
    pub fn var(self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }

    /// Set in the current process environment (`std::env::set_var`).
    pub fn set_var<V: AsRef<OsStr>>(self, value: V) {
        std::env::set_var(self.name(), value);
    }

    /// Remove from the current process environment (`std::env::remove_var`).
    pub fn remove_var(self) {
        std::env::remove_var(self.name());
    }
}

/// The whole process environment, read in one pass (ENV-002 snapshot access).
///
/// Whole-environment enumeration has no key to type: forwarding, filtering
/// or hashing the inherited environment goes through this snapshot instead
/// of a scattered `std::env::vars_os()`.
#[must_use]
pub fn snapshot_vars_os() -> std::env::VarsOs {
    std::env::vars_os()
}

/// [`snapshot_vars_os`] as UTF-8 pairs: like `std::env::vars()`, it panics
/// on a non-Unicode name or value.
#[must_use]
pub fn snapshot_vars() -> std::env::Vars {
    std::env::vars()
}

/// Messages name the variable exactly as a user would set it.
impl std::fmt::Display for EnvKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Child-process environment mutation through typed [`EnvKey`] symbols.
pub trait CommandEnvExt {
    /// Replace inherited variables with a closed set of registered values.
    fn replace_env<'a>(&mut self, values: impl IntoIterator<Item = (EnvKey, &'a str)>)
        -> &mut Self;
    /// Set a collection of registered overrides without clearing inherited values.
    fn env_keys<V: AsRef<OsStr>>(&mut self, entries: &[(EnvKey, V)]) -> &mut Self {
        for (key, value) in entries {
            self.env_key(*key, value);
        }
        self
    }
    /// `Command::env` with a typed key.
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self;
    /// `Command::env_remove` with a typed key.
    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self;
}

impl CommandEnvExt for std::process::Command {
    fn replace_env<'a>(
        &mut self,
        values: impl IntoIterator<Item = (EnvKey, &'a str)>,
    ) -> &mut Self {
        self.env_clear();
        for (key, value) in values {
            self.env_key(key, value);
        }
        self
    }

    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.name())
    }
}

/// Typed keys for the by-value `kernal_api::SpawnSpec` builder (re-exported
/// as `zccache_core::wait::CommandSpec`).
pub trait SpawnSpecEnvExt: Sized {
    /// `SpawnSpec::env` with a typed key.
    fn env_key<V: Into<std::ffi::OsString>>(self, key: EnvKey, value: V) -> Self;
}

#[cfg(test)]
mod tests {
    use super::{CommandEnvExt, EnvKey};

    const SNAPSHOT_TEST_VALUE: &str = "snapshot test";

    #[test]
    fn names_are_unique_and_round_trip() {
        let mut seen = std::collections::HashSet::new();
        for key in EnvKey::ALL {
            assert!(seen.insert(key.name()), "duplicate name {}", key.name());
            assert_eq!(EnvKey::from_name(key.name()), Some(*key));
        }
        assert_eq!(EnvKey::ZccacheCacheDir.name(), "ZCCACHE_CACHE_DIR");
    }

    #[test]
    fn snapshots_enumerate_the_same_environment_as_std() {
        // This module is also compiled into Dylint test binaries whose UI
        // tests change the process environment. Run only the probe in a child.
        let module = module_path!().split_once("::").expect("crate path").1;
        let probe = format!("{module}::snapshot_probe");
        let result = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", &probe, "--ignored", "--nocapture"])
            .env_key(EnvKey::Ci, SNAPSHOT_TEST_VALUE)
            .output()
            .expect("run snapshot probe");

        assert!(
            result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("snapshot probe passed"),
            "snapshot probe must run and pass"
        );
    }

    #[test]
    #[ignore = "run in isolation by the snapshot test"]
    fn snapshot_probe() {
        use std::collections::BTreeSet;
        use std::ffi::OsStr;
        if EnvKey::Ci.get_os().as_deref() != Some(OsStr::new(SNAPSHOT_TEST_VALUE)) {
            return;
        }
        let ours: BTreeSet<_> = super::snapshot_vars_os().collect();
        let std_view: BTreeSet<_> = std::env::vars_os().collect();
        assert!(ours.contains(&(EnvKey::Ci.name().into(), SNAPSHOT_TEST_VALUE.into())));
        assert!(
            ours == std_view,
            "snapshot must match the standard environment"
        );
        println!("snapshot probe passed");
    }

    #[test]
    fn display_prints_the_exact_variable_name() {
        assert_eq!(
            EnvKey::ZccacheMaxParallelCompiles.to_string(),
            "ZCCACHE_MAX_PARALLEL_COMPILES"
        );
        assert_eq!(format!("{}", EnvKey::Ci), "CI");
    }
}

# Workflow Decision Planners (`.github/scripts/`)

Pure standard-library Python Stage-1 typed JSON workflow planners (`GEN-043` / `GEN-043f` / `GEN-043g`).

Each planner script runs inside a Stage-1 job annotated with `# ci-plan: .github/scripts/<script>.py::<DataclassName>`, parses raw GitHub Actions event/ref/input context once at the boundary into typed `Enum` values and frozen `@dataclass(frozen=True)` contracts, and emits a single JSON `plan` output consumed by downstream jobs via `fromJSON(needs.<planner>.outputs.plan || '{}').<field>`.

## Scripts

- `ci_plan.py` (`CiPlan`) — `.github/workflows/ci.yml` (`ci-mode` job)
- `release_plan.py` (`ReleasePlan`, `PrePublishGatePlan`, `PostReleaseGatePlan`, `PublishPypiGatePlan`, `PublishCratesGatePlan`) — `.github/workflows/auto-release.yml`
- `cache_cleanup_plan.py` (`CacheCleanupPlan`) — `.github/workflows/cache-cleanup.yml`
- `linux_plan.py` (`LinuxPlan`) — `.github/workflows/ci-linux.yml`
- `benchmark_stats_plan.py` (`BenchmarkStatsPlan`) — `.github/workflows/benchmark-stats.yml`
- `perf_guard_plan.py` (`PerfGuardPlan`) — `.github/workflows/perf-guard.yml`
- `integration_plan.py` (`IntegrationPlan`) — `.github/workflows/integration.yml`

## Invariants

- Standard library only (runs directly on `forge-quick` and hosted Ubuntu with `python3` and `sparse-checkout: .github`).
- `# pyright: strict`, plain `Enum` (no `StrEnum`, no multi-string `Literal`), zero raw `os.environ` / `os.getenv` access (all inputs passed via CLI arguments).
- Unit tests live in `ci/tests/test_workflow_plans.py`.

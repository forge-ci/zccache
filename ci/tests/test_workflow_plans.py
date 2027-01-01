"""Unit tests and workflow parity guards for Stage-1 `# ci-plan:` planners (GEN-043g).

Covers every planner script in `.github/scripts/`:
- `ci_plan.py::CiPlan` (`.github/workflows/ci.yml`)
- `release_plan.py::ReleasePlan` + gate plans (`.github/workflows/auto-release.yml`)
- `cache_cleanup_plan.py::CacheCleanupPlan` (`.github/workflows/cache-cleanup.yml`)
- `linux_plan.py::LinuxPlan` (`.github/workflows/ci-linux.yml`)
- `benchmark_stats_plan.py::BenchmarkStatsPlan` (`.github/workflows/benchmark-stats.yml`)
- `perf_guard_plan.py::PerfGuardPlan` (`.github/workflows/perf-guard.yml`)
- `integration_plan.py::IntegrationPlan` (`.github/workflows/integration.yml`)
"""

from __future__ import annotations

import importlib.util
import json
import re
import sys
from dataclasses import FrozenInstanceError, fields, is_dataclass, replace
from pathlib import Path
from types import ModuleType

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = ROOT / ".github" / "scripts"
WORKFLOWS_DIR = ROOT / ".github" / "workflows"


def _load_script(name: str) -> ModuleType:
    module_name = f"_zccache_wf_plan_{name}"
    existing = sys.modules.get(module_name)
    if existing is not None:
        return existing
    path = SCRIPTS_DIR / f"{name}.py"
    spec = importlib.util.spec_from_file_location(module_name, path)
    assert spec is not None and spec.loader is not None, path
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


def _read_plan_output(output_file: Path) -> dict[str, object]:
    lines = output_file.read_text(encoding="utf-8").splitlines()
    plan_lines = [line for line in lines if line.startswith("plan=")]
    assert len(plan_lines) == 1, lines
    raw = json.loads(plan_lines[0].split("=", 1)[1])
    assert isinstance(raw, dict)
    return raw


def test_ci_plan_decisions_and_cli(tmp_path: Path) -> None:
    mod = _load_script("ci_plan")

    # Standard PR from same repo, unattested: runs lint, lease eligible, no janitor.
    pr_plan = mod.compute_ci_plan(
        mod.CiPlanInput(
            event=mod.CiEventKind.PULL_REQUEST,
            ref="refs/pull/42/merge",
            pr_action=mod.PullRequestAction.OTHER,
            head_repo="forge-ci/zccache",
            repository="forge-ci/zccache",
            head_commit_message="feat: test",
            skip_lint=False,
        )
    )
    assert pr_plan.is_main_push is False
    assert pr_plan.run_lint is True
    assert pr_plan.run_dylint_libraries is True
    assert pr_plan.run_cache_janitor is False
    assert pr_plan.run_ci_summary is True

    # Frozen dataclass contract (GEN-043f).
    with pytest.raises(FrozenInstanceError):
        setattr(pr_plan, "run_lint", False)

    # A fork cannot use a writer proof even if given a positive flag.
    fork_attested = mod.compute_ci_plan(
        mod.CiPlanInput(
            event=mod.CiEventKind.PULL_REQUEST,
            ref="refs/pull/42/merge",
            pr_action=mod.PullRequestAction.OTHER,
            head_repo="contributor/zccache",
            repository="forge-ci/zccache",
            head_commit_message="fix: fork",
            skip_lint=True,
        )
    )
    assert fork_attested.run_lint is True
    assert fork_attested.run_full is True
    assert fork_attested.run_cache_janitor is False
    writer = mod.CiPlanInput(
        mod.CiEventKind.PULL_REQUEST,
        "refs/pull/7/merge",
        mod.PullRequestAction.OTHER,
        "org/repo",
        "org/repo",
        "",
        True,
    )
    configured = replace(writer, skip_lint=False, pool_labels="dell", lease_class="ci")
    assert mod.compute_ci_plan(configured).allow_lease
    assert not mod.compute_ci_plan(replace(configured, pool_mode="hosted")).allow_lease
    assert not mod.compute_ci_plan(
        replace(configured, head_repo="fork/zccache")
    ).allow_lease
    fast = mod.compute_ci_plan(writer)
    assert not (
        fast.run_lint or fast.run_full or fast.run_tests or fast.run_dylint_libraries
    )
    assert fast.run_ci_summary
    queue = mod.compute_ci_plan(replace(writer, event=mod.CiEventKind.MERGE_GROUP))
    assert queue.run_tests and queue.run_ci_summary
    assert queue.queue_tests_only and not fast.queue_tests_only
    assert not queue.run_cache_janitor
    assert not (queue.run_full or queue.run_lint or queue.run_dylint_libraries)
    jobs = yaml.safe_load((WORKFLOWS_DIR / "ci.yml").read_text())["jobs"]
    for job in ("msrv", "miss-overhead", "reflink-e2e"):
        assert ".run_full" in jobs[job]["if"]
    for job in ("pool-dylint-libraries", "dylint-libraries"):
        assert ".run_dylint_libraries" in jobs[job]["if"]
    for job in ("linux", "python-tests"):
        assert ".run_tests" in jobs[job]["if"]

    assert "cache-pre-prune" not in jobs
    assert "select-pool" not in jobs
    assert jobs["linux"]["needs"] == jobs["python-tests"]["needs"] == ["ci-mode"]

    # Closed PR disables lint, dylint-libraries, and ci-summary.
    closed = mod.compute_ci_plan(
        mod.CiPlanInput(
            event=mod.CiEventKind.PULL_REQUEST,
            ref="refs/pull/42/merge",
            pr_action=mod.PullRequestAction.CLOSED,
            head_repo="forge-ci/zccache",
            repository="forge-ci/zccache",
            head_commit_message="",
            skip_lint=False,
        )
    )
    assert closed.run_lint is False
    assert closed.run_dylint_libraries is False
    assert closed.run_ci_summary is False

    # Main push always lints: it is the backstop that makes attested PR/queue skips safe.
    main_push = mod.compute_ci_plan(
        mod.CiPlanInput(
            event=mod.CiEventKind.PUSH,
            ref="refs/heads/main",
            pr_action=mod.PullRequestAction.OTHER,
            head_repo="",
            repository="forge-ci/zccache",
            head_commit_message="Merge pull request #123",
            skip_lint=False,
        )
    )
    assert main_push.is_main_push is True
    assert main_push.run_lint is True
    assert main_push.run_cache_janitor is True

    main_full = mod.compute_ci_plan(
        mod.CiPlanInput(
            event=mod.CiEventKind.PUSH,
            ref="refs/heads/main",
            pr_action=mod.PullRequestAction.OTHER,
            head_repo="",
            repository="forge-ci/zccache",
            head_commit_message="chore: verify [ci-full]",
            skip_lint=False,
        )
    )
    assert main_full.run_lint is True

    # A verified, stale or forged attestation can never skip lint on main.
    main_attested = mod.compute_ci_plan(
        mod.CiPlanInput(
            event=mod.CiEventKind.PUSH,
            ref="refs/heads/main",
            pr_action=mod.PullRequestAction.OTHER,
            head_repo="",
            repository="forge-ci/zccache",
            head_commit_message="Merge pull request #123",
            skip_lint=True,
        )
    )
    assert main_attested.run_lint is True

    # CLI writes valid JSON to GITHUB_OUTPUT.
    out = tmp_path / "ci_out.txt"
    rc = mod.main(
        [
            "--event-name",
            "merge_group",
            "--ref",
            "refs/heads/gh-readonly-queue/main/pr-1-abc",
            "--repository",
            "forge-ci/zccache",
            "--skip-lint",
            "false",
            "--github-output",
            str(out),
        ]
    )
    assert rc == 0
    payload = _read_plan_output(out)
    assert payload == {
        "is_main_push": False,
        "allow_lease": False,
        "run_cache_janitor": True,
        "run_ci_summary": True,
        "run_dylint_libraries": True,
        "run_full": True,
        "queue_tests_only": False,
        "run_tests": True,
        "run_lint": True,
    }


def test_ci_mode_step_outputs(tmp_path: Path) -> None:
    """`select_priority` and `skip_lint` are step outputs, not plan fields."""
    mod = _load_script("ci_plan")
    writer = mod.CiPlanInput(
        event=mod.CiEventKind.PULL_REQUEST,
        ref="refs/pull/7/merge",
        pr_action=mod.PullRequestAction.OTHER,
        head_repo="org/repo",
        repository="org/repo",
        head_commit_message="",
        skip_lint=False,
        pool_labels="dell",
        lease_class="ci",
    )
    attested = replace(writer, skip_lint=True)
    queued = replace(writer, event=mod.CiEventKind.MERGE_GROUP)
    push = replace(writer, event=mod.CiEventKind.PUSH, ref="refs/heads/main")
    target = mod.CiEventKind.PULL_REQUEST_TARGET

    # (input, select_priority, skip_lint)
    cases = [
        (writer, True, False),
        (queued, True, False),
        (push, True, False),
        (attested, False, True),
        (replace(queued, skip_lint=True), True, True),
        (replace(attested, head_repo="fork/repo"), False, False),
        (replace(attested, event=target), False, False),
        (replace(push, skip_lint=True), True, False),
        (replace(queued, pool_mode="hosted"), False, False),
        (replace(queued, pool_labels=" "), False, False),
    ]
    for inp, priority, skip_lint in cases:
        plan = mod.compute_ci_plan(inp)
        outputs = mod.compute_mode_outputs(inp, plan)
        assert outputs == mod.CiModeOutputs(priority, skip_lint), inp
        # The two halves of the `lint` gate can never disagree.
        assert not (outputs.skip_lint and plan.run_lint), inp

    out = tmp_path / "mode.txt"
    argv = ["--event-name", "merge_group", "--ref", "refs/heads/q"]
    argv += ["--pool-labels", "dell", "--skip-lint", "true"]
    assert mod.main([*argv, "--github-output", str(out)]) == 0
    flat = out.read_text(encoding="utf-8").splitlines()
    assert "select_priority=true" in flat
    assert "skip_lint=true" in flat

    mode = yaml.safe_load((WORKFLOWS_DIR / "ci.yml").read_text())["jobs"]["ci-mode"]
    assert mode["outputs"]["skip_lint"] == "${{ steps.plan.outputs.skip_lint }}"
    step = next(step for step in mode["steps"] if step.get("id") == "priority")
    assert step["if"] == "${{ steps.plan.outputs.select_priority == 'true' }}"


def test_release_plan_and_gates_cli(tmp_path: Path) -> None:
    mod = _load_script("release_plan")

    plan = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.PUSH,
            ref="refs/heads/main",
            dry_run=False,
            checkout_ref="abc123",
            release_tag="v1.2.3",
            version="1.2.3",
            pypi_complete=False,
            crates_complete=False,
        )
    )
    assert plan.is_main_push is True
    assert plan.should_publish_github_release is True
    assert plan.run_pypi_packaging is True
    assert plan.should_publish_pypi is True
    assert plan.should_publish_crates is True

    with pytest.raises(FrozenInstanceError):
        setattr(plan, "is_main_push", False)

    # Dry-run blocks GitHub release, PyPI, and crates.io while still packaging wheels.
    dry_plan = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.WORKFLOW_DISPATCH,
            ref="refs/heads/main",
            dry_run=True,
            checkout_ref="abc123",
            release_tag="v1.2.3",
            version="1.2.3",
            pypi_complete=False,
            crates_complete=False,
        )
    )
    assert dry_plan.is_main_push is False
    assert dry_plan.should_publish_github_release is False
    assert dry_plan.run_pypi_packaging is True
    assert dry_plan.should_publish_pypi is False
    assert dry_plan.should_publish_crates is False

    # Pre-publish gate requires preflight, build, the platform gates; tolerates skipped build-sdist.
    ok_pre = mod.parse_needs_json(
        json.dumps(
            {
                "preflight": {"result": "success"},
                "build": {"result": "success"},
                "macos-release-gate": {"result": "success"},
                "windows-release-gate": {"result": "success"},
                "windows-arm-release-gate": {"result": "success"},
                "lint-release-gate": {"result": "success"},
                "build-sdist": {"result": "skipped"},
            }
        )
    )
    assert mod.evaluate_pre_publish_gate(ok_pre, plan).allow_publish_release is True

    failed_build = mod.parse_needs_json(
        json.dumps(
            {
                "preflight": {"result": "success"},
                "build": {"result": "failure"},
                "macos-release-gate": {"result": "success"},
                "windows-release-gate": {"result": "success"},
                "windows-arm-release-gate": {"result": "success"},
                "lint-release-gate": {"result": "success"},
                "build-sdist": {"result": "success"},
            }
        )
    )
    assert (
        mod.evaluate_pre_publish_gate(failed_build, plan).allow_publish_release is False
    )

    # Post-release gate skips wheel build when PyPI is already complete.
    partial_plan = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.WORKFLOW_DISPATCH,
            ref="refs/heads/main",
            dry_run=False,
            checkout_ref="abc123",
            release_tag="v1.2.3",
            version="1.2.3",
            pypi_complete=True,
            crates_complete=False,
        )
    )
    post_needs = mod.parse_needs_json(
        json.dumps(
            {
                "preflight": {"result": "success"},
                "build": {"result": "success"},
                "publish-release": {"result": "success"},
            }
        )
    )
    assert (
        mod.evaluate_post_release_gate(post_needs, partial_plan).allow_build_wheels
        is False
    )
    assert mod.evaluate_post_release_gate(post_needs, plan).allow_build_wheels is True

    # Crates publish remains independent of publish-pypi failure.
    crates_needs = mod.parse_needs_json(
        json.dumps(
            {
                "preflight": {"result": "success"},
                "publish-release": {"result": "success"},
                "publish-pypi": {"result": "failure"},
            }
        )
    )
    assert (
        mod.evaluate_publish_crates_gate(crates_needs, plan).allow_publish_crates
        is True
    )
    assert (
        mod.evaluate_publish_crates_gate(crates_needs, dry_plan).allow_publish_crates
        is False
    )

    # CLI plan + gate round-trip.
    plan_out = tmp_path / "release_plan.txt"
    assert (
        mod.main(
            [
                "plan",
                "--event-name",
                "push",
                "--ref",
                "refs/heads/main",
                "--dry-run",
                "false",
                "--checkout-ref",
                "deadbeef",
                "--release-tag",
                "1.2.3",
                "--version",
                "1.2.3",
                "--pypi-complete",
                "false",
                "--crates-complete",
                "false",
                "--github-output",
                str(plan_out),
            ]
        )
        == 0
    )
    plan_payload = _read_plan_output(plan_out)
    assert plan_payload["checkout_ref"] == "deadbeef"
    assert plan_payload["should_publish_pypi"] is True

    gate_out = tmp_path / "release_gate.txt"
    assert (
        mod.main(
            [
                "gate",
                "--stage",
                "publish-pypi",
                "--needs-json",
                json.dumps(
                    {
                        "preflight": {"result": "success"},
                        "publish-release": {"result": "success"},
                        "build-wheels": {"result": "success"},
                        "test-wheels": {"result": "success"},
                        "build-sdist": {"result": "success"},
                    }
                ),
                "--plan-json",
                json.dumps(plan_payload),
                "--github-output",
                str(gate_out),
            ]
        )
        == 0
    )
    gate_payload = _read_plan_output(gate_out)
    assert gate_payload == {
        "allow_publish_pypi": True,
        "checkout_ref": "deadbeef",
        "version": "1.2.3",
    }


def test_cache_cleanup_plan_decisions_and_cli(tmp_path: Path) -> None:
    mod = _load_script("cache_cleanup_plan")

    # Schedule on main runs live cleanup (not dry-run).
    sched = mod.compute_cache_cleanup_plan(
        mod.CacheCleanupPlanInput(
            event=mod.CleanupEventKind.SCHEDULE,
            ref="refs/heads/main",
            workflow_run_head_branch="",
            workflow_run_event=mod.CleanupEventKind.OTHER,
            dry_run_input=True,
        )
    )
    assert sched.run_cleanup is True
    assert sched.dry_run is False

    # workflow_run only proceeds for main push runs.
    wf_ok = mod.compute_cache_cleanup_plan(
        mod.CacheCleanupPlanInput(
            event=mod.CleanupEventKind.WORKFLOW_RUN,
            ref="refs/heads/main",
            workflow_run_head_branch="main",
            workflow_run_event=mod.CleanupEventKind.PUSH,
            dry_run_input=False,
        )
    )
    assert wf_ok.run_cleanup is True

    wf_branch = mod.compute_cache_cleanup_plan(
        mod.CacheCleanupPlanInput(
            event=mod.CleanupEventKind.WORKFLOW_RUN,
            ref="refs/heads/main",
            workflow_run_head_branch="feature",
            workflow_run_event=mod.CleanupEventKind.PUSH,
            dry_run_input=False,
        )
    )
    assert wf_branch.run_cleanup is False

    out = tmp_path / "cleanup.txt"
    assert (
        mod.main(
            [
                "--event-name",
                "workflow_dispatch",
                "--ref",
                "refs/heads/main",
                "--dry-run",
                "true",
                "--github-output",
                str(out),
            ]
        )
        == 0
    )
    assert _read_plan_output(out) == {"dry_run": True, "run_cleanup": True}


def test_linux_plan_decisions_and_cli(tmp_path: Path) -> None:
    mod = _load_script("linux_plan")

    pr_plan = mod.compute_linux_plan(
        mod.LinuxPlanInput(
            event=mod.LinuxEventKind.PULL_REQUEST,
            ref="refs/pull/1/merge",
            pool_mode=mod.PoolMode.DEFAULT,
            pool_labels='["forge-pool"]',
            priority_runner='["forge-priority"]',
            pool_unavailable=False,
            repository="forge-ci/zccache",
            pr_head_repo="forge-ci/zccache",
            workflow_run_head_repo="",
        )
    )
    assert pr_plan.run_reuse_shadow is False
    assert pr_plan.run_arm is False
    assert pr_plan.run_musl_cross is False
    assert pr_plan.runs_on_json == '["forge-priority"]'

    fork_pr = mod.compute_linux_plan(
        mod.LinuxPlanInput(
            event=mod.LinuxEventKind.PULL_REQUEST,
            ref="refs/pull/1/merge",
            pool_mode=mod.PoolMode.DEFAULT,
            pool_labels='["forge-pool"]',
            priority_runner="",
            pool_unavailable=False,
            repository="forge-ci/zccache",
            pr_head_repo="fork/zccache",
            workflow_run_head_repo="",
        )
    )
    assert fork_pr.runs_on_json == '"ubuntu-latest"'

    out = tmp_path / "linux.txt"
    assert (
        mod.main(
            [
                "--event-name",
                "workflow_dispatch",
                "--ref",
                "refs/heads/main",
                "--pool-labels",
                '["forge-pool"]',
                "--repository",
                "forge-ci/zccache",
                "--github-output",
                str(out),
            ]
        )
        == 0
    )
    assert _read_plan_output(out) == {
        "run_arm": True,
        "run_musl_cross": True,
        "run_reuse_shadow": False,
        "runs_on_json": '["forge-pool"]',
    }


def test_benchmark_stats_perf_guard_and_integration_plans(tmp_path: Path) -> None:
    bench = _load_script("benchmark_stats_plan")
    out_bench = tmp_path / "bench.txt"
    assert (
        bench.main(
            [
                "--event-name",
                "schedule",
                "--ref",
                "refs/heads/main",
                "--default-branch",
                "main",
                "--docker-campaign",
                "false",
                "--github-output",
                str(out_bench),
            ]
        )
        == 0
    )
    assert _read_plan_output(out_bench) == {
        "publish_stats": True,
        "run_benchmark": True,
        "run_docker_campaign": False,
    }

    perf = _load_script("perf_guard_plan")
    out_perf = tmp_path / "perf.txt"
    assert (
        perf.main(
            [
                "--event-name",
                "schedule",
                "--ref",
                "refs/heads/main",
                "--github-output",
                str(out_perf),
            ]
        )
        == 0
    )
    assert _read_plan_output(out_perf) == {
        "is_main_push": False,
        "run_benchmark": True,
        "run_main_red_notify": True,
    }

    integ = _load_script("integration_plan")
    out_integ = tmp_path / "integ.txt"
    assert (
        integ.main(
            [
                "--event-name",
                "schedule",
                "--ref",
                "refs/heads/main",
                "--github-output",
                str(out_integ),
            ]
        )
        == 0
    )
    assert _read_plan_output(out_integ) == {
        "is_main_push": False,
        "run_ignored_suite": True,
        "run_main_red_notify": True,
    }


@pytest.mark.parametrize(
    ("workflow_name", "expected_bindings"),
    [
        ("ci.yml", {("ci-mode", "ci_plan", "CiPlan")}),
        (
            "auto-release.yml",
            {
                ("preflight", "release_plan", "ReleasePlan"),
                ("pre-publish-gate", "release_plan", "PrePublishGatePlan"),
                ("post-release-gate", "release_plan", "PostReleaseGatePlan"),
                ("publish-pypi-gate", "release_plan", "PublishPypiGatePlan"),
                ("publish-crates-gate", "release_plan", "PublishCratesGatePlan"),
            },
        ),
        ("cache-cleanup.yml", {("plan", "cache_cleanup_plan", "CacheCleanupPlan")}),
        ("ci-linux.yml", {("pool", "linux_plan", "LinuxPlan")}),
        (
            "benchmark-stats.yml",
            {("plan", "benchmark_stats_plan", "BenchmarkStatsPlan")},
        ),
        ("perf-guard.yml", {("plan", "perf_guard_plan", "PerfGuardPlan")}),
        ("integration.yml", {("plan", "integration_plan", "IntegrationPlan")}),
    ],
)
def test_workflow_ci_plan_directive_and_field_parity(
    workflow_name: str,
    expected_bindings: set[tuple[str, str, str]],
) -> None:
    """Every migrated workflow declares `# ci-plan:` and only references declared frozen dataclass fields."""
    text = (WORKFLOWS_DIR / workflow_name).read_text(encoding="utf-8")
    doc = yaml.safe_load(text)
    jobs = doc["jobs"]

    directive_re = re.compile(
        (
            r"#\s*ci-plan:\s*\.github/scripts/(?P<mod>[a-z0-9_]+)\.py::(?P<cls>[A-Za-z0-9_]+)\n"
            r"\s+(?P<job>[a-z0-9-]+):"
        )
    )
    found = {
        (m.group("job"), m.group("mod"), m.group("cls"))
        for m in directive_re.finditer(text)
    }
    assert found == expected_bindings, (workflow_name, found)

    schema_fields: dict[str, set[str]] = {}
    for job_id, mod_name, cls_name in expected_bindings:
        assert job_id in jobs
        mod = _load_script(mod_name)
        cls = getattr(mod, cls_name)
        assert is_dataclass(cls) and getattr(cls, "__dataclass_params__").frozen
        schema_fields[job_id] = {f.name for f in fields(cls)}

    ref_re = re.compile(
        r"fromJSON\(\s*needs\.(?P<job>[a-z0-9-]+)\.outputs\.plan\s*\|\|\s*'\{\}'\s*\)\.(?P<field>[a-z0-9_]+)"
    )
    for match in ref_re.finditer(text):
        producer = match.group("job")
        field_name = match.group("field")
        assert producer in schema_fields, (workflow_name, producer)
        assert field_name in schema_fields[producer], (
            workflow_name,
            producer,
            field_name,
        )


def test_nightly_build_routes() -> None:
    routes = {
        "perf-guard.yml": (
            "21 7 * * *",
            {"cow-materialization-budget", "build-perf-benchmark", "perf-guard"},
        ),
        "integration.yml": ("43 5 * * *", {"integration"}),
        "bench-action.yml": (
            "13 9 * * *",
            {"bare", "sccache", "zccache", "zccache-cached", "report"},
        ),
    }
    for filename, (cron, jobs) in routes.items():
        workflow = yaml.load(
            (WORKFLOWS_DIR / filename).read_text(encoding="utf-8"),
            Loader=yaml.BaseLoader,
        )
        triggers = workflow["on"]
        assert set(triggers) == {"schedule", "workflow_dispatch"}, filename
        assert triggers["schedule"] == [{"cron": cron}], filename
        for job in jobs:
            condition = workflow["jobs"][job].get("if")
            if job in {"build-perf-benchmark", "perf-guard"}:
                assert (
                    condition
                    == "${{ fromJSON(needs.plan.outputs.plan || '{}').run_benchmark }}"
                )
            else:
                assert condition is None, (filename, job)

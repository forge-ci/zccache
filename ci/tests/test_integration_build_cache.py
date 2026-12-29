"""Integration retains its isolated compile store without sharing Test's key."""

from pathlib import Path

import yaml

from ci.local_gate import run_captured

ROOT = Path(__file__).resolve().parents[2]


def test_integration_publishes_its_own_store_after_all_consumers() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github/workflows/integration.yml").read_text(encoding="utf-8")
    )
    steps = workflow["jobs"]["integration"]["steps"]
    setup_ref = "forge-ci/setup-soldr@5ec869715f2363846d7b35e6ed4340f6cb4caa5d"
    setup = next(step for step in steps if step.get("uses") == setup_ref)
    assert setup["with"]["job-status"] == "${{ job.status }}"
    assert setup.get("id") == "soldr"
    assert setup["with"]["cache-key-suffix"] == "integration"
    assert setup["with"]["prebuild-deps"] == "none"
    assert setup["with"]["ci-tests"] is True
    assert setup["with"]["cargo-registry-cache"] is True
    assert not any(
        step.get("uses", "").startswith("forge-ci/setup-soldr/cook@") for step in steps
    )
    assert setup["with"]["job-status"] == "${{ job.status }}"
    assert setup["with"]["save-cache"] == "auto"
    assert (
        setup["with"]["save-cache-remote"]
        == "${{ fromJSON(needs.plan.outputs.plan || '{}').is_main_push && env.ZCCACHE_CACHE_WRITES == 'true' && 'auto' || 'false' }}"
    )
    isolated = setup["with"]["seed-isolated-build-cache"]
    publications = [
        index
        for index, step in enumerate(steps)
        if step.get("uses") == "./.github/actions/publish-isolated-build-cache"
    ]
    assert len(publications) == 1
    index = publications[0]
    publish = steps[index]
    assert publish["if"] == "always()"
    assert publish["with"]["isolated-soldr-cache-dir"] == isolated
    assert (
        publish["with"]["build-cache-path"]
        == "${{ steps.soldr.outputs.build-cache-path }}"
    )
    consumers = [
        position
        for position, step in enumerate(steps)
        if step.get("env", {}).get("SOLDR_CACHE_DIR") == isolated
    ]
    assert index > max(consumers)
    assert any(
        "soldr cache shutdown" in steps[position].get("run", "")
        for position in consumers
    )
    assert steps[index - 1]["name"] == "Audit isolated integration cache"


def test_integration_nextest_keeps_parallel_execution() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github/workflows/integration.yml").read_text(encoding="utf-8")
    )
    steps = workflow["jobs"]["integration"]["steps"]
    for name in ("Strict PCH regressions (Clang 21)", "Test (full workspace)"):
        test = next(step for step in steps if step.get("name") == name)
        assert (
            'export NEXTEST_TEST_THREADS="${ZCCACHE_LOCAL_TEST_THREADS:-num-cpus}"'
            in test["run"]
        )


def test_integration_cache_planner_retires_and_reserves_generations() -> None:
    result = run_captured(
        [
            "node",
            str(ROOT / "ci/tests/integration_cache_plan.js"),
            str(ROOT / "ci/cache_cleanup_plan.js"),
        ]
    )
    assert result.returncode == 0, result.output

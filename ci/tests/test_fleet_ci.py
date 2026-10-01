"""Repository wiring conformance for the pinned fleet CI contract."""

import json
import os
import runpy
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[2]


def workflows():
    return {
        path.name: yaml.safe_load(path.read_text())
        for path in (ROOT / ".github/workflows").glob("*.yml")
    }


def test_one_ordinary_front_door():
    for name, workflow in workflows().items():
        events = workflow.get("on", workflow.get(True, {}))
        if name not in {"ci.yml", "cache-pre-prune.yml"}:
            assert "pull_request" not in events, name
            assert "push" not in events, name


def test_normalized_labels_and_explicit_candidate():
    workflow = workflows()["ci.yml"]
    events = workflow.get("on", workflow.get(True))
    assert {"labeled", "unlabeled", "synchronize"} <= set(
        events["pull_request"]["types"]
    )
    assert events["workflow_dispatch"]["inputs"]["candidate_sha"]["required"]
    jobs = workflow["jobs"]
    assert "ci-mode" in jobs and "summary" in jobs and "full-coverage" in jobs
    assert jobs["summary"]["if"] == "always()"
    assert "ci_summary.py" in str(jobs["summary"])


def test_complete_target_manifest_and_nonempty_test_tier():
    contract = json.loads((ROOT / "ci/fleet-full.json").read_text())
    tiers = json.loads((ROOT / "ci/fleet-tiers.json").read_text())
    assert set(tiers["test_jobs"]) - set(tiers["minimal_jobs"])
    assert len(contract["targets"]) == 8
    for target in contract["targets"]:
        assert target["ci"]["run_job"]
        assert target["execution"] == "native"
    for job in contract["required_jobs"]:
        assert job in workflows()["ci.yml"]["jobs"]


def test_no_privileged_test_execution():
    for name, workflow in workflows().items():
        if name == "release-auto.yml":
            continue
        events = workflow.get("on", workflow.get(True, {}))
        if "workflow_call" not in events and name != "ci.yml":
            continue
        assert "pull_request_target" not in events
        for job in workflow["jobs"].values():
            assert "write" not in job.get("permissions", {}).values(), name
            assert "secrets" not in job, name


def test_release_no_automatic_tag_or_publication():
    workflow = workflows()["release-auto.yml"]
    assert "push" not in workflow.get("on", workflow.get(True))
    assert "full-ci-gate" in workflow["jobs"]
    for job in ("publish-release", "publish-pypi", "publish-crates"):
        assert "full-ci-gate" in workflow["jobs"][job]["needs"]


def test_every_reusable_requires_its_declared_leaf_jobs():
    contracts = json.loads((ROOT / "ci/fleet-workflow-contracts.json").read_text())
    for name, contract in contracts["workflows"].items():
        jobs = workflows()[f"{name}.yml"]["jobs"]
        assert set(contract["required_jobs"]) <= set(jobs)
        assert jobs["required-cells"]["if"] == "always()"
        assert set(jobs["required-cells"]["needs"]) == set(contract["required_jobs"])


def test_shared_revision_is_immutable_and_consistent():
    shared = json.loads((ROOT / "ci/fleet-shared.json").read_text())
    pin = shared["revision"]
    assert len(pin) == 40 and all(c in "0123456789abcdef" for c in pin)
    for workflow in workflows().values():
        for job in workflow["jobs"].values():
            for step in job.get("steps", []):
                if step.get("with", {}).get("repository") == "zackees/soldr":
                    assert step["with"]["ref"] == pin


@pytest.fixture
def shared_modules():
    root = os.environ.get("FLEET_SHARED_ROOT")
    if not root:
        pytest.skip("Set FLEET_SHARED_ROOT to the pinned Soldr checkout")
    scripts = Path(root) / ".github/scripts"
    return {
        name: runpy.run_path(str(scripts / f"ci_{name}.py"))
        for name in ("mode", "full_coverage", "summary")
    }


@pytest.mark.parametrize("permission", [None, "unknown", "read", "none"])
def test_external_and_unresolved_authors_always_full(shared_modules, permission):
    event = {"pull_request": {"head": {"sha": "a" * 40}, "labels": []}}
    assert shared_modules["mode"]["select_mode"](
        "pull_request", event, "", author_permission=permission
    ) == ("full", "a" * 40)


def test_same_sha_label_add_remove_and_release(shared_modules):
    select = shared_modules["mode"]["select_mode"]
    event = {"pull_request": {"head": {"sha": "a" * 40}, "labels": []}}
    for labels, expected in [
        ([], "minimal"),
        (["ci-test"], "test"),
        (["ci-test", "ci-full"], "full"),
        ([], "minimal"),
    ]:
        event["pull_request"]["labels"] = [{"name": name} for name in labels]
        assert select("pull_request", event, "", author_permission="write") == (
            expected,
            "a" * 40,
        )
    assert select("workflow_dispatch", {}, "b" * 40) == ("full", "b" * 40)
    with pytest.raises(ValueError):
        select("workflow_dispatch", {}, "main")


@pytest.mark.parametrize(
    "state", ["missing", "skipped", "cancelled", "neutral", "failure"]
)
def test_full_gate_rejects_each_nonpassing_cell(shared_modules, state):
    contract = json.loads((ROOT / "ci/fleet-full.json").read_text())
    coverage = shared_modules["full_coverage"]
    jobs = coverage["required_jobs"](contract)
    needs = {job: {"result": "success"} for job in jobs}
    selected = min(jobs)
    if state == "missing":
        needs.pop(selected)
    else:
        needs[selected]["result"] = state
    assert coverage["coverage_failures"](
        contract, needs, expected_sha="a" * 40, selected_sha="a" * 40
    )


def test_full_gate_and_summary_bind_one_candidate(shared_modules):
    contract = json.loads((ROOT / "ci/fleet-full.json").read_text())
    adapter = json.loads((ROOT / "ci/fleet-tiers.json").read_text())
    coverage = shared_modules["full_coverage"]
    needs = {job: {"result": "success"} for job in coverage["required_jobs"](contract)}
    assert not coverage["coverage_failures"](
        contract, needs, expected_sha="a" * 40, selected_sha="a" * 40
    )
    assert coverage["coverage_failures"](
        contract, needs, expected_sha="a" * 40, selected_sha="b" * 40
    )
    summary = shared_modules["summary"]
    needs.update(
        {
            job: {"result": "success"}
            for job in ["ci-mode", "path-selection", "full-coverage"]
        }
    )
    arguments = {
        "mode": "full",
        "docs_only": False,
        "event_name": "pull_request",
        "author_permission": "read",
        "expected_sha": "a" * 40,
        "selected_sha": "a" * 40,
    }
    assert not summary["summary_failures"](adapter, contract, needs, **arguments)
    arguments["mode"] = "minimal"
    assert summary["summary_failures"](adapter, contract, needs, **arguments)

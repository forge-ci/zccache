"""soldr#4395: hosted macOS never runs on ordinary pushes or pull requests.

Hosted macOS capacity is shared across the forge-ci org. These lanes run
nightly, on dispatch, or from auto-release.yml; superseded runs cancel, and
the release itself runs the macOS cell before anything publishes.
"""

from __future__ import annotations

from pathlib import Path

import yaml

WORKFLOWS = Path(__file__).resolve().parents[2] / ".github" / "workflows"
NIGHTLY = (
    "ci-macos.yml",
    "ci-windows.yml",
    "fs-matrix.yml",
    "wrapper-e2e.yml",
    "test-action.yml",
)


def _load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def _triggers(doc: dict) -> dict:
    # PyYAML parses the bare `on:` key as boolean True.
    return doc.get("on", doc.get(True)) or {}


def test_hosted_lanes_are_nightly_and_dispatch_only() -> None:
    for name in NIGHTLY:
        triggers = _triggers(_load(name))
        assert set(triggers) == {"schedule", "workflow_dispatch"}, name
        conc = _load(name)["concurrency"]
        assert conc["cancel-in-progress"] is True, name
        assert "run_id" not in conc["group"], name


def test_pr_queue_and_push_jobs_never_use_macos_or_windows() -> None:
    """Owner decision, 2026-12-31: those platforms run nightly and at release."""
    for name, job in _load("ci.yml")["jobs"].items():
        where = f"{job.get('runs-on', '')} {job.get('with', {})}".casefold()
        assert "windows-" not in where and "macos-" not in where, name


def test_release_publishes_only_after_windows_gates() -> None:
    jobs = _load("auto-release.yml")["jobs"]
    for gate_name, os_name in (
        ("windows-release-gate", "windows-latest"),
        ("windows-arm-release-gate", "windows-11-arm"),
    ):
        gate = jobs[gate_name]
        assert gate["uses"] == "./.github/workflows/ci-check.yml"
        assert gate["with"]["os"] == os_name
        assert gate_name in jobs["pre-publish-gate"]["needs"]


def test_release_gates_test_the_commit_that_is_released() -> None:
    """A dispatch with a tag releases a commit other than `github.sha`."""
    jobs = _load("auto-release.yml")["jobs"]
    for name, job in jobs.items():
        if job.get("uses") == "./.github/workflows/ci-check.yml":
            assert "preflight" in job["needs"], name
            assert "checkout_ref" in job["with"]["ref"], name
    for name, job in _load("ci-check.yml")["jobs"].items():
        checkout = job["steps"][0]
        assert checkout["uses"].startswith("actions/checkout@"), name
        assert checkout["with"]["ref"] == "${{ inputs.ref }}", name


def test_release_publishes_only_after_macos_gate() -> None:
    jobs = _load("auto-release.yml")["jobs"]
    gate = jobs["macos-release-gate"]
    assert gate["uses"] == "./.github/workflows/ci-check.yml"
    assert gate["with"]["os"] == "macos-15"
    pre_gate = jobs["pre-publish-gate"]
    assert "macos-release-gate" in pre_gate["needs"]
    publish = jobs["publish-release"]
    assert publish["needs"] == "pre-publish-gate"
    assert (
        "fromJSON(needs.pre-publish-gate.outputs.plan || '{}').allow_publish_release"
        in publish["if"]
    )

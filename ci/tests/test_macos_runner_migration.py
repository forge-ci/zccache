"""Static CI contract for the macOS 14 retirement and queue observer (#1541)."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
MACOS_WORKFLOWS = {
    "ci-macos.yml": ["macos / Test"],
    "fs-matrix.yml": ["matrix (macos-15)"],
    "wrapper-e2e.yml": ["wrapper-e2e (macos-15)"],
    "test-action.yml": ["macOS ARM", "macOS x86_64"],
    "release-auto.yml": [
        "Test PyPI Wheel (macosx_11_0_arm64)",
        "Test PyPI Wheel (macosx_10_12_x86_64)",
    ],
}


def _workflow(name: str) -> str:
    return (WORKFLOWS / name).read_text(encoding="utf-8")


def _job(text: str, name: str) -> str:
    marker = f"  {name}:\n"
    start = text.index(marker)
    following = re.search(r"^  [a-z][a-z0-9-]*:\n", text[start + len(marker) :], re.MULTILINE)
    end = start + len(marker) + following.start() if following else len(text)
    return text[start:end]


def test_all_load_bearing_macos_lanes_use_the_supported_arm_runner_and_observer() -> None:
    """No direct macOS 14 consumer may return without a bounded observer."""
    for workflow_name, expected_jobs in MACOS_WORKFLOWS.items():
        workflow = _workflow(workflow_name)
        assert "macos-14" not in workflow, workflow_name
        assert "permissions:" in workflow and "actions: read" in workflow, workflow_name
        observer = _job(workflow, "observe-macos-queue")
        assert "astral-sh/setup-uv@v6" in observer, workflow_name
        assert "uv run --no-project --python 3.13 python ci/observe_runner_queue.py" in observer, workflow_name
        assert "--runner macos-15" in observer, workflow_name
        for job in expected_jobs:
            assert f'--job "{job}"' in observer, (workflow_name, job)


def test_intel_wheel_is_smoked_natively_before_publication() -> None:
    """The full-release policy requires a native Intel execution proof."""
    workflow = _workflow("release-auto.yml")
    intel = _job(workflow, "test-wheels-intel")
    assert "- os: macos-15-intel" in intel
    assert "architecture: x64" in intel
    assert "arch -x86_64" not in intel
    assert "continue-on-error" not in intel
    assert "python ci/test_exec_cached_wheel.py" in intel
    for job in ("publish-release", "publish-pypi"):
        block = _job(workflow, job)
        assert "test-wheels-intel" in block
        assert "needs.test-wheels-intel.result == 'success'" in block

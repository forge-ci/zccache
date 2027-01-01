"""The MSVC cache job ends a hung build itself and records why (#2580)."""

from __future__ import annotations

from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
CI_CHECK = ROOT / ".github" / "workflows" / "ci-check.yml"


def _job() -> dict:
    return yaml.safe_load(CI_CHECK.read_text(encoding="utf-8"))["jobs"]["msvc-cl-cache"]


def test_the_job_runs_with_the_x86_windows_suite() -> None:
    """ci-windows.yml (nightly) and the release gate both call ci-check.yml."""
    assert _job()["if"] == "inputs.os == 'windows-latest'"


def test_soldr_ends_a_stuck_cargo_before_the_job_limit() -> None:
    job = _job()
    deadline_secs = int(job["env"]["SOLDR_CARGO_WAIT_TIMEOUT_SECS"])
    assert 0 < deadline_secs < job["timeout-minutes"] * 60


def test_last_step_records_processes_and_logs_on_failure() -> None:
    step = _job()["steps"][-1]
    assert step["if"] == "failure()"
    assert step["timeout-minutes"] <= 5
    assert "Win32_Process" in step["run"]
    assert "CommandLine" in step["run"]
    assert "SOLDR_CACHE_DIR" in step["run"]

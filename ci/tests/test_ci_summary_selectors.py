"""A cancelled runner selector must not fail a run whose selected job passed."""

import pathlib
import re

import pytest
import yaml

from ci import ci_summary
from ci.ci_summary import BlockedJob, blocking_jobs

ROOT = pathlib.Path(__file__).resolve().parents[2]
JOBS = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
SELECTOR = "Select Dylint library tests runner"
SELECTED = "Dylint library tests"
# forge-ci/ci.yml actions/pool-select: how long a lease request may wait.
LEASE_WAIT_SECONDS = 114


def job(name, conclusion):
    return {"name": name, "conclusion": conclusion}


def pool_select_steps(entry):
    return [
        step
        for step in entry.get("steps", [])
        if "/actions/pool-select@" in step.get("uses", "")
    ]


@pytest.mark.parametrize("conclusion", ["cancelled", "timed_out"])
def test_lost_selector_is_forgiven_when_its_job_succeeded(conclusion):
    rows = [job(SELECTOR, conclusion), job(SELECTED, "success")]
    assert blocking_jobs(rows) == []


@pytest.mark.parametrize("selected", ["skipped", "failure", "cancelled", None])
def test_lost_selector_blocks_unless_its_job_succeeded(selected):
    rows = [job(SELECTOR, "cancelled"), job(SELECTED, selected)]
    assert BlockedJob(SELECTOR, "cancelled") in blocking_jobs(rows)


def test_lost_selector_blocks_when_its_job_is_absent():
    rows = [job(SELECTOR, "cancelled"), job("Lint (soldr lint)", "success")]
    assert blocking_jobs(rows) == [BlockedJob(SELECTOR, "cancelled")]


@pytest.mark.parametrize(
    "conclusion", ["failure", "startup_failure", "action_required"]
)
def test_selector_that_broke_still_blocks(conclusion):
    rows = [job(SELECTOR, conclusion), job(SELECTED, "success")]
    assert blocking_jobs(rows) == [BlockedJob(SELECTOR, conclusion)]


def test_cancelled_real_job_still_blocks():
    rows = [job(SELECTOR, "success"), job(SELECTED, "cancelled")]
    assert blocking_jobs(rows) == [BlockedJob(SELECTED, "cancelled")]


def test_selector_table_matches_the_workflow():
    expected = {}
    for key, entry in JOBS.items():
        if not pool_select_steps(entry):
            continue
        runs_on = re.compile(rf"needs\.{re.escape(key)}\.outputs\.runs-on\b")
        expected[entry["name"]] = tuple(
            other["name"]
            for other in JOBS.values()
            if runs_on.search(str(other.get("runs-on", "")))
        )
    assert ci_summary.SELECTOR_JOBS == expected


def test_lease_selectors_outlast_the_lease_wait():
    """A limit below the action's own wait cancels the job instead of falling back."""
    lease = {
        key: (entry, step)
        for key, entry in JOBS.items()
        for step in pool_select_steps(entry)
        if step.get("with", {}).get("source") == "lease"
    }
    assert set(lease) == {"pool-lint", "pool-dylint-libraries"}
    for key, (entry, step) in lease.items():
        assert step["continue-on-error"] is True, key
        # One minute over the wait for uv, OIDC and the lease release.
        assert step.get("timeout-minutes", 0) * 60 >= LEASE_WAIT_SECONDS + 60, key
        # The step ends first; 5 is the forge-quick limit (RUN-004).
        assert step["timeout-minutes"] < entry["timeout-minutes"] <= 5, key

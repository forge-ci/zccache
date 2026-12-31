"""Aggregate required check for CI (`CI summary`).

Reads the full job list of this run attempt and fails if any job other than
the exempt ones ended unsuccessfully. Decides from the API rather than
``needs.*.result`` because a reusable-workflow job can end ``cancelled``
while its caller reports success. Standard library only.

Usage: python3 -m ci.ci_summary [--repo OWNER/NAME --run-id N --attempt N]
Defaults come from GITHUB_REPOSITORY / GITHUB_RUN_ID / GITHUB_RUN_ATTEMPT.
"""

from __future__ import annotations

import argparse
import json
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env
from ci.env_keys import EnvKey

BLOCKING = frozenset(
    {"failure", "cancelled", "timed_out", "startup_failure", "action_required"}
)
# Only the running aggregate itself is outside the verdict.
EXEMPT_PREFIXES = ("CI summary",)
# Housekeeping whose `cancelled` does not block (#2489). It runs after this
# gate, but a re-run attempt can still list an earlier sweep that a newer run
# displaced from the repo-wide concurrency group.
CANCEL_EXEMPT_JOBS = frozenset({"Cache janitor"})
# #2505: each runner selector and the jobs that take their `runs-on` from it.
# Losing a selector is harmless once all of those succeeded. An empty tuple is
# never forgiven: `CI mode` feeds jobs that are skipped without it.
# ci/tests/test_ci_summary_selectors.py holds this to ci.yml.
SELECTOR_JOBS: dict[str, tuple[str, ...]] = {
    "CI mode": (),
    "Select Lint runner": ("Lint (soldr lint)",),
    "Select Dylint library tests runner": ("Dylint library tests",),
}
SELECTOR_LOST = frozenset({"cancelled", "timed_out"})
# #2202 / #622: keep 20% headroom under each lint/Dylint job's hang bound.
DYLINT_JOBS = frozenset({"Lint (soldr lint)", "Dylint library tests"})
DYLINT_RUNTIME_BUDGET_NS = 20 * 60 * 1_000_000_000


@dataclass(frozen=True)
class RuntimeBudget:
    timeout_min: int
    budget_min: int


@dataclass(frozen=True)
class BlockedJob:
    name: str
    conclusion: str


JOB_RUNTIME_BUDGET_MINUTES: dict[str, RuntimeBudget] = {
    "Lint (soldr lint)": RuntimeBudget(timeout_min=85, budget_min=68),
    "Dylint library tests": RuntimeBudget(timeout_min=35, budget_min=28),
}


def lost_selector_is_harmless(job: dict, jobs: list[dict]) -> bool:
    selected = SELECTOR_JOBS.get(job["name"], ())
    return (
        job.get("conclusion") in SELECTOR_LOST
        and bool(selected)
        and all(
            [j.get("conclusion") for j in jobs if j["name"] == name] == ["success"]
            for name in selected
        )
    )


def blocking_jobs(jobs: list[dict]) -> list[BlockedJob]:
    return [
        BlockedJob(j["name"], j["conclusion"])
        for j in jobs
        if j.get("conclusion") in BLOCKING
        and not j["name"].startswith(EXEMPT_PREFIXES)
        and not (j["conclusion"] == "cancelled" and j["name"] in CANCEL_EXEMPT_JOBS)
        and not lost_selector_is_harmless(j, jobs)
    ]


def runtime_violations(jobs: list[dict]) -> list[str]:
    """Reject Dylint creep using runner time, excluding time queued for a runner."""
    errors = []
    for job in jobs:
        if job["name"] not in DYLINT_JOBS or job.get("conclusion") != "success":
            continue
        try:
            start = datetime.fromisoformat(job["started_at"])
            end = datetime.fromisoformat(job["completed_at"])
            if start.tzinfo is None or end.tzinfo is None or end < start:
                raise ValueError("invalid runner timestamps")
        except (KeyError, TypeError, ValueError):
            errors.append(f"{job['name']}: missing or invalid runtime evidence")
            continue
        elapsed = end - start
        elapsed_ns = (
            elapsed.days * 86400 + elapsed.seconds
        ) * 1_000_000_000 + elapsed.microseconds * 1000
        budget = JOB_RUNTIME_BUDGET_MINUTES.get(
            job["name"],
            RuntimeBudget(25, DYLINT_RUNTIME_BUDGET_NS // (60 * 1_000_000_000)),
        )
        budget_ns = budget.budget_min * 60 * 1_000_000_000
        if elapsed_ns > budget_ns:
            errors.append(
                (
                    f"{job['name']}: runtime {elapsed_ns / 1_000_000_000:.1f}s exceeds "
                    f"{budget.budget_min}m (80% of the {budget.timeout_min}m timeout); split or remove duplicated work"
                )
            )
    return errors


def fetch_jobs(repo: str, run_id: str, attempt: str, token: str) -> list[dict]:
    jobs: list[dict] = []
    page = 1
    while True:
        url = (
            f"https://api.github.com/repos/{repo}/actions/runs/{run_id}"
            f"/attempts/{attempt}/jobs?per_page=100&page={page}"
        )
        data = _get(url, token)
        jobs.extend(data["jobs"])
        if len(jobs) >= data["total_count"] or not data["jobs"]:
            return jobs
        page += 1


def _get(url: str, token: str, tries: int = 6) -> dict:
    req = urllib.request.Request(url)
    req.add_header("Accept", "application/vnd.github+json")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    delay = 5.0
    for i in range(tries):
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                return json.load(resp)
        except (urllib.error.URLError, TimeoutError) as exc:
            if i == tries - 1:
                raise
            print(f"job-list call failed ({exc}); retry in {delay:.0f}s", flush=True)
            time.sleep(delay)
            delay *= 2
    raise AssertionError("unreachable")


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--repo", default=_env.get(EnvKey.GITHUB_REPOSITORY, ""))
    p.add_argument("--run-id", default=_env.get(EnvKey.GITHUB_RUN_ID, ""))
    p.add_argument("--attempt", default=_env.get(EnvKey.GITHUB_RUN_ATTEMPT, "1"))
    a = p.parse_args(argv)
    token = _env.get(EnvKey.GH_TOKEN) or _env.get(EnvKey.GITHUB_TOKEN, "")
    jobs = fetch_jobs(a.repo, a.run_id, a.attempt, token)
    for j in jobs:
        print(f"  {j.get('conclusion') or j.get('status'):<16} {j['name']}")
    blocked = blocking_jobs(jobs)
    runtime_errors = runtime_violations(jobs)
    for error in runtime_errors:
        print(f"  BLOCKED runtime: {error}")
    if blocked:
        print(f"\nCI summary: {len(blocked)} job(s) blocked the gate:")
        for job in blocked:
            print(f"  BLOCKED {job.conclusion}: {job.name}")
        return 1
    if runtime_errors:
        return 1
    print("\nCI summary: all jobs succeeded or were skipped; runtime budgets passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

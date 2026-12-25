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
# Housekeeping whose `cancelled` does not block (#2489). Its repo-wide
# concurrency group keeps one pending job, so a newer run cancels this one and
# does the same sweep. Any other conclusion of it still blocks.
CANCEL_EXEMPT_JOBS = frozenset({"Cache janitor"})
# #2202 / #622: keep 20% headroom under each lint/Dylint job's hang bound.
DYLINT_JOBS = frozenset({"Lint (soldr lint)", "Dylint library tests"})
DYLINT_RUNTIME_BUDGET_NS = 20 * 60 * 1_000_000_000
JOB_RUNTIME_BUDGET_MINUTES: dict[str, tuple[int, int]] = {
    "Lint (soldr lint)": (85, 68),
    "Dylint library tests": (35, 28),
}


def blocking_jobs(jobs: list[dict]) -> list[tuple[str, str]]:
    return [
        (j["name"], j["conclusion"])
        for j in jobs
        if j.get("conclusion") in BLOCKING
        and not j["name"].startswith(EXEMPT_PREFIXES)
        and not (j["conclusion"] == "cancelled" and j["name"] in CANCEL_EXEMPT_JOBS)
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
        elapsed_ns = ((elapsed.days * 86400 + elapsed.seconds) * 1_000_000_000
                      + elapsed.microseconds * 1000)
        timeout_min, budget_min = JOB_RUNTIME_BUDGET_MINUTES.get(
            job["name"], (25, DYLINT_RUNTIME_BUDGET_NS // (60 * 1_000_000_000))
        )
        budget_ns = budget_min * 60 * 1_000_000_000
        if elapsed_ns > budget_ns:
            errors.append(
                f"{job['name']}: runtime {elapsed_ns / 1_000_000_000:.1f}s exceeds "
                f"{budget_min}m (80% of the {timeout_min}m timeout); split or remove duplicated work"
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
        for name, concl in blocked:
            print(f"  BLOCKED {concl}: {name}")
        return 1
    if runtime_errors:
        return 1
    print("\nCI summary: all jobs succeeded or were skipped; runtime budgets passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

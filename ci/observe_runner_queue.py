"""Bound queue starvation for GitHub-hosted runner jobs.

Workflow YAML supplies only a repository, run id, runner label, and expected
job names.  This helper owns GitHub API parsing, queue-age accounting, bounded
polling, and the durable step-summary diagnostic required by zccache#1541.
"""

from __future__ import annotations

import argparse
import json
import sys
import time
import urllib.error
import urllib.request
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from enum import Enum
from pathlib import Path
from typing import Protocol

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env
from ci.env_keys import EnvKey


class GitHubApiError(RuntimeError):
    """The Actions API could not provide a state that CI can diagnose."""


class QueueState(Enum):
    MISSING = "missing"
    QUEUED = "queued"
    STARTED = "started"
    COMPLETED = "completed"


@dataclass(frozen=True, slots=True)
class QueueObservation:
    """One expected job's observable scheduling state."""

    job_name: str
    configured_runner: str
    runner_labels: tuple[str, ...]
    state: QueueState
    queue_age: timedelta | None


@dataclass(frozen=True, slots=True)
class WorkflowJob:
    """One job from the Actions API.

    Timestamps stay raw until an expected job needs them, so a malformed
    unrelated job cannot fail the observer.
    """

    name: str | None
    runner_name: str | None
    runner_labels: tuple[str, ...]
    created_at: object
    started_at: object
    completed: bool


@dataclass(frozen=True, slots=True)
class JobsPage:
    total_count: int
    jobs: list[WorkflowJob]


class JsonApi(Protocol):
    def get_json(self, path: str) -> object: ...


def _parse_timestamp(value: object, field: str) -> datetime:
    if not isinstance(value, str):
        raise GitHubApiError(f"GitHub Actions response has no string {field}")
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00")).astimezone(UTC)
    except ValueError as error:
        raise GitHubApiError(
            f"GitHub Actions response has invalid {field}={value!r}"
        ) from error


def parse_workflow_job(job: object) -> WorkflowJob:
    if not isinstance(job, Mapping):
        raise GitHubApiError("GitHub Actions response has non-object job")
    name = job.get("name")
    runner_name = job.get("runner_name")
    labels = job.get("labels")
    started_at = job.get("started_at")
    completed = job.get("completed_at") is not None
    # GitHub can stamp started_at on a job no hosted runner has acquired
    # (runner_name "", status "queued"); that is still queue time.
    unacquired = "runner_name" in job and not runner_name
    if not completed and unacquired and job.get("status") != "in_progress":
        started_at = None
    return WorkflowJob(
        name=name if isinstance(name, str) else None,
        runner_name=runner_name if isinstance(runner_name, str) else None,
        runner_labels=(
            tuple(label for label in labels if isinstance(label, str))
            if isinstance(labels, list)
            else ()
        ),
        created_at=job.get("created_at"),
        started_at=started_at,
        completed=completed,
    )


def parse_jobs_page(payload: object, page: int) -> JobsPage:
    if not isinstance(payload, Mapping):
        raise GitHubApiError(f"GitHub Actions response has non-object jobs page {page}")
    raw_jobs = payload.get("jobs")
    total_count = payload.get("total_count")
    if (
        not isinstance(raw_jobs, list)
        or not all(isinstance(job, Mapping) for job in raw_jobs)
        or not isinstance(total_count, int)
    ):
        raise GitHubApiError(f"GitHub Actions response has invalid jobs page {page}")
    return JobsPage(total_count, [parse_workflow_job(job) for job in raw_jobs])


class GitHubApi:
    """Small, dependency-free GitHub REST client for workflow queue state."""

    def __init__(self, token: str) -> None:
        self._token = token

    def get_json(self, path: str) -> object:
        request = urllib.request.Request(
            f"https://api.github.com{path}",
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self._token}",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        try:
            with urllib.request.urlopen(request, timeout=20) as response:
                return json.load(response)
        except (
            urllib.error.HTTPError,
            urllib.error.URLError,
            TimeoutError,
            json.JSONDecodeError,
        ) as error:
            raise GitHubApiError(
                f"GitHub Actions API request {path} failed: {error}"
            ) from error


def fetch_workflow_jobs(
    api: JsonApi, repository: str, run_id: int
) -> list[WorkflowJob]:
    """Fetch the run's complete job list, refusing partial API output."""
    run = api.get_json(f"/repos/{repository}/actions/runs/{run_id}")
    if not isinstance(run, Mapping):
        raise GitHubApiError("GitHub Actions response has non-object run")
    jobs: list[WorkflowJob] = []
    page = 1
    while True:
        fetched = parse_jobs_page(
            api.get_json(
                f"/repos/{repository}/actions/runs/{run_id}/jobs?per_page=100&page={page}"
            ),
            page,
        )
        jobs.extend(fetched.jobs)
        if len(jobs) >= fetched.total_count:
            return jobs
        if not fetched.jobs:
            raise GitHubApiError(
                f"GitHub Actions jobs pagination ended at {len(jobs)} of declared {fetched.total_count} jobs"
            )
        page += 1


def observe_once(
    jobs: Sequence[WorkflowJob],
    expected_jobs: Sequence[str],
    *,
    now: datetime,
    configured_runner: str,
) -> list[QueueObservation]:
    """Classify expected job names without relying on mutable presentation text."""
    jobs_by_name = {job.name: job for job in jobs if job.name is not None}
    observations: list[QueueObservation] = []
    for name in expected_jobs:
        job = jobs_by_name.get(name)
        if job is None:
            observations.append(
                QueueObservation(
                    name,
                    configured_runner,
                    (),
                    QueueState.MISSING,
                    None,
                )
            )
            continue

        created = _parse_timestamp(job.created_at, f"job {name!r}.created_at")
        if job.started_at is not None:
            state = QueueState.STARTED
            queue_end = _parse_timestamp(job.started_at, f"job {name!r}.started_at")
        else:
            state = QueueState.QUEUED
            queue_end = now
        if job.completed:
            state = QueueState.COMPLETED
        observations.append(
            QueueObservation(
                name,
                configured_runner,
                job.runner_labels,
                state,
                queue_end - created,
            )
        )
    return observations


def upstream_pending(
    jobs: Sequence[WorkflowJob],
    expected_jobs: Sequence[str],
    *,
    self_runner: str | None,
) -> bool:
    """True while another job in the run is unfinished and could still gate a missing expected job.

    GitHub omits a job from the run's jobs list until its ``needs`` are met, so
    an expected job gated behind a slow barrier looks "missing" without being
    starved (#1815). The observer's own job is excluded by runner name.
    """
    for job in jobs:
        if job.name in expected_jobs or job.completed:
            continue
        if self_runner and job.runner_name == self_runner:
            continue
        return True
    return False


def queue_violations(
    observations: Sequence[QueueObservation],
    maximum: timedelta,
    *,
    missing_visible: bool = True,
) -> list[QueueObservation]:
    """Return only jobs that are still absent/queued beyond the hard bound."""
    return [
        observation
        for observation in observations
        if (
            observation.state is QueueState.QUEUED
            and observation.queue_age is not None
            and observation.queue_age >= maximum
        )
        or (observation.state is QueueState.MISSING and missing_visible)
    ]


class Verdict(Enum):
    """Observer outcome; every terminal verdict except PASS is a named failure."""

    WAIT = "wait"
    PASS = "pass"
    STARVED = "starved"
    DEADLINE_QUEUED = "deadline-expired-while-queued"
    DEADLINE_UPSTREAM = "deadline-expired-behind-upstream"


@dataclass(frozen=True, slots=True)
class Decision:
    verdict: Verdict
    offenders: list[QueueObservation]


def decide(
    observations: Sequence[QueueObservation],
    maximum: timedelta,
    *,
    missing_visible: bool,
    deadline_expired: bool,
) -> Decision:
    """Pure decision over one poll.

    A job that acquired a runner (started or completed, pass or fail) is never
    the observer's failure: the watched job reports its own conclusion.  The
    observer must exit on its own before the job ``timeout-minutes`` so that
    running out of patience is a named failure, never a ``cancelled`` run that
    is indistinguishable from a supersede (wrapper-e2e run 41507829143).
    """
    if all(
        observation.state in {QueueState.STARTED, QueueState.COMPLETED}
        for observation in observations
    ):
        return Decision(Verdict.PASS, [])
    violations = queue_violations(
        observations, maximum, missing_visible=missing_visible
    )
    if violations:
        return Decision(Verdict.STARVED, violations)
    if not deadline_expired:
        return Decision(Verdict.WAIT, [])
    pending = [
        observation
        for observation in observations
        if observation.state in {QueueState.QUEUED, QueueState.MISSING}
    ]
    if any(observation.state is QueueState.QUEUED for observation in pending):
        return Decision(Verdict.DEADLINE_QUEUED, pending)
    return Decision(Verdict.DEADLINE_UPSTREAM, pending)


def _observation_report(observation: QueueObservation) -> str:
    """One Markdown table row."""
    labels = ", ".join(observation.runner_labels) or "(not assigned)"
    age = (
        f"{int(observation.queue_age.total_seconds())}s"
        if observation.queue_age is not None
        else "not visible"
    )
    return f"| `{observation.job_name}` | `{observation.configured_runner}` | `{observation.state.value}` | {age} | {labels} |"


def render_summary(
    observations: Sequence[QueueObservation],
    *,
    repository: str | None = None,
    run_id: int | None = None,
) -> str:
    """Render a compact diagnostic suitable for both logs and step summaries."""
    lines = [
        "### Hosted runner queue observer",
        "",
        "| job | runner | state | queued age | labels |",
        "| --- | --- | --- | --- | --- |",
    ]
    if repository is not None and run_id is not None:
        lines[2:2] = [f"Workflow: `{repository}` run `{run_id}`", ""]
    lines.extend(_observation_report(observation) for observation in observations)
    return "\n".join(lines) + "\n"


def _append_summary(text: str) -> None:
    summary = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if summary:
        with Path(summary).open("a", encoding="utf-8") as handle:
            handle.write(text)


def _positive_seconds(value: str) -> int:
    parsed = int(value)
    if parsed <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return parsed


def _arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--run-id", required=True, type=int)
    parser.add_argument("--job", action="append", required=True, dest="jobs")
    parser.add_argument("--runner", required=True)
    parser.add_argument("--token", required=True)
    parser.add_argument("--max-queue-seconds", type=_positive_seconds, default=900)
    parser.add_argument(
        "--identity-visibility-grace-seconds", type=_positive_seconds, default=120
    )
    parser.add_argument("--poll-seconds", type=_positive_seconds, default=30)
    # Must stay below the observer job's timeout-minutes (60) so expiry is a
    # named failure instead of a runner-cancelled job.
    parser.add_argument("--deadline-seconds", type=_positive_seconds, default=3300)
    return parser.parse_args()


def main() -> int:
    args = _arguments()
    api = GitHubApi(args.token)
    maximum = timedelta(seconds=args.max_queue_seconds)
    visibility_deadline = time.monotonic() + args.identity_visibility_grace_seconds
    deadline = time.monotonic() + args.deadline_seconds
    while True:
        try:
            jobs = fetch_workflow_jobs(api, args.repository, args.run_id)
            observations = observe_once(
                jobs,
                args.jobs,
                now=datetime.now(UTC),
                configured_runner=args.runner,
            )
        except GitHubApiError as error:
            diagnostic = f"### Hosted runner queue observer\n\nAPI error: `{error}`\n"
            print(diagnostic, file=sys.stderr)
            _append_summary(diagnostic)
            return 1

        summary = render_summary(
            observations, repository=args.repository, run_id=args.run_id
        )
        print(summary)
        _append_summary(summary)
        missing_visible = (
            time.monotonic() >= visibility_deadline
            and not upstream_pending(
                jobs, args.jobs, self_runner=_env.get(EnvKey.RUNNER_NAME)
            )
        )
        decision = decide(
            observations,
            maximum,
            missing_visible=missing_visible,
            deadline_expired=time.monotonic() >= deadline,
        )
        if decision.verdict is Verdict.PASS:
            return 0
        if decision.verdict is not Verdict.WAIT:
            diagnostic = (
                f"Hosted runner queue observer FAILED [{decision.verdict.value}]: "
                + ", ".join(
                    f"{o.job_name} ({o.state.value})" for o in decision.offenders
                )
            )
            print(diagnostic, file=sys.stderr)
            _append_summary(f"\n**{diagnostic}**\n")
            return 1
        time.sleep(args.poll_seconds)


if __name__ == "__main__":
    raise SystemExit(main())

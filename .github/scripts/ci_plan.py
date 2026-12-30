#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner for `.github/workflows/ci.yml` (GEN-043g).

Parses raw GitHub Actions event, ref, PR action, fork identity, commit message,
and local-gate attestation verdict once inside `ci-mode`, emitting a single
typed JSON `plan` output consumed by all downstream jobs.

Standard library only; zero `os.environ` reads (all inputs via CLI arguments).
"""

# pyright: strict

from __future__ import annotations

import argparse
import json
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path

MAIN_REF = "refs/heads/main"
CI_FULL_MARKER = "[ci-full]"


class CiEventKind(Enum):
    """Supported GitHub Actions trigger events for `ci.yml`."""

    PUSH = "push"
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    MERGE_GROUP = "merge_group"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class PullRequestAction(Enum):
    """Relevant pull_request webhook actions."""

    CLOSED = "closed"
    OTHER = "other"


def parse_event_kind(raw: str) -> CiEventKind:
    cleaned = raw.strip().lower()
    for member in CiEventKind:
        if member is not CiEventKind.OTHER and member.value == cleaned:
            return member
    return CiEventKind.OTHER


def parse_pr_action(raw: str) -> PullRequestAction:
    if raw.strip().lower() == PullRequestAction.CLOSED.value:
        return PullRequestAction.CLOSED
    return PullRequestAction.OTHER


def parse_bool_flag(raw: str) -> bool:
    return raw.strip().lower() == "true"


@dataclass(frozen=True)
class CiPlanInput:
    """Normalized boundary inputs collected once in `ci-mode`."""

    event: CiEventKind
    ref: str
    pr_action: PullRequestAction
    head_repo: str
    repository: str
    head_commit_message: str
    skip_lint: bool
    pool_labels: str = ""
    pool_mode: str = ""
    lease_class: str = ""


@dataclass(frozen=True)
class CiPlan:
    """Typed Stage-1 workflow plan for `.github/workflows/ci.yml`."""

    is_main_push: bool
    lease_eligible: bool
    allow_lease: bool
    run_full: bool
    skip_lint: bool
    select_priority: bool
    queue_tests_only: bool
    run_tests: bool
    run_lint: bool
    run_dylint_libraries: bool
    run_cache_janitor: bool
    run_ci_summary: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def compute_ci_plan(inp: CiPlanInput) -> CiPlan:
    """Compute mutually-consistent job and cache decisions for `ci.yml`."""
    is_closed_pr = (
        inp.event is CiEventKind.PULL_REQUEST
        and inp.pr_action is PullRequestAction.CLOSED
    )
    is_main_push = inp.event is CiEventKind.PUSH and inp.ref.strip() == MAIN_REF

    if inp.event is CiEventKind.PULL_REQUEST_TARGET:
        lease_eligible = False
    elif inp.event is CiEventKind.PULL_REQUEST:
        head = inp.head_repo.strip().casefold()
        repo = inp.repository.strip().casefold()
        lease_eligible = bool(head and repo and head == repo)
    else:
        lease_eligible = True

    lint_lane_active = not (
        is_main_push and CI_FULL_MARKER not in inp.head_commit_message
    )
    # Only the pinned verifier can grant credit. Its merge_group verdict
    # checks the queued tree independently of the earlier PR decision.
    verified = inp.skip_lint and (
        (inp.event is CiEventKind.PULL_REQUEST and lease_eligible)
        or inp.event is CiEventKind.MERGE_GROUP
    )
    run_full = not is_closed_pr and not verified
    queue_tests_only = verified and inp.event is CiEventKind.MERGE_GROUP
    run_tests = run_full or queue_tests_only
    run_lint = run_full and lint_lane_active
    run_dylint_libraries = run_full
    run_cache_janitor = run_full and inp.event is not CiEventKind.PULL_REQUEST
    run_ci_summary = not is_closed_pr

    use_pool = (
        lease_eligible
        and inp.pool_mode.strip().casefold() != "hosted"
        and bool(inp.pool_labels.strip())
    )
    return CiPlan(
        is_main_push=is_main_push,
        lease_eligible=lease_eligible,
        allow_lease=use_pool and run_full and bool(inp.lease_class.strip()),
        select_priority=use_pool and run_tests,
        queue_tests_only=queue_tests_only,
        run_tests=run_tests,
        run_full=run_full,
        skip_lint=verified,
        run_lint=run_lint,
        run_dylint_libraries=run_dylint_libraries,
        run_cache_janitor=run_cache_janitor,
        run_ci_summary=run_ci_summary,
    )


def write_plan_output(output_path: Path, plan: CiPlan) -> None:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={plan.to_json()}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--action", default="")
    parser.add_argument("--head-repo", default="")
    parser.add_argument("--repository", default="")
    parser.add_argument("--head-commit-message", default="")
    parser.add_argument("--pool-mode", default="")
    parser.add_argument("--pool-labels", default="")
    parser.add_argument("--lease-class", default="")
    parser.add_argument("--skip-lint", default="false")
    parser.add_argument("--github-output", default="")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    plan = compute_ci_plan(
        CiPlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
            pr_action=parse_pr_action(args.action),
            head_repo=args.head_repo,
            repository=args.repository,
            head_commit_message=args.head_commit_message,
            pool_labels=args.pool_labels,
            pool_mode=args.pool_mode,
            lease_class=args.lease_class,
            skip_lint=parse_bool_flag(args.skip_lint),
        )
    )
    if args.github_output.strip():
        write_plan_output(Path(args.github_output.strip()), plan)
    print(f"ci_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

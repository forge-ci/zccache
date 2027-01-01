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
    allow_lease: bool
    run_full: bool
    queue_tests_only: bool
    run_tests: bool
    run_lint: bool
    run_dylint_libraries: bool
    run_cache_janitor: bool
    run_ci_summary: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def _lease_eligible(inp: CiPlanInput) -> bool:
    """Whether this event may use the Dell pool: every trusted, non-fork event."""
    if inp.event is CiEventKind.PULL_REQUEST_TARGET:
        return False
    if inp.event is CiEventKind.PULL_REQUEST:
        head = inp.head_repo.strip().casefold()
        repo = inp.repository.strip().casefold()
        return bool(head and repo and head == repo)
    return True


def _use_pool(inp: CiPlanInput) -> bool:
    return (
        _lease_eligible(inp)
        and inp.pool_mode.strip().casefold() != "hosted"
        and bool(inp.pool_labels.strip())
    )


def _attested(inp: CiPlanInput) -> bool:
    """Whether the pinned verifier's verdict may skip the hosted lint.

    Only the verifier can grant credit. Its merge_group verdict checks the
    queued tree independently of the earlier PR decision.
    """
    return inp.skip_lint and (
        (inp.event is CiEventKind.PULL_REQUEST and _lease_eligible(inp))
        or inp.event is CiEventKind.MERGE_GROUP
    )


@dataclass(frozen=True)
class CiModeOutputs:
    """Flat step outputs beside the plan.

    No downstream job reads these from the plan, so they are not `CiPlan`
    fields (GEN-043f). `select_priority` gates a later step of `ci-mode`;
    `skip_lint` is the job output GATE-008 looks for in the `lint` gate.
    """

    select_priority: bool
    skip_lint: bool


def compute_mode_outputs(inp: CiPlanInput, plan: CiPlan) -> CiModeOutputs:
    return CiModeOutputs(
        select_priority=_use_pool(inp) and plan.run_tests,
        skip_lint=_attested(inp),
    )


def compute_ci_plan(inp: CiPlanInput) -> CiPlan:
    """Compute mutually-consistent job and cache decisions for `ci.yml`."""
    is_closed_pr = (
        inp.event is CiEventKind.PULL_REQUEST
        and inp.pr_action is PullRequestAction.CLOSED
    )
    is_main_push = inp.event is CiEventKind.PUSH and inp.ref.strip() == MAIN_REF

    lint_lane_active = not (
        is_main_push and CI_FULL_MARKER not in inp.head_commit_message
    )
    skip_lint = _attested(inp)
    run_full = not is_closed_pr and not skip_lint
    queue_tests_only = skip_lint and inp.event is CiEventKind.MERGE_GROUP
    run_tests = run_full or queue_tests_only
    run_lint = run_full and lint_lane_active
    run_dylint_libraries = run_full
    run_cache_janitor = run_full and inp.event is not CiEventKind.PULL_REQUEST
    run_ci_summary = not is_closed_pr

    return CiPlan(
        is_main_push=is_main_push,
        allow_lease=_use_pool(inp) and run_full and bool(inp.lease_class.strip()),
        queue_tests_only=queue_tests_only,
        run_tests=run_tests,
        run_full=run_full,
        run_lint=run_lint,
        run_dylint_libraries=run_dylint_libraries,
        run_cache_janitor=run_cache_janitor,
        run_ci_summary=run_ci_summary,
    )


def write_plan_output(output_path: Path, plan: CiPlan, mode: CiModeOutputs) -> None:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={plan.to_json()}\n")
        handle.write(f"select_priority={json.dumps(mode.select_priority)}\n")
        handle.write(f"skip_lint={json.dumps(mode.skip_lint)}\n")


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
    inp = CiPlanInput(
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
    plan = compute_ci_plan(inp)
    if args.github_output.strip():
        write_plan_output(
            Path(args.github_output.strip()),
            plan,
            compute_mode_outputs(inp, plan),
        )
    print(f"ci_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

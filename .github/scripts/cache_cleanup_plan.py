#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner for `.github/workflows/cache-cleanup.yml` (GEN-043g).

Evaluates main-branch and workflow_run producer gating plus manual dry-run mode
once at the boundary and emits a single typed JSON `CacheCleanupPlan`.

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
MAIN_BRANCH = "main"


class CleanupEventKind(Enum):
    """Trigger events supported by `cache-cleanup.yml`."""

    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    WORKFLOW_RUN = "workflow_run"
    PUSH = "push"
    OTHER = "other"


def parse_event_kind(raw: str) -> CleanupEventKind:
    cleaned = raw.strip().lower()
    for member in CleanupEventKind:
        if member is not CleanupEventKind.OTHER and member.value == cleaned:
            return member
    return CleanupEventKind.OTHER


def parse_bool_flag(raw: str) -> bool:
    return raw.strip().lower() == "true"


@dataclass(frozen=True)
class CacheCleanupPlanInput:
    """Normalized boundary inputs for `cache-cleanup.yml`."""

    event: CleanupEventKind
    ref: str
    workflow_run_head_branch: str
    workflow_run_event: CleanupEventKind
    dry_run_input: bool


@dataclass(frozen=True)
class CacheCleanupPlan:
    """Typed Stage-1 workflow plan for `.github/workflows/cache-cleanup.yml`."""

    run_cleanup: bool
    dry_run: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def compute_cache_cleanup_plan(inp: CacheCleanupPlanInput) -> CacheCleanupPlan:
    """Keep automated cache retention scoped to main pushes, schedule, or dispatch."""
    on_main = inp.ref.strip() == MAIN_REF
    workflow_run_ok = (
        inp.event is not CleanupEventKind.WORKFLOW_RUN
        or (
            inp.workflow_run_head_branch.strip() == MAIN_BRANCH
            and inp.workflow_run_event is CleanupEventKind.PUSH
        )
    )
    run_cleanup = on_main and workflow_run_ok
    dry_run = inp.event is CleanupEventKind.WORKFLOW_DISPATCH and inp.dry_run_input
    return CacheCleanupPlan(run_cleanup=run_cleanup, dry_run=dry_run)


def write_plan_output(output_path: Path, plan: CacheCleanupPlan) -> None:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={plan.to_json()}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--workflow-run-head-branch", default="")
    parser.add_argument("--workflow-run-event", default="")
    parser.add_argument("--dry-run", default="false")
    parser.add_argument("--github-output", default="")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    plan = compute_cache_cleanup_plan(
        CacheCleanupPlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
            workflow_run_head_branch=args.workflow_run_head_branch,
            workflow_run_event=parse_event_kind(args.workflow_run_event),
            dry_run_input=parse_bool_flag(args.dry_run),
        )
    )
    if args.github_output.strip():
        write_plan_output(Path(args.github_output.strip()), plan)
    print(f"cache_cleanup_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

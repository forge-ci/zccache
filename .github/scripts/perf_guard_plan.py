#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner for `.github/workflows/perf-guard.yml` (GEN-043g).

Evaluates main-push cache permission, benchmark lane enablement, and main-red
notification eligibility once at the boundary.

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


class PerfGuardEventKind(Enum):
    """Trigger events supported by `perf-guard.yml`."""

    PUSH = "push"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


def parse_event_kind(raw: str) -> PerfGuardEventKind:
    cleaned = raw.strip().lower()
    for member in PerfGuardEventKind:
        if member is not PerfGuardEventKind.OTHER and member.value == cleaned:
            return member
    return PerfGuardEventKind.OTHER


@dataclass(frozen=True)
class PerfGuardPlanInput:
    """Normalized boundary inputs for `perf-guard.yml`."""

    event: PerfGuardEventKind
    ref: str


@dataclass(frozen=True)
class PerfGuardPlan:
    """Typed Stage-1 workflow plan for `.github/workflows/perf-guard.yml`."""

    is_main_push: bool
    run_benchmark: bool
    run_main_red_notify: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def compute_perf_guard_plan(inp: PerfGuardPlanInput) -> PerfGuardPlan:
    """Compute main-push, benchmark lane, and notifier booleans."""
    on_main = inp.ref.strip() == MAIN_REF
    is_main_push = inp.event is PerfGuardEventKind.PUSH and on_main
    run_benchmark = on_main or inp.event is PerfGuardEventKind.WORKFLOW_DISPATCH
    run_main_red_notify = (
        on_main and inp.event is not PerfGuardEventKind.WORKFLOW_DISPATCH
    )
    return PerfGuardPlan(
        is_main_push=is_main_push,
        run_benchmark=run_benchmark,
        run_main_red_notify=run_main_red_notify,
    )


def write_plan_output(output_path: Path, plan: PerfGuardPlan) -> None:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={plan.to_json()}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--github-output", default="")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    plan = compute_perf_guard_plan(
        PerfGuardPlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
        )
    )
    if args.github_output.strip():
        write_plan_output(Path(args.github_output.strip()), plan)
    print(f"perf_guard_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

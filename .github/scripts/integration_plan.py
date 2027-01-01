#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner for `.github/workflows/integration.yml` (GEN-043g).

Evaluates main-push cache permission, ignored/stress suite enablement, and
main-red notification eligibility once at the boundary.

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


class IntegrationEventKind(Enum):
    """Trigger events supported by `integration.yml`."""

    PUSH = "push"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


def parse_event_kind(raw: str) -> IntegrationEventKind:
    cleaned = raw.strip().lower()
    for member in IntegrationEventKind:
        if member is not IntegrationEventKind.OTHER and member.value == cleaned:
            return member
    return IntegrationEventKind.OTHER


@dataclass(frozen=True)
class IntegrationPlanInput:
    """Normalized boundary inputs for `integration.yml`."""

    event: IntegrationEventKind
    ref: str


@dataclass(frozen=True)
class IntegrationPlan:
    """Typed Stage-1 workflow plan for `.github/workflows/integration.yml`."""

    is_main_push: bool
    run_ignored_suite: bool
    run_main_red_notify: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def compute_integration_plan(inp: IntegrationPlanInput) -> IntegrationPlan:
    """Compute main-push, ignored/stress suite, and notifier booleans."""
    on_main = inp.ref.strip() == MAIN_REF
    is_main_push = inp.event is IntegrationEventKind.PUSH and on_main
    run_ignored_suite = inp.event in (
        IntegrationEventKind.SCHEDULE,
        IntegrationEventKind.WORKFLOW_DISPATCH,
    )
    run_main_red_notify = (
        on_main and inp.event is not IntegrationEventKind.WORKFLOW_DISPATCH
    )
    return IntegrationPlan(
        is_main_push=is_main_push,
        run_ignored_suite=run_ignored_suite,
        run_main_red_notify=run_main_red_notify,
    )


def write_plan_output(output_path: Path, plan: IntegrationPlan) -> None:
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
    plan = compute_integration_plan(
        IntegrationPlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
        )
    )
    if args.github_output.strip():
        write_plan_output(Path(args.github_output.strip()), plan)
    print(f"integration_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

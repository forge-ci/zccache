#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner for `.github/workflows/benchmark-stats.yml` (GEN-043g).

Evaluates `workflow_dispatch` vs `schedule`, `inputs.docker-campaign`, and
default-branch publish eligibility once at the boundary.

Standard library only; zero `os.environ` reads (all inputs via CLI arguments).
"""

# pyright: strict

from __future__ import annotations

import argparse
import json
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path


class BenchmarkEventKind(Enum):
    """Trigger events supported by `benchmark-stats.yml`."""

    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


def parse_event_kind(raw: str) -> BenchmarkEventKind:
    cleaned = raw.strip().lower()
    for member in BenchmarkEventKind:
        if member is not BenchmarkEventKind.OTHER and member.value == cleaned:
            return member
    return BenchmarkEventKind.OTHER


def parse_bool_flag(raw: str) -> bool:
    return raw.strip().lower() == "true"


@dataclass(frozen=True)
class BenchmarkStatsPlanInput:
    """Normalized boundary inputs for `benchmark-stats.yml`."""

    event: BenchmarkEventKind
    ref: str
    default_branch: str
    docker_campaign: bool


@dataclass(frozen=True)
class BenchmarkStatsPlan:
    """Typed Stage-1 workflow plan for `.github/workflows/benchmark-stats.yml`."""

    run_benchmark: bool
    publish_stats: bool
    run_docker_campaign: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def compute_benchmark_stats_plan(inp: BenchmarkStatsPlanInput) -> BenchmarkStatsPlan:
    """Compute benchmark, publishing, and Docker campaign lane booleans."""
    run_docker_campaign = (
        inp.event is BenchmarkEventKind.WORKFLOW_DISPATCH and inp.docker_campaign
    )
    run_benchmark = not inp.docker_campaign
    branch = inp.default_branch.strip()
    is_default_branch = bool(branch and inp.ref.strip() == f"refs/heads/{branch}")
    publish_stats = run_benchmark and is_default_branch
    return BenchmarkStatsPlan(
        run_benchmark=run_benchmark,
        publish_stats=publish_stats,
        run_docker_campaign=run_docker_campaign,
    )


def write_plan_output(output_path: Path, plan: BenchmarkStatsPlan) -> None:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={plan.to_json()}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--default-branch", required=True)
    parser.add_argument("--docker-campaign", default="false")
    parser.add_argument("--github-output", default="")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    plan = compute_benchmark_stats_plan(
        BenchmarkStatsPlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
            default_branch=args.default_branch,
            docker_campaign=parse_bool_flag(args.docker_campaign),
        )
    )
    if args.github_output.strip():
        write_plan_output(Path(args.github_output.strip()), plan)
    print(f"benchmark_stats_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

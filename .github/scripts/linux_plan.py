#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner for `.github/workflows/ci-linux.yml` (GEN-043g).

Computes lane enablement (`reuse-shadow`, `arm`, `x86-musl`, `arm-musl`) and
the resolved runner JSON string once inside `pool`, replacing the 18-operator
YAML output expression and downstream raw event/ref checks.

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
HOSTED_LINUX_JSON = '"ubuntu-latest"'


class LinuxEventKind(Enum):
    """Trigger events observable inside `ci-linux.yml` (direct or via `workflow_call`)."""

    PUSH = "push"
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    MERGE_GROUP = "merge_group"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    WORKFLOW_RUN = "workflow_run"
    OTHER = "other"


class PoolMode(Enum):
    """Forge pool mode override (`vars.FORGE_POOL_MODE`)."""

    HOSTED = "hosted"
    DEFAULT = "default"


def parse_event_kind(raw: str) -> LinuxEventKind:
    cleaned = raw.strip().lower()
    for member in LinuxEventKind:
        if member is not LinuxEventKind.OTHER and member.value == cleaned:
            return member
    return LinuxEventKind.OTHER


def parse_pool_mode(raw: str) -> PoolMode:
    if raw.strip().lower() == PoolMode.HOSTED.value:
        return PoolMode.HOSTED
    return PoolMode.DEFAULT


def parse_bool_flag(raw: str) -> bool:
    return raw.strip().lower() == "true"


@dataclass(frozen=True)
class LinuxPlanInput:
    """Normalized boundary inputs collected once in `ci-linux.yml:pool`."""

    event: LinuxEventKind
    ref: str
    pool_mode: PoolMode
    pool_labels: str
    priority_runner: str
    pool_unavailable: bool
    repository: str
    pr_head_repo: str
    workflow_run_head_repo: str


@dataclass(frozen=True)
class LinuxPlan:
    """Typed Stage-1 workflow plan for `.github/workflows/ci-linux.yml`."""

    run_reuse_shadow: bool
    run_arm: bool
    run_musl_cross: bool
    runs_on_json: str

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


def _is_pool_eligible(inp: LinuxPlanInput) -> bool:
    if inp.pool_mode is PoolMode.HOSTED:
        return False
    if not inp.pool_labels.strip() or inp.pool_unavailable:
        return False
    if inp.event is LinuxEventKind.PULL_REQUEST_TARGET:
        return False
    repo = inp.repository.strip().casefold()
    if inp.event is LinuxEventKind.PULL_REQUEST:
        return bool(repo and inp.pr_head_repo.strip().casefold() == repo)
    if inp.event is LinuxEventKind.WORKFLOW_RUN:
        return bool(repo and inp.workflow_run_head_repo.strip().casefold() == repo)
    return True


def compute_linux_plan(inp: LinuxPlanInput) -> LinuxPlan:
    """Compute lane gates and resolved runner labels for `ci-linux.yml`."""
    is_main_push = inp.event is LinuxEventKind.PUSH and inp.ref.strip() == MAIN_REF
    run_arm = inp.event is LinuxEventKind.WORKFLOW_DISPATCH
    run_musl_cross = inp.event not in (
        LinuxEventKind.PULL_REQUEST,
        LinuxEventKind.MERGE_GROUP,
    )
    if _is_pool_eligible(inp):
        runs_on_json = inp.priority_runner.strip() or inp.pool_labels.strip()
    else:
        runs_on_json = HOSTED_LINUX_JSON
    return LinuxPlan(
        run_reuse_shadow=is_main_push,
        run_arm=run_arm,
        run_musl_cross=run_musl_cross,
        runs_on_json=runs_on_json,
    )


def write_plan_output(output_path: Path, plan: LinuxPlan) -> None:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with output_path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={plan.to_json()}\n")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--ref", required=True)
    parser.add_argument("--pool-mode", default="")
    parser.add_argument("--pool-labels", default="")
    parser.add_argument("--priority-runner", default="")
    parser.add_argument("--pool-unavailable", default="false")
    parser.add_argument("--repository", default="")
    parser.add_argument("--pr-head-repo", default="")
    parser.add_argument("--workflow-run-head-repo", default="")
    parser.add_argument("--github-output", default="")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    plan = compute_linux_plan(
        LinuxPlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
            pool_mode=parse_pool_mode(args.pool_mode),
            pool_labels=args.pool_labels,
            priority_runner=args.priority_runner,
            pool_unavailable=parse_bool_flag(args.pool_unavailable),
            repository=args.repository,
            pr_head_repo=args.pr_head_repo,
            workflow_run_head_repo=args.workflow_run_head_repo,
        )
    )
    if args.github_output.strip():
        write_plan_output(Path(args.github_output.strip()), plan)
    print(f"linux_plan: {plan.to_json()}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

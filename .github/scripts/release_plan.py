#!/usr/bin/env python3
"""Stage-1 typed JSON workflow planner and gate evaluator for `auto-release.yml` (GEN-043g).

Provides two subcommands:
1. `plan` — runs in `preflight` and emits a single typed JSON `ReleasePlan`
   output containing resolved refs, main-push cache flag, dry-run flag, and
   registry publish decisions.
2. `gate` — runs in thin `forge-quick` gate jobs (`pre-publish-gate`,
   `post-release-gate`, `publish-pypi-gate`, `publish-crates-gate`) using
   `toJSON(needs)` and `needs.preflight.outputs.plan` to emit single-boolean
   typed JSON gate plans so every downstream job uses canonical Stage-2 gates.

Standard library only; zero `os.environ` reads (all inputs via CLI arguments).
"""

# pyright: strict

from __future__ import annotations

import argparse
import json
from collections.abc import Mapping
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path
from typing import cast

MAIN_REF = "refs/heads/main"


class ReleaseEventKind(Enum):
    """Trigger events supported by `auto-release.yml`."""

    PUSH = "push"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class JobResult(Enum):
    """GitHub Actions job conclusion values from `toJSON(needs)`."""

    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    MISSING = "missing"


class GateStage(Enum):
    """Typed release gate stages in `auto-release.yml`."""

    PRE_PUBLISH = "pre-publish"
    POST_RELEASE = "post-release"
    PUBLISH_PYPI = "publish-pypi"
    PUBLISH_CRATES = "publish-crates"


def parse_event_kind(raw: str) -> ReleaseEventKind:
    cleaned = raw.strip().lower()
    for member in ReleaseEventKind:
        if member is not ReleaseEventKind.OTHER and member.value == cleaned:
            return member
    return ReleaseEventKind.OTHER


def parse_job_result(raw: object) -> JobResult:
    if not isinstance(raw, str):
        return JobResult.MISSING
    cleaned = raw.strip().lower()
    for member in JobResult:
        if member is not JobResult.MISSING and member.value == cleaned:
            return member
    return JobResult.MISSING


def parse_gate_stage(raw: str) -> GateStage:
    cleaned = raw.strip().lower()
    for member in GateStage:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown release gate stage: {raw!r}")


def parse_bool_flag(raw: object) -> bool:
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, str):
        return raw.strip().lower() == "true"
    return False


@dataclass(frozen=True)
class ReleasePlanInput:
    """Boundary inputs collected once inside `preflight`."""

    event: ReleaseEventKind
    ref: str
    dry_run: bool
    checkout_ref: str
    release_tag: str
    version: str
    pypi_complete: bool
    crates_complete: bool


@dataclass(frozen=True)
class ReleasePlan:
    """Typed Stage-1 plan emitted by `preflight` in `auto-release.yml`."""

    checkout_ref: str
    release_tag: str
    version: str
    is_main_push: bool
    should_publish_github_release: bool
    run_pypi_packaging: bool
    should_publish_pypi: bool
    should_publish_crates: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


@dataclass(frozen=True)
class PrePublishGatePlan:
    """Typed gate decision emitted by `pre-publish-gate`."""

    allow_publish_release: bool
    checkout_ref: str
    release_tag: str
    version: str
    should_publish_github_release: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


@dataclass(frozen=True)
class PostReleaseGatePlan:
    """Typed gate decision emitted by `post-release-gate`."""

    allow_build_wheels: bool
    checkout_ref: str

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


@dataclass(frozen=True)
class PublishPypiGatePlan:
    """Typed gate decision emitted by `publish-pypi-gate`."""

    allow_publish_pypi: bool
    checkout_ref: str
    version: str

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


@dataclass(frozen=True)
class PublishCratesGatePlan:
    """Typed gate decision emitted by `publish-crates-gate`."""

    allow_publish_crates: bool
    checkout_ref: str
    is_main_push: bool

    def to_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), sort_keys=True)


@dataclass(frozen=True)
class NeedStatus:
    """Single job result parsed from `toJSON(needs)`."""

    job_id: str
    result: JobResult


@dataclass(frozen=True)
class ParsedNeeds:
    """Typed view over `toJSON(needs)`."""

    entries: tuple[NeedStatus, ...] = ()

    def result(self, job_id: str) -> JobResult:
        for entry in self.entries:
            if entry.job_id == job_id:
                return entry.result
        return JobResult.MISSING

    def any_cancelled(self) -> bool:
        return any(entry.result is JobResult.CANCELLED for entry in self.entries)


def parse_needs_json(raw: str) -> ParsedNeeds:
    parsed: object = json.loads(raw) if raw.strip() else {}
    if not isinstance(parsed, Mapping):
        return ParsedNeeds()
    entries: list[NeedStatus] = []
    for job_id, payload in cast(Mapping[object, object], parsed).items():
        if not isinstance(job_id, str) or not isinstance(payload, Mapping):
            continue
        res = parse_job_result(cast(Mapping[object, object], payload).get("result"))
        entries.append(NeedStatus(job_id=job_id, result=res))
    return ParsedNeeds(tuple(entries))


def parse_release_plan_json(raw: str) -> ReleasePlan:
    parsed: object = json.loads(raw) if raw.strip() else {}
    data = cast(Mapping[str, object], parsed) if isinstance(parsed, Mapping) else {}
    return ReleasePlan(
        checkout_ref=str(data.get("checkout_ref", "")),
        release_tag=str(data.get("release_tag", "")),
        version=str(data.get("version", "")),
        is_main_push=parse_bool_flag(data.get("is_main_push", False)),
        should_publish_github_release=parse_bool_flag(
            data.get("should_publish_github_release", False)
        ),
        run_pypi_packaging=parse_bool_flag(data.get("run_pypi_packaging", False)),
        should_publish_pypi=parse_bool_flag(data.get("should_publish_pypi", False)),
        should_publish_crates=parse_bool_flag(data.get("should_publish_crates", False)),
    )


def compute_release_plan(inp: ReleasePlanInput) -> ReleasePlan:
    """Compute all release decisions from preflight metadata and inputs."""
    is_main_push = inp.event is ReleaseEventKind.PUSH and inp.ref.strip() == MAIN_REF
    run_pypi_packaging = not inp.pypi_complete
    return ReleasePlan(
        checkout_ref=inp.checkout_ref.strip(),
        release_tag=inp.release_tag.strip(),
        version=inp.version.strip(),
        is_main_push=is_main_push,
        should_publish_github_release=not inp.dry_run,
        run_pypi_packaging=run_pypi_packaging,
        should_publish_pypi=(not inp.dry_run) and (not inp.pypi_complete),
        should_publish_crates=(not inp.dry_run) and (not inp.crates_complete),
    )


def evaluate_pre_publish_gate(
    needs: ParsedNeeds, plan: ReleasePlan
) -> PrePublishGatePlan:
    """Allow `publish-release` iff all build prerequisites passed and none cancelled."""
    sdist = needs.result("build-sdist")
    allowed = (
        (not needs.any_cancelled())
        and needs.result("preflight") is JobResult.SUCCESS
        and needs.result("build") is JobResult.SUCCESS
        and needs.result("macos-release-gate") is JobResult.SUCCESS
        and needs.result("windows-release-gate") is JobResult.SUCCESS
        and needs.result("windows-arm-release-gate") is JobResult.SUCCESS
        and needs.result("lint-release-gate") is JobResult.SUCCESS
        and sdist in (JobResult.SUCCESS, JobResult.SKIPPED)
    )
    return PrePublishGatePlan(
        allow_publish_release=allowed,
        checkout_ref=plan.checkout_ref,
        release_tag=plan.release_tag,
        version=plan.version,
        should_publish_github_release=plan.should_publish_github_release,
    )


def evaluate_post_release_gate(
    needs: ParsedNeeds, plan: ReleasePlan
) -> PostReleaseGatePlan:
    """Allow `build-wheels` iff `preflight`, `build`, and `publish-release` succeeded and PyPI needs packaging."""
    allowed = (
        (not needs.any_cancelled())
        and needs.result("preflight") is JobResult.SUCCESS
        and needs.result("build") is JobResult.SUCCESS
        and needs.result("publish-release") is JobResult.SUCCESS
        and plan.run_pypi_packaging
    )
    return PostReleaseGatePlan(
        allow_build_wheels=allowed,
        checkout_ref=plan.checkout_ref,
    )


def evaluate_publish_pypi_gate(
    needs: ParsedNeeds, plan: ReleasePlan
) -> PublishPypiGatePlan:
    """Allow `publish-pypi` iff all artifact/smoke prerequisites succeeded and PyPI publish is active."""
    allowed = (
        (not needs.any_cancelled())
        and plan.should_publish_pypi
        and needs.result("preflight") is JobResult.SUCCESS
        and needs.result("publish-release") is JobResult.SUCCESS
        and needs.result("build-wheels") is JobResult.SUCCESS
        and needs.result("test-wheels") is JobResult.SUCCESS
        and needs.result("build-sdist") is JobResult.SUCCESS
    )
    return PublishPypiGatePlan(
        allow_publish_pypi=allowed,
        checkout_ref=plan.checkout_ref,
        version=plan.version,
    )


def evaluate_publish_crates_gate(
    needs: ParsedNeeds, plan: ReleasePlan
) -> PublishCratesGatePlan:
    """Allow `publish-crates` iff preflight + release succeeded and crates publish is active.

    Deliberately independent of `publish-pypi.result` so a PyPI quota or upload
    failure does not block the independent Rust crate publish while preserving
    publish ordering.
    """
    allowed = (
        (not needs.any_cancelled())
        and plan.should_publish_crates
        and needs.result("preflight") is JobResult.SUCCESS
        and needs.result("publish-release") is JobResult.SUCCESS
    )
    return PublishCratesGatePlan(
        allow_publish_crates=allowed,
        checkout_ref=plan.checkout_ref,
        is_main_push=plan.is_main_push,
    )


def _write_plan(output_path: str, payload_json: str) -> None:
    if not output_path.strip():
        return
    path = Path(output_path.strip())
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        handle.write(f"plan={payload_json}\n")


def _run_plan(args: argparse.Namespace) -> int:
    plan = compute_release_plan(
        ReleasePlanInput(
            event=parse_event_kind(args.event_name),
            ref=args.ref,
            dry_run=parse_bool_flag(args.dry_run),
            checkout_ref=args.checkout_ref,
            release_tag=args.release_tag,
            version=args.version,
            pypi_complete=parse_bool_flag(args.pypi_complete),
            crates_complete=parse_bool_flag(args.crates_complete),
        )
    )
    payload = plan.to_json()
    _write_plan(args.github_output, payload)
    print(f"release_plan (plan): {payload}")
    return 0


def _run_gate(args: argparse.Namespace) -> int:
    stage = parse_gate_stage(args.stage)
    needs = parse_needs_json(args.needs_json)
    plan = parse_release_plan_json(args.plan_json)
    if stage is GateStage.PRE_PUBLISH:
        payload = evaluate_pre_publish_gate(needs, plan).to_json()
    elif stage is GateStage.POST_RELEASE:
        payload = evaluate_post_release_gate(needs, plan).to_json()
    elif stage is GateStage.PUBLISH_PYPI:
        payload = evaluate_publish_pypi_gate(needs, plan).to_json()
    else:
        payload = evaluate_publish_crates_gate(needs, plan).to_json()
    _write_plan(args.github_output, payload)
    print(f"release_plan (gate/{stage.value}): {payload}")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_plan = sub.add_parser("plan", help="emit Stage-1 ReleasePlan JSON")
    p_plan.add_argument("--event-name", required=True)
    p_plan.add_argument("--ref", required=True)
    p_plan.add_argument("--dry-run", default="false")
    p_plan.add_argument("--checkout-ref", required=True)
    p_plan.add_argument("--release-tag", required=True)
    p_plan.add_argument("--version", required=True)
    p_plan.add_argument("--pypi-complete", default="false")
    p_plan.add_argument("--crates-complete", default="false")
    p_plan.add_argument("--github-output", default="")

    p_gate = sub.add_parser("gate", help="emit typed release gate JSON")
    p_gate.add_argument("--stage", required=True)
    p_gate.add_argument("--needs-json", required=True)
    p_gate.add_argument("--plan-json", default="{}")
    p_gate.add_argument("--github-output", default="")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "plan":
        return _run_plan(args)
    return _run_gate(args)


if __name__ == "__main__":
    raise SystemExit(main())

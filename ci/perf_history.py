"""Audit performance threshold history and enforce ratchet evidence."""

from __future__ import annotations

import argparse
import json
import subprocess
from collections.abc import Iterator
from dataclasses import dataclass, fields, replace
from pathlib import Path

TRACKED_PATHS = (
    ".github/workflows/perf-rust-cluster.yml",
    "PERF.md",
    "ci/perf_local.py",
    "ci/perf_thresholds.json",
    # #1773: hosted Perf Guard's release-profile ratio floors get the same
    # git-log provenance trail as the local Docker matrix's thresholds.
    "ci/perf_guard.py",
    "ci/perf_floor.py",
)
RELAXATION_KEYS = (
    "minimum_speedup",
    "maximum_warm_ms",
    "maximum_staged_overhead_ms",
    "WARM_RATIO_FLOORS",
)


@dataclass(frozen=True, slots=True)
class HistoryCommit:
    """One commit that touched a threshold or provenance surface."""

    commit: str
    subject: str
    paths: tuple[str, ...] = ()
    threshold_lines: tuple[str, ...] = ()


@dataclass(frozen=True, slots=True)
class Threshold:
    """One numeric manifest entry, named by its dotted path."""

    path: str
    value: int | float


@dataclass(frozen=True, slots=True)
class ThresholdManifest:
    thresholds: tuple[Threshold, ...]


@dataclass(frozen=True, slots=True)
class Relaxation:
    path: str
    old: int | float
    new: int | float


@dataclass(frozen=True, slots=True)
class RelaxationEvidence:
    """Free-form justification; only its presence is checked."""

    issue: object
    samples: object
    rationale: object

    def missing(self) -> list[str]:
        names: list[str] = []
        if not self.issue:
            names.append("issue")
        if not self.samples:
            names.append("samples")
        if not self.rationale:
            names.append("rationale")
        return names


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).stdout


def history_inventory(repo: Path) -> list[HistoryCommit]:
    """Return every commit touching the threshold/provenance surfaces."""
    raw = _git(repo, "log", "--format=%H%x00%s", "--name-only", "--", *TRACKED_PATHS)
    commits: list[HistoryCommit] = []
    for line in raw.splitlines():
        if "\x00" in line:
            commit, subject = line.split("\x00", 1)
            commits.append(HistoryCommit(commit=commit, subject=subject))
        elif commits and line in TRACKED_PATHS and line not in commits[-1].paths:
            commits[-1] = replace(commits[-1], paths=(*commits[-1].paths, line))
    return [
        replace(commit, threshold_lines=_threshold_lines(repo, commit))
        for commit in commits
    ]


def _threshold_lines(repo: Path, commit: HistoryCommit) -> tuple[str, ...]:
    patch = _git(
        repo, "show", "--format=", "--unified=0", commit.commit, "--", *commit.paths
    )
    return tuple(
        line
        for line in patch.splitlines()
        if line[:1] in "+-"
        and not line.startswith(("+++", "---"))
        and any(key in line for key in RELAXATION_KEYS)
    )


def curated_entries(path: Path) -> list[dict[str, object]]:
    """Hand-recorded entries (no `commit`) in an existing inventory file.

    The file is a regenerated git-log inventory, but sample provenance for a
    threshold change (#1807) is recorded next to it and must survive a
    regeneration, so those entries are carried over ahead of the commits.
    """
    try:
        existing = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    if not isinstance(existing, list):
        return []
    return [
        entry for entry in existing if isinstance(entry, dict) and "commit" not in entry
    ]


def _flatten(payload: object, prefix: str = "") -> Iterator[Threshold]:
    if isinstance(payload, dict):
        for key, value in payload.items():
            yield from _flatten(value, f"{prefix}.{key}" if prefix else key)
    elif isinstance(payload, (int, float)) and not isinstance(payload, bool):
        yield Threshold(path=prefix, value=payload)


def parse_manifest(text: str) -> ThresholdManifest:
    """Read a JSON manifest; anything but a number is not a threshold."""
    return ThresholdManifest(thresholds=tuple(_flatten(json.loads(text))))


def parse_evidence(text: str) -> RelaxationEvidence | None:
    """Read a JSON evidence object, or None if the document is not one."""
    payload: object = json.loads(text)
    if not isinstance(payload, dict):
        return None
    return RelaxationEvidence(
        issue=payload.get("issue"),
        samples=payload.get("samples"),
        rationale=payload.get("rationale"),
    )


def manifest_relaxations(
    old: ThresholdManifest, new: ThresholdManifest
) -> list[Relaxation]:
    """Identify changes that make timing acceptance less strict."""
    old_values = {threshold.path: threshold.value for threshold in old.thresholds}
    new_values = {threshold.path: threshold.value for threshold in new.thresholds}
    relaxations: list[Relaxation] = []
    for key in sorted(old_values.keys() & new_values.keys()):
        before, after = old_values[key], new_values[key]
        is_floor = key.endswith("minimum_speedup")
        is_ceiling = "maximum_warm_ms" in key or "maximum_staged_overhead_ms" in key
        if (is_floor and after < before) or (is_ceiling and after > before):
            relaxations.append(Relaxation(path=key, old=before, new=after))
    return relaxations


def validate_ratchet(
    old: ThresholdManifest,
    new: ThresholdManifest,
    evidence: RelaxationEvidence | None,
) -> list[str]:
    """Return violations for an unexplained threshold relaxation."""
    if not manifest_relaxations(old, new):
        return []
    if evidence is None:
        return ["threshold relaxation requires an evidence object"]
    missing = evidence.missing()
    if missing:
        return [f"threshold relaxation evidence missing: {', '.join(missing)}"]
    return []


def _json_default(value: object) -> object:
    if isinstance(value, HistoryCommit):
        return {field.name: getattr(value, field.name) for field in fields(value)}
    raise TypeError(f"{type(value).__name__} is not JSON serializable")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path.cwd())
    parser.add_argument("--output", type=Path)
    parser.add_argument(
        "--old", type=Path, help="old threshold manifest for ratchet checking"
    )
    parser.add_argument(
        "--new", type=Path, help="new threshold manifest for ratchet checking"
    )
    parser.add_argument(
        "--evidence", type=Path, help="JSON evidence for an intentional relaxation"
    )
    args = parser.parse_args()
    if args.old or args.new:
        if not args.old or not args.new:
            parser.error("--old and --new must be supplied together")
        old = parse_manifest(args.old.read_text(encoding="utf-8"))
        new = parse_manifest(args.new.read_text(encoding="utf-8"))
        evidence = (
            parse_evidence(args.evidence.read_text(encoding="utf-8"))
            if args.evidence
            else None
        )
        violations = validate_ratchet(old, new, evidence)
        for violation in violations:
            print(f"RATCHET FAIL: {violation}")
        return 1 if violations else 0
    commits = history_inventory(args.repo)
    curated = curated_entries(args.output) if args.output else []
    rendered = (
        json.dumps(
            [*curated, *commits],
            indent=2,
            sort_keys=True,
            default=_json_default,
        )
        + "\n"
    )
    if args.output:
        args.output.write_text(rendered, encoding="utf-8")
    else:
        print(rendered, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

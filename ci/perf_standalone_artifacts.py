"""Artifact validation and host-side publication for standalone campaigns."""

from __future__ import annotations

import re
import tempfile
from dataclasses import fields
from pathlib import Path

from ci.perf_guard_records import AttemptPolicy
from ci.perf_records import JsonObject, dump_record, parse_json_object, to_json
from ci.perf_standalone_records import (
    CachePhase,
    CacheTelemetry,
    CacheTelemetryRow,
    CampaignIdentity,
    SampleArtifacts,
    SampleInfrastructure,
    SampleProvenance,
    parse_cache_phase,
)

_CACHE_PHASES = {"warm": CachePhase.WARM_HIT, "cold": CachePhase.COLD_MISS}
_CACHE_BYTE_FIELDS = ("bare_cache_bytes", "sccache_cache_bytes", "zccache_cache_bytes")


def validate_sample_summary(summary: JsonObject, expected_attempts: int) -> None:
    """Reject a guard summary, read from disk, that is not complete clean evidence."""
    if summary.flag("passed") is not True:
        raise ValueError("sample did not pass the strict perf guard")
    if summary.value("attempt_policy") != to_json(AttemptPolicy.ALL_REQUIRED):
        raise ValueError("sample was not collected with the all-required policy")
    if summary.integer("attempt_count") != expected_attempts:
        raise ValueError("sample attempt count is incomplete")
    if summary.value("command_failures"):
        raise ValueError("sample contains command failures")
    if summary.value("missing_requirements"):
        raise ValueError("sample contains missing benchmark rows")
    infrastructure = summary.child("infrastructure")
    if infrastructure is None or infrastructure.flag("valid") is not True:
        raise ValueError("sample infrastructure is invalid")
    if infrastructure.value("invalid_reasons"):
        raise ValueError("sample contains infrastructure invalidity")
    if infrastructure.integer("fallback_count") != 0:
        raise ValueError("sample contains fallback telemetry")
    telemetry = infrastructure.child("cache_telemetry")
    rows = None if telemetry is None else telemetry.children("rows")
    if telemetry is None or not rows:
        raise ValueError("sample contains no cache hit/miss telemetry")
    if telemetry.integer("fallback_count") != 0:
        raise ValueError("sample cache telemetry contains a fallback")
    for row in rows:
        if parse_cache_phase(row.text("cache_phase")) is CachePhase.UNKNOWN:
            raise ValueError("sample row contains an unknown cache phase")
        if row.flag("cache_bytes_reported") is not True:
            raise ValueError("sample row does not report cache bytes")
        if any(row.integer(name) is None for name in _CACHE_BYTE_FIELDS):
            raise ValueError("sample row contains invalid cache-byte telemetry")
    statuses = summary.children("statuses")
    if not statuses:
        raise ValueError("sample contains no scenario statuses")
    for status in statuses:
        samples = status.children("samples")
        if samples is None or len(samples) != expected_attempts:
            raise ValueError("scenario has an incomplete sample distribution")
        for sample in samples:
            if not sample.value("attempt_json") or not sample.value("raw_log"):
                raise ValueError("scenario sample is missing raw artifact references")


def artifact_paths(campaign_dir: Path, sample_dir: Path) -> SampleArtifacts:
    def relative(path: Path) -> str:
        return path.relative_to(campaign_dir).as_posix()

    return SampleArtifacts(
        summary_json=relative(sample_dir / "perf-guard-summary.json"),
        summary_markdown=relative(sample_dir / "perf-guard-summary.md"),
        result_file=relative(sample_dir / "perf-guard-result.txt"),
        resource_usage=relative(sample_dir / "resource-usage.txt"),
        raw_logs=[relative(path) for path in sorted(sample_dir.glob("attempt-*.log"))],
        attempt_json=[
            relative(path) for path in sorted(sample_dir.glob("attempt-*.json"))
        ],
    )


def _load_json(path: Path) -> JsonObject:
    return parse_json_object(path.read_text(encoding="utf-8"))


def _write_json(path: Path, payload: object) -> None:
    # Docker can own the existing summary even though the invoking user
    # owns its parent directory. Publish a replacement without opening the
    # container's inode for writing. Keep the previous evidence on failure.
    serialized = dump_record(payload)
    with tempfile.TemporaryDirectory(
        prefix=f".{path.name}.", dir=path.parent
    ) as directory:
        staged = Path(directory) / "payload.json"
        staged.write_text(serialized, encoding="utf-8")
        staged.replace(path)


def _peak_rss_bytes(path: Path) -> int | None:
    if not path.is_file():
        return None
    match = re.search(
        r"Maximum resident set size \(kbytes\):\s*(\d+)",
        path.read_text(encoding="utf-8", errors="replace"),
    )
    return int(match.group(1)) * 1024 if match else None


def _sample_cache_telemetry(sample_dir: Path) -> CacheTelemetry:
    rows: list[CacheTelemetryRow] = []
    for path in sorted(sample_dir.glob("attempt-*.json")):
        attempt = _load_json(path)
        for item in attempt.items("rows") or []:
            if not isinstance(item, dict):
                continue
            row = JsonObject(item)
            rows.append(
                CacheTelemetryRow(
                    attempt=attempt.integer("attempt"),
                    benchmark=row.text("benchmark"),
                    scenario=row.text("scenario"),
                    cache_phase=_CACHE_PHASES.get(
                        row.text("mode") or "", CachePhase.UNKNOWN
                    ),
                    cache_bytes_reported=row.flag("cache_bytes_reported"),
                    bare_cache_bytes=row.integer("bare_cache_bytes"),
                    sccache_cache_bytes=row.integer("sccache_cache_bytes"),
                    zccache_cache_bytes=row.integer("zccache_cache_bytes"),
                )
            )
    return CacheTelemetry(
        warm_hit_path_rows=sum(row.cache_phase is CachePhase.WARM_HIT for row in rows),
        cold_miss_path_rows=sum(
            row.cache_phase is CachePhase.COLD_MISS for row in rows
        ),
        fallback_count=0,
        rows=rows,
    )


def _with_member(document: JsonObject, name: str, value: object) -> JsonObject:
    return JsonObject({**document.members, name: to_json(value)})


def _enrich_summary(
    path: Path,
    returncode: int,
    identity: CampaignIdentity,
    command: list[str],
    telemetry: CacheTelemetry,
    contamination: list[str],
) -> JsonObject:
    """Add host provenance and infrastructure validity to a container's summary.

    The container wrote the summary, so it stays a JSON document here: every
    key this function does not own is written back unchanged.
    """
    summary = _load_json(path)
    reasons: list[str] = []
    if returncode != 0:
        reasons.append(f"benchmark container exited with status {returncode}")
    if summary.value("command_failures"):
        reasons.append("perf guard reported command failures")
    if summary.value("missing_requirements"):
        reasons.append("perf guard reported missing rows")
    reasons.extend(f"timed sample overlapped {reason}" for reason in contamination)
    provenance = SampleProvenance(
        git_sha=identity.commit,
        git_ref=identity.ref,
        dirty=identity.dirty,
        image_digest=identity.image_digest,
        host_fingerprint=identity.host_fingerprint,
        docker_command=command,
    )
    metadata = summary.child("metadata") or JsonObject({})
    for item in fields(provenance):
        metadata = _with_member(metadata, item.name, getattr(provenance, item.name))
    infrastructure = SampleInfrastructure(
        valid=not reasons,
        invalid_reasons=reasons,
        fallback_count=0,
        cache_telemetry=telemetry,
        fallback_contract=(
            "timed phase executes the prebuilt perf_bench_test directly; "
            "soldr is absent from the timed command path"
        ),
    )
    summary = _with_member(summary, "metadata", metadata)
    summary = _with_member(summary, "infrastructure", infrastructure)
    _write_json(path, summary)
    return summary

"""The `history.jsonl` rows appended to the published benchmark report."""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path

from ci import benchmark_metrics
from ci.benchmark_metrics import BenchmarkReport
from ci.benchmark_records import Mode

HISTORY_MAX_LINES = 1000


@dataclass(frozen=True, slots=True)
class HistoryResult:
    """One row of `history.jsonl`. Field order is the published key order."""

    benchmark: str
    scenario_id: str
    language: str
    scenario: str
    mode: Mode
    methodology: str
    bare_duration_ns: int
    sccache_duration_ns: int | None
    zccache_duration_ns: int
    bare_seconds: float
    sccache_seconds: float | None
    zccache_seconds: float
    bare_cache_bytes: int
    sccache_cache_bytes: int | None
    zccache_cache_bytes: int
    cache_bytes_reported: bool
    sccache_evidence: benchmark_metrics.SccacheEvidence


@dataclass(frozen=True, slots=True)
class HistoryRow:
    schema_version: int
    ts: str
    sha: str | None
    summary: benchmark_metrics.BenchmarkSummary
    results: tuple[HistoryResult, ...]


def build_history_row(report: BenchmarkReport) -> HistoryRow:
    return HistoryRow(
        schema_version=report.schema_version,
        ts=report.metadata.generated_at,
        sha=report.metadata.git_sha,
        summary=report.summary,
        results=tuple(
            HistoryResult(
                benchmark=row.benchmark,
                scenario_id=row.scenario_id,
                language=row.language,
                scenario=row.scenario,
                mode=row.mode,
                methodology=row.methodology,
                bare_duration_ns=row.bare_duration_ns,
                sccache_duration_ns=row.sccache_duration_ns,
                zccache_duration_ns=row.zccache_duration_ns,
                bare_seconds=row.bare_seconds,
                sccache_seconds=row.sccache_seconds,
                zccache_seconds=row.zccache_seconds,
                bare_cache_bytes=row.bare_cache_bytes,
                sccache_cache_bytes=row.sccache_cache_bytes,
                zccache_cache_bytes=row.zccache_cache_bytes,
                cache_bytes_reported=row.cache_bytes_reported,
                sccache_evidence=row.sccache_evidence,
            )
            for row in report.results
        ),
    )


def write_history_jsonl(report: BenchmarkReport, output_dir: Path) -> None:
    history_path = output_dir / "history.jsonl"
    rows: list[str] = []
    if history_path.exists():
        rows = [
            line
            for line in history_path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
    rows = rows[-(HISTORY_MAX_LINES - 1) :]
    rows.append(
        json.dumps(
            build_history_row(report),
            separators=(",", ":"),
            default=benchmark_metrics.json_default,
        )
    )
    history_path.write_text("\n".join(rows) + "\n", encoding="utf-8")

"""Distribution statistics and Markdown rendering for perf guard samples."""

from __future__ import annotations

import statistics
from dataclasses import dataclass
from typing import Protocol, Sequence


class Sample(Protocol):
    @property
    def ratio(self) -> float: ...
    @property
    def zccache_seconds(self) -> float: ...
    @property
    def baseline_seconds(self) -> float: ...


class Status(Protocol):
    @property
    def language(self) -> str: ...
    @property
    def benchmark_label(self) -> str: ...
    @property
    def scenario(self) -> str: ...
    @property
    def baseline_label(self) -> str: ...
    @property
    def samples(self) -> Sequence[Sample]: ...


@dataclass(frozen=True, slots=True)
class Distribution:
    count: int
    min: float
    median: float
    p95: float
    mad: float
    max: float


@dataclass(frozen=True, slots=True)
class StatusDistributions:
    ratio: Distribution
    zccache_seconds: Distribution
    baseline_seconds: Distribution


def distribution(values: list[float]) -> Distribution:
    """Return nearest-rank p95 and robust summary statistics."""
    ordered = sorted(values)
    median = statistics.median(ordered)
    p95_index = max(0, (len(ordered) * 95 + 99) // 100 - 1)
    return Distribution(
        count=len(ordered),
        min=ordered[0],
        median=median,
        p95=ordered[p95_index],
        mad=statistics.median(abs(value - median) for value in ordered),
        max=ordered[-1],
    )


def status_distributions(status: Status) -> StatusDistributions:
    return StatusDistributions(
        ratio=distribution([sample.ratio for sample in status.samples]),
        zccache_seconds=distribution(
            [sample.zccache_seconds for sample in status.samples]
        ),
        baseline_seconds=distribution(
            [sample.baseline_seconds for sample in status.samples]
        ),
    )


def _format_seconds(value: float) -> str:
    if value >= 1.0:
        return f"{value:.3f}s"
    return f"{value * 1000:.1f}ms"


def format_markdown(statuses: Sequence[Status]) -> str:
    lines = [
        "## Attempt distributions",
        "",
        "| Language | Benchmark | Scenario | Baseline | Samples | Ratio median | Ratio MAD | zccache median | Baseline median |",
        "|---|---|---|---|---:|---:|---:|---:|---:|",
    ]
    for status in statuses:
        if not status.samples:
            lines.append(
                (
                    f"| {status.language} | {status.benchmark_label} | "
                    f"{status.scenario} | {status.baseline_label} | "
                    "0 | n/a | n/a | n/a | n/a |"
                )
            )
            continue
        distributions = status_distributions(status)
        ratio = distributions.ratio
        lines.append(
            (
                f"| {status.language} | {status.benchmark_label} | "
                f"{status.scenario} | {status.baseline_label} | {ratio.count} | "
                f"{ratio.median:.3f}x | {ratio.mad:.3f}x | "
                f"{_format_seconds(distributions.zccache_seconds.median)} | "
                f"{_format_seconds(distributions.baseline_seconds.median)} |"
            )
        )
    return "\n".join(lines) + "\n"

"""Typed records shared by the benchmark parser, publisher and Perf Guard."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum


class Mode(Enum):
    COLD = "cold"
    WARM = "warm"


class Series(Enum):
    """The measured tools, in chart order."""

    BARE = "bare"
    SCCACHE = "sccache"
    ZCCACHE = "zccache"


class ScaleSource(Enum):
    """Which mode supplies the 100% mark of a scenario's bars."""

    COLD = "cold"
    WARM = "warm"
    NONE = "none"


class MaterializationMode(Enum):
    """The `ZCCACHE_MODE` delivery chains a published run can use."""

    REFLINK_OR_LINK_OR_COPY = "REFLINK_OR_LINK_OR_COPY"


@dataclass(frozen=True, slots=True)
class BenchmarkTable:
    """Identity of one Markdown benchmark table."""

    id: str
    label: str
    language: str
    bare_label: str


@dataclass(frozen=True, slots=True)
class TableRow:
    """One measured row of a Markdown benchmark table."""

    benchmark: str
    benchmark_label: str
    language: str
    scenario: str
    mode: Mode
    bare_label: str
    bare_seconds: float | None
    sccache_seconds: float | None
    zccache_seconds: float | None
    bare_cache_bytes: int
    sccache_cache_bytes: int
    zccache_cache_bytes: int
    cache_bytes_reported: bool
    zccache_vs_sccache_ratio: float | None
    zccache_vs_bare_ratio: float | None
    vs_sccache_text: str
    vs_bare_text: str


@dataclass(frozen=True, slots=True)
class DisplayedComparison:
    """A baseline time with the ratio text the table printed against it."""

    baseline_seconds: float | None
    ratio_text: str


@dataclass(frozen=True, slots=True)
class RunnerMetadata:
    os: str
    arch: str
    platform: str
    cpu_count: int | None


@dataclass(frozen=True, slots=True)
class VersionsMetadata:
    soldr: str | None
    rustc: str | None
    clang: str | None
    sccache: str | None


@dataclass(frozen=True, slots=True)
class BenchmarkMetadata:
    """Run provenance. Field order is the key order of the published JSON."""

    generated_at: str
    repository: str
    git_sha: str | None
    git_ref: str | None
    run_url: str | None
    runner: RunnerMetadata
    versions: VersionsMetadata
    benchmark_command: str
    pages_url: str
    materialization_mode: MaterializationMode | None
    raw_image_base_url: str
    raw_image_urls: dict[str, str]


@dataclass(frozen=True, slots=True)
class SeriesSeconds:
    """Seconds per series; None where the series has no usable sample."""

    bare: float | None = None
    sccache: float | None = None
    zccache: float | None = None

    def get(self, series: Series) -> float | None:
        match series:
            case Series.BARE:
                return self.bare
            case Series.SCCACHE:
                return self.sccache
            case Series.ZCCACHE:
                return self.zccache

    def usable(self) -> list[float]:
        """The positive durations, which are the only ones a bar can show."""
        values = (self.bare, self.sccache, self.zccache)
        return [value for value in values if value is not None and value > 0]

    def has_samples(self) -> bool:
        return any(
            value is not None for value in (self.bare, self.sccache, self.zccache)
        )


@dataclass(frozen=True, slots=True)
class SeriesBytes:
    """Cache size per series; None where it was not reported."""

    bare: int | None = None
    sccache: int | None = None
    zccache: int | None = None

    def get(self, series: Series) -> int | None:
        match series:
            case Series.BARE:
                return self.bare
            case Series.SCCACHE:
                return self.sccache
            case Series.ZCCACHE:
                return self.zccache


@dataclass(frozen=True, slots=True)
class ChartKey:
    benchmark: str
    scenario_root: str


@dataclass(frozen=True, slots=True)
class ChartRow:
    """One scenario of a language chart: its cold and warm samples together."""

    benchmark: str
    benchmark_label: str
    language: str
    bare_label: str
    scenario_root: str
    compact_label: str
    compact_scenario: str
    cold: SeriesSeconds
    warm: SeriesSeconds
    cold_cache_bytes: SeriesBytes
    warm_cache_bytes: SeriesBytes


@dataclass(frozen=True, slots=True)
class ScaleReference:
    """The duration drawn at 100%, and where it came from."""

    seconds: float
    source: ScaleSource

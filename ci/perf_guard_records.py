"""Typed records of the perf guard: closed sets, comparisons and report shapes."""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum

from ci.benchmark_records import BenchmarkMetadata, Mode, TableRow
from ci.perf_distribution import StatusDistributions
from ci.perf_records import FLATTEN, OMIT_NONE


class Baseline(Enum):
    """What a zccache time is compared against."""

    BARE = "bare"
    SCCACHE = "sccache"

    def to_wire(self) -> str:
        return self.value


class Language(Enum):
    C = "c"
    CPP = "c++"
    RUST = "rust"
    EMSCRIPTEN = "emscripten"

    def to_wire(self) -> str:
        return self.value


class AttemptPolicy(Enum):
    ALL_REQUIRED = "all-required"
    BEST_PASSING = "best-passing"


class AttemptSource(Enum):
    """Where an attempt's benchmark log came from."""

    BENCHMARK_BINARY = "benchmark-binary"
    BENCHMARK_RUN = "benchmark-run"
    INPUT_LOG = "input-log"


@dataclass(frozen=True, slots=True)
class LanguageMode:
    language: str
    mode: Mode

    def to_wire(self) -> str:
        """The pair as the coverage report names it, e.g. `rust warm`."""
        return f"{self.language} {self.mode.value}"


@dataclass(frozen=True, slots=True)
class BaselineComparison:
    """One row's measurement against one baseline."""

    baseline: Baseline
    label: str
    ratio: float | None
    baseline_seconds: float | None


@dataclass(frozen=True, slots=True)
class BenchmarkRun:
    """One attempt's exit code and its complete log text."""

    returncode: int
    output: str


@dataclass(frozen=True, slots=True)
class AttemptRuns:
    rows: list[list[TableRow]]
    command_failures: list[int]


@dataclass(frozen=True, slots=True)
class AuditLaunchFailure:
    error: str
    command: list[str]


@dataclass(frozen=True, slots=True)
class RunMetadata:
    """Run provenance: the published benchmark metadata plus the guard's own."""

    benchmark: BenchmarkMetadata = field(metadata={FLATTEN: True})
    dirty: bool
    command: list[str]


@dataclass(frozen=True, slots=True)
class AttemptRecord:
    """`attempt-N.json`."""

    schema_version: int
    attempt: int
    recorded_at_unix_ns: int
    source: AttemptSource
    language: str | None
    returncode: int | None
    row_count: int
    rows: list[TableRow]


@dataclass(frozen=True, slots=True)
class ThresholdSummary:
    bare: float
    sccache: float
    cold_bare: float
    cold_sccache: float


@dataclass(frozen=True, slots=True)
class SampleSummary:
    attempt: int
    ratio: float
    floor: float
    zccache_seconds: float
    baseline_seconds: float
    attempt_json: str
    raw_log: str | None


@dataclass(frozen=True, slots=True)
class StatusSummary:
    passed: bool
    benchmark: str
    benchmark_label: str
    language: str
    mode: Mode
    scenario: str
    baseline: Baseline
    baseline_label: str
    threshold: float
    reference_baseline_seconds: float | None
    hit_budget_seconds: float | None
    best_ratio: float | None
    best_attempt: int | None
    attempts_seen: int
    samples: list[SampleSummary]
    distributions: StatusDistributions | None


@dataclass(frozen=True, slots=True)
class GuardSummary:
    """`perf-guard-summary.json`."""

    schema_version: int
    passed: bool
    attempt_policy: AttemptPolicy
    languages: list[str]
    thresholds: ThresholdSummary
    attempt_count: int
    command_failures: list[int]
    missing_requirements: list[str]
    statuses: list[StatusSummary]
    metadata: RunMetadata | None = field(default=None, metadata={OMIT_NONE: True})

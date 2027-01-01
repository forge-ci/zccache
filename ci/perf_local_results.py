"""Scenario execution, result validation, and rendering for perf_local."""

from __future__ import annotations

import json
import re
import shutil
import statistics
import sys
import time
import tomllib
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypedDict, cast

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env
from ci.perf_records import (
    JsonObject,
    JsonShapeError,
    dump_record,
    parse_json_object,
)

REPO_ROOT = Path(__file__).resolve().parent.parent
PERF_THRESHOLDS_PATH = REPO_ROOT / "ci" / "perf_thresholds.json"


class Scenario(Enum):
    """The cache lifecycles `perf/scenarios/` can run."""

    BUILD_THEN_CHECK = "build-then-check"
    COLD_TAR_UNTAR_WARM = "cold-tar-untar-warm"
    WORKTREE_SHARE = "worktree-share"
    TOUCH_NO_CHANGE = "touch-no-change"
    RESTORE_NO_CLEAN_WARM = "restore-no-clean-warm"

    def to_wire(self) -> str:
        return self.value


ROLLOUT_SCENARIOS = (
    Scenario.COLD_TAR_UNTAR_WARM,
    Scenario.WORKTREE_SHARE,
    Scenario.TOUCH_NO_CHANGE,
    Scenario.RESTORE_NO_CLEAN_WARM,
)
VALID_FIXTURES = ("medium", "sqlite-link")


class PerfThresholdsDict(TypedDict):
    schema_version: int
    minimum_speedup: float
    maximum_warm_ms: dict[str, int | None]
    maximum_staged_overhead_ms_per_publication: dict[str, int]
    maximum_materialization_copied_bytes: int


@dataclass(frozen=True, slots=True)
class PerfLayout:
    """Host directories of the harness; build state lives in Docker volumes."""

    soldr_src: Path
    bin_soldr: Path
    results: Path


@dataclass(frozen=True, slots=True)
class SoldrBuildIdentity:
    """`build-identity.json`, the stamp beside the published soldr binary."""

    schema_version: int
    soldr_sha: str
    zccache_sha: str
    builder_image_id: str


@dataclass(frozen=True, slots=True)
class LockedPackage:
    name: str
    source: str | None


def parse_locked_packages(lock_text: str) -> list[LockedPackage]:
    return [
        LockedPackage(package["name"], package.get("source"))
        for package in tomllib.loads(lock_text)["package"]
    ]


@dataclass(frozen=True, slots=True)
class TimingKeys:
    """`result.json` fields that hold a scenario's cold and warm times."""

    cold: str
    warm: str


def timing_keys(scenario: Scenario) -> TimingKeys:
    match scenario:
        case Scenario.WORKTREE_SHARE:
            return TimingKeys("a_ms", "b_ms")
        case (
            Scenario.BUILD_THEN_CHECK
            | Scenario.COLD_TAR_UNTAR_WARM
            | Scenario.TOUCH_NO_CHANGE
            | Scenario.RESTORE_NO_CLEAN_WARM
        ):
            return TimingKeys("cold_ms", "warm_ms")


@dataclass(frozen=True, slots=True)
class MillisecondDistribution:
    count: int
    min_ms: int
    median_ms: float
    p95_ms: int
    mad_ms: float
    max_ms: int


@dataclass(frozen=True, slots=True)
class ScenarioDistributions:
    cold_ms: MillisecondDistribution
    warm_ms: MillisecondDistribution


@dataclass(frozen=True, slots=True)
class RepeatSummary:
    """`repeat-summary.json`."""

    schema_version: int
    fixture: str
    scenario: Scenario
    samples: list[str]
    distributions: ScenarioDistributions


@dataclass(frozen=True, slots=True)
class RolloutSample:
    """One accepted repetition of a matrix cell."""

    results_dir: Path
    cold_ms: int
    warm_ms: int


@dataclass(frozen=True, slots=True)
class StagedTelemetry:
    """The staged-publication counters the rollout gate reads."""

    hashing_ns: int
    publication_ns: int
    miss_materialization_ns: int
    publication_success: int
    publication_failure: int
    publication_conflict: int
    materialize_failure: int
    materialize_reflink: int
    materialize_hardlink_shared: int
    materialize_copy: int
    salvage_attempt: int
    materialization_copied_bytes: int

    @property
    def overhead_ns(self) -> int:
        return self.hashing_ns + self.publication_ns + self.miss_materialization_ns

    @property
    def materialized(self) -> int:
        return (
            self.materialize_reflink
            + self.materialize_hardlink_shared
            + self.materialize_copy
        )

    @property
    def critical_failures(self) -> int:
        return (
            self.publication_failure
            + self.publication_conflict
            + self.materialize_failure
        )


def parse_staged_telemetry(staged: JsonObject) -> StagedTelemetry | None:
    """None when a section is present but is not an object."""
    empty = JsonObject({})
    timings = staged.child("timings_ns") if staged.has("timings_ns") else empty
    counters = staged.child("counters") if staged.has("counters") else empty
    byte_counts = staged.child("bytes") if staged.has("bytes") else empty
    if timings is None or counters is None or byte_counts is None:
        return None
    return StagedTelemetry(
        hashing_ns=_count(timings, "hashing"),
        publication_ns=_count(timings, "publication"),
        miss_materialization_ns=_count(timings, "miss_materialization"),
        publication_success=_count(counters, "publication_success"),
        publication_failure=_count(counters, "publication_failure"),
        publication_conflict=_count(counters, "publication_conflict"),
        materialize_failure=_count(counters, "materialize_failure"),
        materialize_reflink=_count(counters, "materialize_reflink"),
        materialize_hardlink_shared=_count(counters, "materialize_hardlink_shared"),
        materialize_copy=_count(counters, "materialize_copy"),
        salvage_attempt=_count(counters, "salvage_attempt"),
        materialization_copied_bytes=_count(byte_counts, "materialization_copied"),
    )


def _count(section: JsonObject, key: str) -> int:
    """A gated counter: absent or null is zero, any other non-number is an error.

    Reading a malformed failure counter as zero would let a bad cell pass.
    """
    return 0 if section.value(key) is None else int(section.need_number(key))


@dataclass(frozen=True, slots=True)
class PhaseProfileRecord:
    hit_count: int
    miss_count: int
    parse_args_ns: int
    build_context_ns: int
    hash_source_ns: int
    hash_headers_ns: int
    depgraph_check_ns: int
    request_cache_lookup_ns: int
    cross_root_validate_ns: int
    artifact_lookup_ns: int
    write_output_ns: int
    bookkeeping_ns: int
    compiler_exec_ns: int
    include_scan_ns: int
    hash_all_ns: int
    artifact_store_ns: int
    total_hit_ns: int
    total_miss_ns: int


def _displayed(section: JsonObject, key: str) -> int:
    """A value that is only printed, so anything but a number reads as zero."""
    return int(section.number(key) or 0)


def parse_phase_profile(raw: JsonObject) -> PhaseProfileRecord:
    return PhaseProfileRecord(
        hit_count=_displayed(raw, "hit_count"),
        miss_count=_displayed(raw, "miss_count"),
        parse_args_ns=_displayed(raw, "parse_args_ns"),
        build_context_ns=_displayed(raw, "build_context_ns"),
        hash_source_ns=_displayed(raw, "hash_source_ns"),
        hash_headers_ns=_displayed(raw, "hash_headers_ns"),
        depgraph_check_ns=_displayed(raw, "depgraph_check_ns"),
        request_cache_lookup_ns=_displayed(raw, "request_cache_lookup_ns"),
        cross_root_validate_ns=_displayed(raw, "cross_root_validate_ns"),
        artifact_lookup_ns=_displayed(raw, "artifact_lookup_ns"),
        write_output_ns=_displayed(raw, "write_output_ns"),
        bookkeeping_ns=_displayed(raw, "bookkeeping_ns"),
        compiler_exec_ns=_displayed(raw, "compiler_exec_ns"),
        include_scan_ns=_displayed(raw, "include_scan_ns"),
        hash_all_ns=_displayed(raw, "hash_all_ns"),
        artifact_store_ns=_displayed(raw, "artifact_store_ns"),
        total_hit_ns=_displayed(raw, "total_hit_ns"),
        total_miss_ns=_displayed(raw, "total_miss_ns"),
    )


def load_perf_thresholds() -> PerfThresholdsDict:
    """Load and validate the single source of truth for local timing gates."""
    thresholds = json.loads(PERF_THRESHOLDS_PATH.read_text(encoding="utf-8"))
    if thresholds.get("schema_version") != 1:
        raise ValueError("unsupported perf threshold manifest schema")
    warm_limits = thresholds.get("maximum_warm_ms")
    if not isinstance(warm_limits, dict) or set(warm_limits) != {
        scenario.to_wire() for scenario in ROLLOUT_SCENARIOS
    }:
        raise ValueError("threshold manifest must define every rollout scenario")
    if not isinstance(thresholds.get("minimum_speedup"), (int, float)):
        raise ValueError("threshold manifest minimum_speedup must be numeric")
    staged_limits = thresholds.get("maximum_staged_overhead_ms_per_publication")
    if not isinstance(staged_limits, dict) or set(staged_limits) != set(VALID_FIXTURES):
        raise ValueError(
            "threshold manifest must define staged overhead per publication for every fixture"
        )
    if not all(type(value) is int and value > 0 for value in staged_limits.values()):
        raise ValueError(
            "staged overhead per-publication limits must be positive integers"
        )
    return cast("PerfThresholdsDict", thresholds)


PERF_THRESHOLDS = load_perf_thresholds()
LOCAL_MIN_SPEEDUP = float(PERF_THRESHOLDS["minimum_speedup"])
LOCAL_MAX_WARM_MS = PERF_THRESHOLDS["maximum_warm_ms"]
LOCAL_MAX_STAGED_OVERHEAD_MS_PER_PUBLICATION = PERF_THRESHOLDS[
    "maximum_staged_overhead_ms_per_publication"
]
LOCAL_MAX_MATERIALIZATION_COPIED_BYTES = int(
    PERF_THRESHOLDS["maximum_materialization_copied_bytes"]
)


def run_scenario(
    layout: PerfLayout,
    scenario: Scenario,
    fixture: str,
    jobs: int,
    results_dir: Path | None = None,
    *,
    run_command,
    host_volume_spec,
    repo_root: Path,
    image_runner: str,
) -> Path:
    """Run the per-scenario container. Returns the results dir for this run."""
    results_dir = results_dir or layout.results / fixture / scenario.to_wire()
    # Wipe last run's results so partial output from a crashing run doesn't
    # masquerade as a complete result.
    if results_dir.exists():
        remove_previous_results(
            results_dir,
            run_command=run_command,
            host_volume_spec=host_volume_spec,
            image_runner=image_runner,
        )
    results_dir.mkdir(parents=True)

    soldr_bin = layout.bin_soldr / "soldr"
    if not soldr_bin.is_file():
        raise FileNotFoundError(
            f"soldr binary missing at {soldr_bin}. Did the soldr-builder step succeed?"
        )

    print(
        f"[perf-local] running scenario {scenario.to_wire()} x {fixture} -> {results_dir}"
    )
    start = time.monotonic()
    # Pass any ZCCACHE_* env through to the container so the daemon's
    # env-gated instrumentation (e.g. ZCCACHE_HIT_TRACE=1 for the sub-phase
    # dump from issue #468) reaches the in-container daemon process.
    pass_through_env = {
        k: v for k, v in _env.snapshot().items() if k.startswith("ZCCACHE_")
    }
    # Docker Desktop commonly has an 8 GiB VM even when the Windows host has
    # substantially more RAM. An unconstrained medium-fixture build can run
    # enough rustc processes to exhaust that VM and surface os error 12 through
    # soldr. Keep local measurements reproducible and within the selected
    # budget; callers with a larger VM can raise --jobs explicitly.
    # A performance sample must never silently switch to uncached rustc. This
    # is a benchmark-integrity requirement, not a production default.
    env_flags: list[str] = [
        "-e",
        f"CARGO_BUILD_JOBS={jobs}",
        "-e",
        "SOLDR_DAEMON_REQUIRED=1",
    ]
    for k, v in pass_through_env.items():
        env_flags.extend(["-e", f"{k}={v}"])
    run_command(
        [
            "docker",
            "run",
            "--rm",
            "-v",
            host_volume_spec(soldr_bin, "/usr/local/bin/soldr", "ro"),
            "-v",
            host_volume_spec(repo_root, "/zccache-src", "ro"),
            "-v",
            host_volume_spec(results_dir, "/results"),
            "-e",
            f"SCENARIO={scenario.to_wire()}",
            "-e",
            f"FIXTURE={fixture}",
            *env_flags,
            image_runner,
        ]
    )
    elapsed = time.monotonic() - start
    print(f"[perf-local] scenario completed in {elapsed:.1f}s")
    return results_dir


def remove_previous_results(
    results_dir: Path,
    *,
    run_command,
    host_volume_spec,
    image_runner: str,
) -> None:
    """Remove prior bind-mount output, repairing container ownership once.

    The scenario container runs as root and may create nested result
    directories with mode 0755. A normal host-side ``shutil.rmtree`` can then
    remove writable files around them but fail when it reaches a root-owned
    directory. Bind only the exact results directory into the same local
    runner image, make that tree host-removable, and retry. The container
    command is constant; destructive removal stays in Python against the
    already-resolved path.
    """
    try:
        shutil.rmtree(results_dir)
        return
    except PermissionError:
        run_command(
            [
                "docker",
                "run",
                "--rm",
                "-v",
                host_volume_spec(results_dir, "/results"),
                "--entrypoint",
                "/bin/chmod",
                image_runner,
                "-R",
                "a+rwX",
                "/results",
            ]
        )
    shutil.rmtree(results_dir)


# ---------------------------------------------------------------------------
# Result rendering for local diagnostics and retained matrix evidence.


def fmt_ms(ms) -> str:
    if ms is None or ms == "":
        return "—"
    ms = int(ms)
    if ms >= 60_000:
        return f"{ms // 60_000}m{(ms % 60_000) // 1000:02d}s"
    if ms >= 1_000:
        return f"{ms / 1000:.2f}s"
    return f"{ms}ms"


def fmt_bytes(b) -> str:
    if b is None or b == "":
        return "—"
    b = int(b)
    if b >= 1 << 30:
        return f"{b / (1 << 30):.2f} GiB"
    if b >= 1 << 20:
        return f"{b / (1 << 20):.1f} MiB"
    if b >= 1 << 10:
        return f"{b / (1 << 10):.1f} KiB"
    return f"{b} B" if b > 0 else "0 B"


def fmt_count_pct(n, total) -> str:
    if n is None or n == "":
        return "—"
    if not total:
        return str(n)
    return f"{int(n)} ({int(n) / int(total) * 100:.1f}%)"


@dataclass(frozen=True, slots=True)
class InfrastructureEvidence:
    """What the scenario runner recorded about soldr aborts and fallbacks."""

    valid: bool
    invalid_reasons: list[str]
    abort_evidence: list[str]
    fallback_evidence: list[str]
    aborts: int
    timeouts: int
    no_cache_retries: int
    daemon_fallbacks: int


def _all_match(pattern: str, names: list[str]) -> bool:
    return bool(names) and all(re.fullmatch(pattern, name) for name in names)


def parse_infrastructure(result: JsonObject) -> InfrastructureEvidence:
    valid = result.flag("infrastructure_valid")
    reasons = result.texts("invalid_reasons")
    abort_evidence = result.texts("soldr_abort_evidence")
    fallback_evidence = result.texts("soldr_daemon_fallback_evidence")
    aborts = result.integer("soldr_abort_count")
    timeouts = result.integer("soldr_timeout_count")
    retries = result.integer("soldr_no_cache_retry_count")
    fallbacks = result.integer("soldr_daemon_fallback_count")
    if (
        valid is None
        or reasons is None
        or abort_evidence is None
        or not _all_match(r"soldr-aborts-[A-Za-z0-9_-]+[.]jsonl", abort_evidence)
        or fallback_evidence is None
        or not _all_match(
            r"soldr-daemon-fallbacks-[A-Za-z0-9_-]+[.]jsonl", fallback_evidence
        )
        or aborts is None
        or timeouts is None
        or retries is None
        or fallbacks is None
        or min(aborts, timeouts, retries, fallbacks) < 0
    ):
        raise ValueError("missing or malformed infrastructure-validity fields")
    return InfrastructureEvidence(
        valid=valid,
        invalid_reasons=reasons,
        abort_evidence=abort_evidence,
        fallback_evidence=fallback_evidence,
        aborts=aborts,
        timeouts=timeouts,
        no_cache_retries=retries,
        daemon_fallbacks=fallbacks,
    )


def validate_infrastructure_result(result: JsonObject, results_dir: Path) -> None:
    """Reject samples contaminated by soldr abort/retry behavior.

    Timing is meaningless when the build silently timed out or retried without
    the cache, so this schema and its artifact-relative evidence are validated
    before any performance threshold.
    """
    evidence = parse_infrastructure(result)
    if evidence.timeouts > evidence.aborts:
        raise ValueError("timeout count exceeds abort count")
    if evidence.no_cache_retries > evidence.aborts:
        raise ValueError("no-cache retry count exceeds abort count")
    if evidence.valid != (len(evidence.invalid_reasons) == 0):
        raise ValueError("infrastructure validity and reasons disagree")
    missing = [
        item for item in evidence.abort_evidence if not (results_dir / item).is_file()
    ]
    if missing:
        raise ValueError(f"declared soldr abort evidence is missing: {missing[0]}")
    missing_fallback = [
        item
        for item in evidence.fallback_evidence
        if not (results_dir / item).is_file()
    ]
    if missing_fallback:
        raise ValueError(
            f"declared soldr daemon fallback evidence is missing: {missing_fallback[0]}"
        )
    contaminated = (
        evidence.aborts
        or evidence.timeouts
        or evidence.no_cache_retries
        or evidence.daemon_fallbacks
    )
    if not evidence.valid or contaminated:
        detail = "; ".join(evidence.invalid_reasons) or "soldr abort detected"
        raise ValueError(
            f"contaminated benchmark sample: {detail}; aborts={evidence.aborts}, timeouts={evidence.timeouts}, no-cache retries={evidence.no_cache_retries}, daemon fallbacks={evidence.daemon_fallbacks}"
        )


def _read_session_report(
    results_dir: Path, names: tuple[str, ...]
) -> JsonObject | None:
    for name in names:
        path = results_dir / name
        if not path.is_file():
            continue
        try:
            return parse_json_object(path.read_text()).child("last_session")
        except json.JSONDecodeError:
            return None
    return None


def _staged_profile(report: JsonObject | None) -> JsonObject | None:
    profile = None if report is None else report.child("phase_profile")
    return None if profile is None else profile.child("staged")


def _staged_overhead_failures(cold: StagedTelemetry, fixture: str) -> list[str]:
    publications = cold.publication_success
    if publications <= 0:
        return ["cold path published no staged generations"]
    # These timings accumulate independently across concurrent compiler
    # requests. Normalize their sum so an identical per-publication cost
    # receives the same verdict in a four-crate and a 143-crate fixture.
    overhead_ms_per_publication = (cold.overhead_ns + publications * 1_000_000 - 1) // (
        publications * 1_000_000
    )
    overhead_limit = int(LOCAL_MAX_STAGED_OVERHEAD_MS_PER_PUBLICATION[fixture])
    if overhead_ms_per_publication <= overhead_limit:
        return []
    return [
        (
            "staged miss overhead "
            f"{overhead_ms_per_publication}ms/publication exceeds "
            f"{overhead_limit}ms/publication for {fixture}"
        )
    ]


def _timing_failures(result: JsonObject, scenario: Scenario) -> list[str]:
    keys = timing_keys(scenario)
    cold_ms = result.integer(keys.cold)
    warm_ms = result.integer(keys.warm)
    if cold_ms is None or warm_ms is None or warm_ms <= 0:
        return [
            f"invalid timing fields {keys.cold}={result.value(keys.cold)} {keys.warm}={result.value(keys.warm)}"
        ]
    failures: list[str] = []
    speedup = cold_ms / warm_ms
    if speedup < LOCAL_MIN_SPEEDUP:
        failures.append(f"speedup {speedup:.2f}x is below {LOCAL_MIN_SPEEDUP:.2f}x")
    warm_limit = LOCAL_MAX_WARM_MS[scenario.to_wire()]
    if warm_limit is not None and warm_ms > warm_limit:
        failures.append(f"warm time {warm_ms}ms exceeds {warm_limit}ms")
    return failures


def evaluate_rollout_result(
    results_dir: Path, scenario: Scenario, fixture: str
) -> list[str]:
    """Return every hard-gate failure for one sanctioned local matrix cell."""
    result_path = results_dir / "result.json"
    if not result_path.is_file():
        return ["result.json missing"]
    try:
        result = parse_json_object(result_path.read_text())
    except json.JSONDecodeError as error:
        return [f"result.json is malformed: {error}"]
    except JsonShapeError:
        return ["result.json must contain one object"]

    failures: list[str] = []
    try:
        validate_infrastructure_result(result, results_dir)
    except ValueError as error:
        failures.append(str(error))
    failures.extend(_timing_failures(result, scenario))

    cold_staged = _staged_profile(
        _read_session_report(
            results_dir, ("cold-cache-report.json", "a-cache-report.json")
        )
    )
    warm_staged = _staged_profile(
        _read_session_report(
            results_dir, ("warm-cache-report.json", "b-cache-report.json")
        )
    )
    if cold_staged is None:
        failures.append("missing cold staged telemetry")
        return failures

    cold = parse_staged_telemetry(cold_staged)
    if cold is None:
        failures.append("malformed cold staged telemetry")
        return failures
    failures.extend(_staged_overhead_failures(cold, fixture))

    restores_without_clean = scenario is Scenario.RESTORE_NO_CLEAN_WARM
    measured = [cold]
    copied = 0
    tiers = 0
    if warm_staged is not None:
        warm = parse_staged_telemetry(warm_staged)
        if warm is None:
            failures.append("malformed warm staged telemetry")
            return failures
        measured.append(warm)
        copied = warm.materialization_copied_bytes
        tiers = warm.materialized
    elif not restores_without_clean:
        failures.append("missing warm staged telemetry")
        return failures

    salvage = sum(telemetry.salvage_attempt for telemetry in measured)
    critical = sum(telemetry.critical_failures for telemetry in measured)
    if salvage != 0 or critical != 0:
        failures.append(f"salvage={salvage} critical_failures={critical}")
    if copied > LOCAL_MAX_MATERIALIZATION_COPIED_BYTES:
        failures.append(
            f"materialization copied {copied} bytes, max {LOCAL_MAX_MATERIALIZATION_COPIED_BYTES}"
        )
    if restores_without_clean:
        if result.integer("warm_misses") != 0:
            failures.append(
                f"restore warm build had cache misses: {result.value('warm_misses')}"
            )
    elif tiers <= 0:
        failures.append("warm build reported no materialization tier")

    return failures


def _warm_session(results_dir: Path) -> JsonObject:
    """Warm-side cache report: it carries the rich session counters."""
    for name in ("warm-cache-report.json", "b-cache-report.json"):
        candidate = results_dir / name
        if candidate.is_file():
            report = parse_json_object(candidate.read_text())
            return report.child("last_session") or JsonObject({})
    return JsonObject({})


def _warm_phase_profile(results_dir: Path, report: JsonObject) -> JsonObject | None:
    """The warm phase profile, from the report or from zccache's own stats.

    `last-session-stats.json` is zccache's own JSON output (written by
    `zccache session-end --json`); it includes `phase_profile` from
    PROTOCOL_VERSION 9 onward. Soldr's `cache report` is the canonical
    structured form but it copies a fixed set of keys into `last_session` and
    strips unknown fields, so a fresh phase_profile field arrives in
    `last-session-stats.json` before it surfaces in the report block. Pull it
    directly to avoid that lag.
    """
    if report.has("phase_profile"):
        return report.child("phase_profile")
    for name in ("warm-zccache-logs", "b-zccache-logs"):
        candidate = results_dir / name / "last-session-stats.json"
        if not candidate.is_file():
            continue
        try:
            stats = parse_json_object(candidate.read_text())
        except json.JSONDecodeError:
            continue
        phase = stats.child("phase_profile")
        if phase is not None:
            return phase
    return None


def render_summary(results_dir: Path, scenario: Scenario, fixture: str) -> int:
    """Print a one-row summary table + the inline annotation that the GHA
    Evaluate step would emit. Returns 0 if the speedup hit the 3x gate."""
    result_json = results_dir / "result.json"
    if not result_json.is_file():
        print(f"[perf-local] FAIL: result.json missing at {result_json}")
        return 1
    result = parse_json_object(result_json.read_text())

    keys = timing_keys(scenario)
    cold_ms = result.number(keys.cold)
    warm_ms = result.number(keys.warm)
    if cold_ms is None or warm_ms is None or warm_ms <= 0:
        print(
            f"[perf-local] FAIL: bad timing in result.json (cold={result.value(keys.cold)} warm={result.value(keys.warm)})"
        )
        return 1
    speedup = cold_ms / warm_ms

    report = _warm_session(results_dir)
    compiles = report.number("compilations")
    hits = report.number("hits")
    misses = report.number("misses")
    non_cache = report.number("non_cacheable")
    errs = report.number("errors")
    bytes_w = report.number("bytes_written")
    time_saved = report.number("time_saved_ms")
    unique_srcs = report.number("unique_sources")
    daemon_rss = result.number("peak_daemon_rss_bytes")
    compile_rss = result.number("peak_compile_rss_bytes")

    threshold = LOCAL_MIN_SPEEDUP
    passed = speedup >= threshold
    scenario_name = scenario.to_wire()

    print()
    print(f"## Perf result — local Docker harness — {fixture} / {scenario_name}")
    print()
    header = "| Fixture | Scenario | Verdict | Speedup | Need | Cold | Warm | Compiles | Hits | Misses | Ignored | Errors | Unique Srcs | Bytes W | Time Saved | Daemon RSS | Compile RSS |"
    sep = "| --- | --- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    row = (
        f"| {fixture} | {scenario_name} | **{'PASS' if passed else 'FAIL'}** | {speedup:.2f}x | >={threshold:.2f}x "
        f"| {fmt_ms(cold_ms)} | {fmt_ms(warm_ms)} "
        f"| {compiles if compiles is not None else '—'} "
        f"| {fmt_count_pct(hits, compiles)} "
        f"| {fmt_count_pct(misses, compiles)} "
        f"| {fmt_count_pct(non_cache, compiles)} "
        f"| {errs if errs is not None else '—'} "
        f"| {unique_srcs if unique_srcs is not None else '—'} "
        f"| {fmt_bytes(bytes_w)} | {fmt_ms(time_saved)} "
        f"| {fmt_bytes(daemon_rss)} | {fmt_bytes(compile_rss)} |"
    )
    print(header)
    print(sep)
    print(row)
    print()
    print(
        (
            f"{fixture}/{scenario_name}: speedup={speedup:.2f}x (need >={threshold:.2f}x); "
            f"cold={fmt_ms(cold_ms)} warm={fmt_ms(warm_ms)}; "
            f"compiles={compiles or 0} hits={hits or 0} misses={misses or 0} "
            f"ignored={non_cache or 0} errors={errs or 0}; "
            f"bytes_W={fmt_bytes(bytes_w)} daemon_RSS={fmt_bytes(daemon_rss)}"
        )
    )

    phase_profile = _warm_phase_profile(results_dir, report)
    if phase_profile is not None:
        render_phase_breakdown(parse_phase_profile(phase_profile))

    return 0 if passed else 1


@dataclass(frozen=True, slots=True)
class PhaseTotal:
    """One table row: a phase's total time and the events it is spread over."""

    label: str
    total_ns: int
    events: int


def render_phase_breakdown(parsed: PhaseProfileRecord) -> None:
    """Print a phase-breakdown table from `SessionStats.phase_profile`.

    Skipped silently when the daemon didn't populate the field (old
    PROTOCOL_VERSION) or when both hit and miss counts are zero.
    """
    if parsed.hit_count == 0 and parsed.miss_count == 0:
        return

    # Hit phases use hit_count for the
    # per-event average; miss phases use miss_count. The two metadata-cache
    # sub-phases are summed so the table speaks the language used in design
    # discussion ("metadata cache (source+hdrs)").
    rows = [
        PhaseTotal("parse_args", parsed.parse_args_ns, parsed.hit_count),
        PhaseTotal("build_context", parsed.build_context_ns, parsed.hit_count),
        PhaseTotal(
            "metadata cache (source+hdrs)",
            parsed.hash_source_ns + parsed.hash_headers_ns,
            parsed.hit_count,
        ),
        PhaseTotal("depgraph_check", parsed.depgraph_check_ns, parsed.hit_count),
        PhaseTotal(
            "request_cache_lookup", parsed.request_cache_lookup_ns, parsed.hit_count
        ),
        PhaseTotal(
            "cross_root_validate", parsed.cross_root_validate_ns, parsed.hit_count
        ),
        PhaseTotal("artifact_lookup", parsed.artifact_lookup_ns, parsed.hit_count),
        PhaseTotal(
            "write_output (materialize)", parsed.write_output_ns, parsed.hit_count
        ),
        PhaseTotal("bookkeeping", parsed.bookkeeping_ns, parsed.hit_count),
        PhaseTotal("compiler_exec", parsed.compiler_exec_ns, parsed.miss_count),
        PhaseTotal("include_scan", parsed.include_scan_ns, parsed.miss_count),
        PhaseTotal("hash_all", parsed.hash_all_ns, parsed.miss_count),
        PhaseTotal("artifact_store", parsed.artifact_store_ns, parsed.miss_count),
    ]
    rows.sort(key=lambda phase: phase.total_ns, reverse=True)

    print()
    print(
        f"### Phase breakdown (warm-side daemon — {parsed.hit_count} hits, {parsed.miss_count} misses)"
    )
    print()
    print("| Phase | Total ms | Avg per event (µs) |")
    print("| --- | ---: | ---: |")
    for phase in rows:
        if phase.total_ns == 0:
            continue
        total_ms = phase.total_ns / 1_000_000
        if phase.events > 0:
            avg_us = phase.total_ns / phase.events / 1_000
            avg_cell = f"{avg_us:.1f}"
        else:
            avg_cell = "—"
        print(f"| {phase.label} | {total_ms:.1f} | {avg_cell} |")

    print()
    print(
        f"total_hit_ns={parsed.total_hit_ns / 1_000_000:.1f}ms total_miss_ns={parsed.total_miss_ns / 1_000_000:.1f}ms"
    )


# ---------------------------------------------------------------------------


def _shell_quote(arg: str) -> str:
    """Minimal quoting for embedding an argv element inside a `bash -c`
    string. Wraps in single quotes and escapes any embedded single
    quotes — exactly what `shlex.quote` produces, inlined here so we
    don't pull in `shlex` for this one call site."""
    if arg and all(c.isalnum() or c in "@%+=:,./-_" for c in arg):
        return arg
    return "'" + arg.replace("'", "'\"'\"'") + "'"


def _distribution(values: list[int]) -> MillisecondDistribution:
    """Return stable summary statistics for repeated timing samples."""
    ordered = sorted(values)
    median = statistics.median(ordered)
    return MillisecondDistribution(
        count=len(ordered),
        min_ms=ordered[0],
        median_ms=median,
        p95_ms=ordered[max(0, (len(ordered) * 95 + 99) // 100 - 1)],
        mad_ms=statistics.median(abs(value - median) for value in ordered),
        max_ms=ordered[-1],
    )


def read_rollout_sample(results_dir: Path, scenario: Scenario) -> RolloutSample:
    result = parse_json_object(
        (results_dir / "result.json").read_text(encoding="utf-8")
    )
    keys = timing_keys(scenario)
    return RolloutSample(
        results_dir=results_dir,
        cold_ms=result.need_integer(keys.cold),
        warm_ms=result.need_integer(keys.warm),
    )


def _write_repeat_summary(
    base_dir: Path,
    samples: Sequence[RolloutSample],
    scenario: Scenario,
    fixture: str,
) -> None:
    summary = RepeatSummary(
        schema_version=1,
        fixture=fixture,
        scenario=scenario,
        samples=[str(sample.results_dir.relative_to(base_dir)) for sample in samples],
        distributions=ScenarioDistributions(
            cold_ms=_distribution([sample.cold_ms for sample in samples]),
            warm_ms=_distribution([sample.warm_ms for sample in samples]),
        ),
    )
    (base_dir / "repeat-summary.json").write_text(
        dump_record(summary), encoding="utf-8"
    )

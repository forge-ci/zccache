"""Scenario execution, result validation, and rendering for perf_local."""

from __future__ import annotations

import json
import re
import shutil
import statistics
import sys
import time
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, TypedDict, cast

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env

REPO_ROOT = Path(__file__).resolve().parent.parent
PERF_THRESHOLDS_PATH = REPO_ROOT / "ci" / "perf_thresholds.json"
ROLLOUT_SCENARIOS = (
    "cold-tar-untar-warm",
    "worktree-share",
    "touch-no-change",
    "restore-no-clean-warm",
)
VALID_FIXTURES = ("medium", "sqlite-link")


class PerfThresholdsDict(TypedDict):
    schema_version: int
    minimum_speedup: float
    maximum_warm_ms: dict[str, int | None]
    maximum_staged_overhead_ms_per_publication: dict[str, int]
    maximum_materialization_copied_bytes: int


class DistributionDict(TypedDict):
    count: int
    min_ms: int
    median_ms: float | int
    p95_ms: int
    mad_ms: float | int
    max_ms: int


@dataclass(frozen=True, slots=True)
class StagedTelemetry:
    timings_ns: Mapping[str, int]
    counters: Mapping[str, int]
    bytes_map: Mapping[str, int]

    @classmethod
    def from_raw(cls, raw: Mapping[str, object]) -> StagedTelemetry | None:
        timings = raw.get("timings_ns", {})
        counters = raw.get("counters", {})
        bytes_map = raw.get("bytes", {})
        if (
            not isinstance(timings, dict)
            or not isinstance(counters, dict)
            or not isinstance(bytes_map, dict)
        ):
            return None
        return cls(
            timings_ns={str(k): int(v or 0) for k, v in timings.items()},
            counters={str(k): int(v or 0) for k, v in counters.items()},
            bytes_map={str(k): int(v or 0) for k, v in bytes_map.items()},
        )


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

    @classmethod
    def from_raw(cls, raw: Mapping[str, object]) -> PhaseProfileRecord:
        def _i(key: str) -> int:
            value = raw.get(key)
            return int(value) if isinstance(value, (int, float)) else 0

        return cls(
            hit_count=_i("hit_count"),
            miss_count=_i("miss_count"),
            parse_args_ns=_i("parse_args_ns"),
            build_context_ns=_i("build_context_ns"),
            hash_source_ns=_i("hash_source_ns"),
            hash_headers_ns=_i("hash_headers_ns"),
            depgraph_check_ns=_i("depgraph_check_ns"),
            request_cache_lookup_ns=_i("request_cache_lookup_ns"),
            cross_root_validate_ns=_i("cross_root_validate_ns"),
            artifact_lookup_ns=_i("artifact_lookup_ns"),
            write_output_ns=_i("write_output_ns"),
            bookkeeping_ns=_i("bookkeeping_ns"),
            compiler_exec_ns=_i("compiler_exec_ns"),
            include_scan_ns=_i("include_scan_ns"),
            hash_all_ns=_i("hash_all_ns"),
            artifact_store_ns=_i("artifact_store_ns"),
            total_hit_ns=_i("total_hit_ns"),
            total_miss_ns=_i("total_miss_ns"),
        )


def load_perf_thresholds() -> PerfThresholdsDict:
    """Load and validate the single source of truth for local timing gates."""
    thresholds = json.loads(PERF_THRESHOLDS_PATH.read_text(encoding="utf-8"))
    if thresholds.get("schema_version") != 1:
        raise ValueError("unsupported perf threshold manifest schema")
    warm_limits = thresholds.get("maximum_warm_ms")
    if not isinstance(warm_limits, dict) or set(warm_limits) != set(ROLLOUT_SCENARIOS):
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
    layout: dict[str, Path],
    scenario: str,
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
    results_dir = results_dir or layout["results"] / fixture / scenario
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

    soldr_bin = layout["bin_soldr"] / "soldr"
    if not soldr_bin.is_file():
        raise FileNotFoundError(
            f"soldr binary missing at {soldr_bin}. Did the soldr-builder step succeed?"
        )

    print(f"[perf-local] running scenario {scenario} x {fixture} -> {results_dir}")
    start = time.monotonic()
    # Pass any ZCCACHE_* env through to the container so the daemon's
    # env-gated instrumentation (e.g. ZCCACHE_HIT_TRACE=1 for the sub-phase
    # dump from issue #468) reaches the in-container daemon process.
    pass_through_env = [
        (k, v) for k, v in _env.snapshot().items() if k.startswith("ZCCACHE_")
    ]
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
    for k, v in pass_through_env:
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
            f"SCENARIO={scenario}",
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


def validate_infrastructure_result(result: dict, results_dir: Path) -> None:
    """Reject samples contaminated by soldr abort/retry behavior.

    Timing is meaningless when the build silently timed out or retried without
    the cache, so this schema and its artifact-relative evidence are validated
    before any performance threshold.
    """
    if not isinstance(result, dict):
        raise ValueError("infrastructure result must be an object")
    reasons = result.get("invalid_reasons")
    evidence = result.get("soldr_abort_evidence")
    fallback_evidence = result.get("soldr_daemon_fallback_evidence")
    valid = result.get("infrastructure_valid")
    count_names = (
        "soldr_abort_count",
        "soldr_timeout_count",
        "soldr_no_cache_retry_count",
        "soldr_daemon_fallback_count",
    )
    counts = {name: result.get(name) for name in count_names}

    malformed = (
        type(valid) is not bool
        or not isinstance(reasons, list)
        or not all(isinstance(reason, str) for reason in reasons)
        or not isinstance(evidence, list)
        or not evidence
        or not all(
            isinstance(item, str)
            and re.fullmatch(r"soldr-aborts-[A-Za-z0-9_-]+[.]jsonl", item)
            for item in evidence
        )
        or not isinstance(fallback_evidence, list)
        or not fallback_evidence
        or not all(
            isinstance(item, str)
            and re.fullmatch(r"soldr-daemon-fallbacks-[A-Za-z0-9_-]+[.]jsonl", item)
            for item in fallback_evidence
        )
        or not all(type(value) is int and value >= 0 for value in counts.values())
    )
    if malformed:
        raise ValueError("missing or malformed infrastructure-validity fields")
    assert isinstance(valid, bool)
    assert isinstance(reasons, list)
    assert isinstance(evidence, list)
    assert isinstance(fallback_evidence, list)
    typed_reasons = [str(r) for r in reasons]
    typed_evidence = [str(e) for e in evidence]
    typed_fallback = [str(e) for e in fallback_evidence]
    int_counts = {name: int(cast("int", value)) for name, value in counts.items()}
    if int_counts["soldr_timeout_count"] > int_counts["soldr_abort_count"]:
        raise ValueError("timeout count exceeds abort count")
    if int_counts["soldr_no_cache_retry_count"] > int_counts["soldr_abort_count"]:
        raise ValueError("no-cache retry count exceeds abort count")
    if valid != (len(typed_reasons) == 0):
        raise ValueError("infrastructure validity and reasons disagree")
    missing = [item for item in typed_evidence if not (results_dir / item).is_file()]
    if missing:
        raise ValueError(f"declared soldr abort evidence is missing: {missing[0]}")
    missing_fallback = [
        item for item in typed_fallback if not (results_dir / item).is_file()
    ]
    if missing_fallback:
        raise ValueError(
            f"declared soldr daemon fallback evidence is missing: {missing_fallback[0]}"
        )
    if not valid or any(int_counts.values()):
        detail = "; ".join(typed_reasons) or "soldr abort detected"
        raise ValueError(
            f"contaminated benchmark sample: {detail}; aborts={int_counts['soldr_abort_count']}, timeouts={int_counts['soldr_timeout_count']}, no-cache retries={int_counts['soldr_no_cache_retry_count']}, daemon fallbacks={int_counts['soldr_daemon_fallback_count']}"
        )


def _read_session_report(
    results_dir: Path, names: tuple[str, ...]
) -> Mapping[str, object] | None:
    for name in names:
        path = results_dir / name
        if not path.is_file():
            continue
        try:
            payload = json.loads(path.read_text())
        except json.JSONDecodeError:
            return None
        session = payload.get("last_session")
        return session if isinstance(session, dict) else None
    return None


def _staged_profile(report: Mapping[str, object] | None) -> Mapping[str, object] | None:
    if not report:
        return None
    profile = report.get("phase_profile")
    if not isinstance(profile, dict):
        return None
    staged = profile.get("staged")
    return staged if isinstance(staged, dict) else None


def evaluate_rollout_result(
    results_dir: Path, scenario: str, fixture: str
) -> list[str]:
    """Return every hard-gate failure for one sanctioned local matrix cell."""
    failures: list[str] = []
    result_path = results_dir / "result.json"
    if not result_path.is_file():
        return ["result.json missing"]
    try:
        result = json.loads(result_path.read_text())
    except json.JSONDecodeError as error:
        return [f"result.json is malformed: {error}"]
    if not isinstance(result, dict):
        return ["result.json must contain one object"]

    try:
        validate_infrastructure_result(result, results_dir)
    except ValueError as error:
        failures.append(str(error))

    cold_key = "a_ms" if scenario == "worktree-share" else "cold_ms"
    warm_key = "b_ms" if scenario == "worktree-share" else "warm_ms"
    cold_ms = result.get(cold_key)
    warm_ms = result.get(warm_key)
    if type(cold_ms) is not int or type(warm_ms) is not int or warm_ms <= 0:
        failures.append(
            f"invalid timing fields {cold_key}={cold_ms} {warm_key}={warm_ms}"
        )
    else:
        speedup = cold_ms / warm_ms
        if speedup < LOCAL_MIN_SPEEDUP:
            failures.append(f"speedup {speedup:.2f}x is below {LOCAL_MIN_SPEEDUP:.2f}x")
        warm_limit = LOCAL_MAX_WARM_MS[scenario]
        if warm_limit is not None and warm_ms > warm_limit:
            failures.append(f"warm time {warm_ms}ms exceeds {warm_limit}ms")

    cold_report = _read_session_report(
        results_dir, ("cold-cache-report.json", "a-cache-report.json")
    )
    warm_report = _read_session_report(
        results_dir, ("warm-cache-report.json", "b-cache-report.json")
    )
    cold_staged = _staged_profile(cold_report)
    warm_staged = _staged_profile(warm_report)
    if cold_staged is None:
        failures.append("missing cold staged telemetry")
        return failures

    cold_telemetry = StagedTelemetry.from_raw(cold_staged)
    if cold_telemetry is None:
        failures.append("malformed cold staged telemetry")
        return failures
    overhead_ns = sum(
        cold_telemetry.timings_ns.get(name, 0)
        for name in ("hashing", "publication", "miss_materialization")
    )
    publications = cold_telemetry.counters.get("publication_success", 0)
    if publications <= 0:
        failures.append("cold path published no staged generations")
    else:
        # These timings accumulate independently across concurrent compiler
        # requests. Normalize their sum so an identical per-publication cost
        # receives the same verdict in a four-crate and a 143-crate fixture.
        overhead_ms_per_publication = (overhead_ns + publications * 1_000_000 - 1) // (
            publications * 1_000_000
        )
        overhead_limit = int(LOCAL_MAX_STAGED_OVERHEAD_MS_PER_PUBLICATION[fixture])
        if overhead_ms_per_publication > overhead_limit:
            failures.append(
                (
                    "staged miss overhead "
                    f"{overhead_ms_per_publication}ms/publication exceeds "
                    f"{overhead_limit}ms/publication for {fixture}"
                )
            )

    counter_sets: list[Mapping[str, int]] = [cold_telemetry.counters]
    if warm_staged is not None:
        warm_telemetry = StagedTelemetry.from_raw(warm_staged)
        if warm_telemetry is None:
            failures.append("malformed warm staged telemetry")
            return failures
        counter_sets.append(warm_telemetry.counters)
        copied = warm_telemetry.bytes_map.get("materialization_copied", 0)
        tiers = sum(
            warm_telemetry.counters.get(name, 0)
            for name in (
                "materialize_reflink",
                "materialize_hardlink_shared",
                "materialize_copy",
            )
        )
    elif scenario == "restore-no-clean-warm":
        copied = 0
        tiers = 0
    else:
        failures.append("missing warm staged telemetry")
        return failures

    salvage = sum(counters.get("salvage_attempt", 0) for counters in counter_sets)
    critical = sum(
        counters.get(name, 0)
        for counters in counter_sets
        for name in (
            "publication_failure",
            "publication_conflict",
            "materialize_failure",
        )
    )
    if salvage != 0 or critical != 0:
        failures.append(f"salvage={salvage} critical_failures={critical}")
    if copied > LOCAL_MAX_MATERIALIZATION_COPIED_BYTES:
        failures.append(
            f"materialization copied {copied} bytes, max {LOCAL_MAX_MATERIALIZATION_COPIED_BYTES}"
        )
    if scenario == "restore-no-clean-warm":
        if result.get("warm_misses") != 0:
            failures.append(
                f"restore warm build had cache misses: {result.get('warm_misses')}"
            )
    elif tiers <= 0:
        failures.append("warm build reported no materialization tier")

    return failures


def render_summary(results_dir: Path, scenario: str, fixture: str) -> int:
    """Print a one-row summary table + the inline annotation that the GHA
    Evaluate step would emit. Returns 0 if the speedup hit the 3x gate."""
    result_json = results_dir / "result.json"
    if not result_json.is_file():
        print(f"[perf-local] FAIL: result.json missing at {result_json}")
        return 1
    result = json.loads(result_json.read_text())

    # Per-scenario key naming, matches Evaluate's cold_key_for/warm_key_for.
    cold_key = "a_ms" if scenario == "worktree-share" else "cold_ms"
    warm_key = "b_ms" if scenario == "worktree-share" else "warm_ms"
    cold_ms = result.get(cold_key)
    warm_ms = result.get(warm_key)
    if cold_ms is None or warm_ms is None or warm_ms <= 0:
        print(
            f"[perf-local] FAIL: bad timing in result.json (cold={cold_ms} warm={warm_ms})"
        )
        return 1
    speedup = cold_ms / warm_ms

    # Warm-side cache report carries the rich session counters.
    report_candidates = [
        results_dir / "warm-cache-report.json",
        results_dir / "b-cache-report.json",
    ]
    report = None
    for candidate in report_candidates:
        if candidate.is_file():
            report = json.loads(candidate.read_text()).get("last_session", {})
            break
    if report is None:
        report = {}

    # `last-session-stats.json` is zccache's own JSON output (written by
    # `zccache session-end --json`); it includes `phase_profile` from
    # PROTOCOL_VERSION 9 onward. Soldr's `cache report` is the
    # canonical structured form but it copies a fixed set of keys into
    # `last_session` and strips unknown fields, so a fresh phase_profile
    # field arrives in `last-session-stats.json` before it surfaces in
    # the report block. Pull it directly to avoid that lag.
    if "phase_profile" not in report:
        stats_candidates = [
            results_dir / "warm-zccache-logs" / "last-session-stats.json",
            results_dir / "b-zccache-logs" / "last-session-stats.json",
        ]
        for candidate in stats_candidates:
            if not candidate.is_file():
                continue
            try:
                raw = json.loads(candidate.read_text())
            except json.JSONDecodeError:
                continue
            phase = raw.get("phase_profile")
            if phase is not None:
                report["phase_profile"] = phase
                break

    compiles = report.get("compilations")
    hits = report.get("hits")
    misses = report.get("misses")
    non_cache = report.get("non_cacheable")
    errs = report.get("errors")
    bytes_w = report.get("bytes_written")
    time_saved = report.get("time_saved_ms")
    unique_srcs = report.get("unique_sources")
    daemon_rss = result.get("peak_daemon_rss_bytes")
    compile_rss = result.get("peak_compile_rss_bytes")

    threshold = LOCAL_MIN_SPEEDUP
    verdict = "PASS" if speedup >= threshold else "FAIL"

    print()
    print(f"## Perf result — local Docker harness — {fixture} / {scenario}")
    print()
    header = "| Fixture | Scenario | Verdict | Speedup | Need | Cold | Warm | Compiles | Hits | Misses | Ignored | Errors | Unique Srcs | Bytes W | Time Saved | Daemon RSS | Compile RSS |"
    sep = "| --- | --- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    row = (
        f"| {fixture} | {scenario} | **{verdict}** | {speedup:.2f}x | >={threshold:.2f}x "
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
            f"{fixture}/{scenario}: speedup={speedup:.2f}x (need >={threshold:.2f}x); "
            f"cold={fmt_ms(cold_ms)} warm={fmt_ms(warm_ms)}; "
            f"compiles={compiles or 0} hits={hits or 0} misses={misses or 0} "
            f"ignored={non_cache or 0} errors={errs or 0}; "
            f"bytes_W={fmt_bytes(bytes_w)} daemon_RSS={fmt_bytes(daemon_rss)}"
        )
    )

    render_phase_breakdown(report.get("phase_profile"))

    return 0 if verdict == "PASS" else 1


def render_phase_breakdown(phase_profile: object) -> None:
    """Print a phase-breakdown table from `SessionStats.phase_profile`.

    Skipped silently when the daemon didn't populate the field (old
    PROTOCOL_VERSION) or when both hit and miss counts are zero.
    """
    if not isinstance(phase_profile, dict):
        return
    parsed = PhaseProfileRecord.from_raw(phase_profile)
    if parsed.hit_count == 0 and parsed.miss_count == 0:
        return

    # (label, total-ns, denom-count). Hit phases use hit_count for the
    # per-event average; miss phases use miss_count. The two metadata-cache
    # sub-phases are summed so the table speaks the language used in design
    # discussion ("metadata cache (source+hdrs)").
    rows = [
        ("parse_args", parsed.parse_args_ns, parsed.hit_count),
        ("build_context", parsed.build_context_ns, parsed.hit_count),
        (
            "metadata cache (source+hdrs)",
            parsed.hash_source_ns + parsed.hash_headers_ns,
            parsed.hit_count,
        ),
        ("depgraph_check", parsed.depgraph_check_ns, parsed.hit_count),
        ("request_cache_lookup", parsed.request_cache_lookup_ns, parsed.hit_count),
        ("cross_root_validate", parsed.cross_root_validate_ns, parsed.hit_count),
        ("artifact_lookup", parsed.artifact_lookup_ns, parsed.hit_count),
        ("write_output (materialize)", parsed.write_output_ns, parsed.hit_count),
        ("bookkeeping", parsed.bookkeeping_ns, parsed.hit_count),
        ("compiler_exec", parsed.compiler_exec_ns, parsed.miss_count),
        ("include_scan", parsed.include_scan_ns, parsed.miss_count),
        ("hash_all", parsed.hash_all_ns, parsed.miss_count),
        ("artifact_store", parsed.artifact_store_ns, parsed.miss_count),
    ]
    rows.sort(key=lambda r: r[1], reverse=True)

    print()
    print(
        f"### Phase breakdown (warm-side daemon — {parsed.hit_count} hits, {parsed.miss_count} misses)"
    )
    print()
    print("| Phase | Total ms | Avg per event (µs) |")
    print("| --- | ---: | ---: |")
    for label, total_ns, denom in rows:
        if total_ns == 0:
            continue
        total_ms = total_ns / 1_000_000
        if denom > 0:
            avg_us = total_ns / denom / 1_000
            avg_cell = f"{avg_us:.1f}"
        else:
            avg_cell = "—"
        print(f"| {label} | {total_ms:.1f} | {avg_cell} |")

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


def _distribution(values: list[int]) -> DistributionDict:
    """Return stable summary statistics for repeated timing samples."""
    ordered = sorted(values)
    median = statistics.median(ordered)
    deviations = [abs(value - median) for value in ordered]
    return {
        "count": len(ordered),
        "min_ms": ordered[0],
        "median_ms": median,
        "p95_ms": ordered[max(0, (len(ordered) * 95 + 99) // 100 - 1)],
        "mad_ms": statistics.median(deviations),
        "max_ms": ordered[-1],
    }


def _write_repeat_summary(
    base_dir: Path,
    samples: Sequence[tuple[Path, Mapping[str, Any]]],
    scenario: str,
    fixture: str,
) -> None:
    timings: dict[str, list[int]] = {"cold_ms": [], "warm_ms": []}
    for _sample_dir, result in samples:
        cold_key = "a_ms" if scenario == "worktree-share" else "cold_ms"
        warm_key = "b_ms" if scenario == "worktree-share" else "warm_ms"
        timings["cold_ms"].append(int(cast("int", result[cold_key])))
        timings["warm_ms"].append(int(cast("int", result[warm_key])))
    summary = {
        "schema_version": 1,
        "fixture": fixture,
        "scenario": scenario,
        "samples": [str(path.relative_to(base_dir)) for path, _ in samples],
        "distributions": {
            name: _distribution(values) for name, values in timings.items()
        },
    }
    (base_dir / "repeat-summary.json").write_text(
        json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

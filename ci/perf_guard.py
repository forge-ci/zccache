"""Fail CI when zccache performance drops below compiler-cache speed floors."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

from ci import (
    benchmark_stats,
    perf_distribution,
    perf_floor,
    perf_precision,
    perf_watchdog,
    runner_identity,
)
from ci import typed_env as _env
from ci.benchmark_records import Mode, TableRow
from ci.env_keys import EnvKey
from ci.perf_guard_records import (
    AttemptPolicy,
    AttemptRecord,
    AttemptRuns,
    AttemptSource,
    AuditLaunchFailure,
    Baseline,
    BaselineComparison,
    BenchmarkRun,
    GuardSummary,
    Language,
    LanguageMode,
    RunMetadata,
    SampleSummary,
    StatusSummary,
    ThresholdSummary,
)
from ci.perf_records import dump_record, to_json

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_OUTPUT_DIR = REPO_ROOT / "perf-guard-output"
DEFAULT_WARM_BARE_THRESHOLD = 1.5
DEFAULT_WARM_SCCACHE_THRESHOLD = 1.5
DEFAULT_COLD_BARE_THRESHOLD = 0.85
DEFAULT_COLD_SCCACHE_THRESHOLD = 1.0
DEFAULT_BARE_THRESHOLD = DEFAULT_WARM_BARE_THRESHOLD
DEFAULT_SCCACHE_THRESHOLD = DEFAULT_WARM_SCCACHE_THRESHOLD
DEFAULT_THRESHOLD = DEFAULT_WARM_BARE_THRESHOLD
DEFAULT_ATTEMPTS = 3
REQUIRED_LANGUAGES = ("c", "c++", "rust")
OPTIONAL_LANGUAGES = ("emscripten",)
KNOWN_LANGUAGES = REQUIRED_LANGUAGES + OPTIONAL_LANGUAGES
REQUIRED_MODES = (Mode.COLD, Mode.WARM)
CPP_SIBLING_REMAP_BENCHMARK = "cpp-sibling-remap"
CPP_SIBLING_REMAP_NO_FILE_SCENARIO = "Sibling-workspace no __FILE__, Warm"
CPP_SIBLING_REMAP_WITH_FILE_SCENARIO = "Sibling-workspace with __FILE__, Warm"
CPP_SIBLING_REMAP_NO_FILE_SCCACHE_THRESHOLD = 1.0
CPP_COLD_SCCACHE_THRESHOLD = 0.9
C_STATIC_LIBRARY_LINK_BENCHMARK = "c-static-library-link"
C_STATIC_LIBRARY_LINK_COLD_SCENARIO = "Static archive, Cold"
C_STATIC_LIBRARY_LINK_COLD_BARE_THRESHOLD = 0.75
C_STATIC_LIBRARY_LINK_COLD_SCCACHE_THRESHOLD = 0.75
RUST_BUILD_COLD_SCENARIO = "Build, Cold"
RUST_BUILD_COLD_BARE_THRESHOLD = 0.4
RUST_BUILD_COLD_SCCACHE_THRESHOLD = 0.6
# Issue #517: rust-workspace-link Cold ran at 0.283x bare on the 2026-05-31
# baseline (127 ms zccache vs 36 ms bare — 91 ms of daemon-side overhead on
# top of a 36 ms link). Documented in `benchmark-stats/latest.json` and
# needs an explicit floor so any further regression fails CI instead of
# silently sliding. Threshold leaves ~30% headroom under the baseline;
# tighten once the cold path is profiled and the dominant phase is fixed.
RUST_WORKSPACE_LINK_BENCHMARK = "rust-workspace-link"
RUST_WORKSPACE_LINK_COLD_SCENARIO = "Workspace staticlib link, Cold"
RUST_WORKSPACE_LINK_COLD_BARE_THRESHOLD = 0.2
RUST_WORKSPACE_LINK_COLD_SCCACHE_THRESHOLD = 0.85


@dataclass(frozen=True)
class ScenarioKey:
    benchmark: str
    scenario: str
    baseline: Baseline


@dataclass(frozen=True)
class ScenarioSample:
    attempt: int
    ratio: float
    zccache_seconds: float
    baseline_seconds: float


@dataclass
class ScenarioStatus:
    key: ScenarioKey
    benchmark_label: str
    language: str
    mode: Mode
    scenario: str
    baseline: Baseline
    baseline_label: str
    threshold: float
    best_ratio: float | None = None
    best_attempt: int | None = None
    attempts_seen: int = 0
    best_zccache_seconds: float | None = None
    best_baseline_seconds: float | None = None
    samples: list[ScenarioSample] = field(default_factory=list)
    reference_baseline_seconds: float | None = None
    # #1807: sub-millisecond warm hits are gated on this absolute zccache time,
    # not on a ratio against a runner-speed-dependent baseline.
    hit_budget_seconds: float | None = None

    def floor_for(self, sample: ScenarioSample | None) -> float:
        """The ratio floor `sample` is held to (see `ci/perf_floor.py`)."""
        if self.hit_budget_seconds is not None:
            if sample is None or sample.baseline_seconds <= 0:
                return self.threshold
            return perf_floor.hit_budget_floor(
                self.hit_budget_seconds, sample.baseline_seconds
            )
        return perf_floor.effective_floor(
            self.threshold,
            self.reference_baseline_seconds,
            None if sample is None else sample.baseline_seconds,
        )

    def sample_passed(self, sample: ScenarioSample) -> bool:
        if self.hit_budget_seconds is not None:
            return sample.zccache_seconds <= self.hit_budget_seconds
        return sample.ratio >= self.floor_for(sample)

    @property
    def passed(self) -> bool:
        if self.hit_budget_seconds is not None:
            # No numeric sample means no hit time to hold to the budget.
            return any(self.sample_passed(sample) for sample in self.samples)
        if self.reference_baseline_seconds is not None and self.samples:
            return any(self.sample_passed(sample) for sample in self.samples)
        return self.best_ratio is not None and self.best_ratio >= self.threshold


@dataclass
class GuardReport:
    statuses: list[ScenarioStatus]
    missing_requirements: list[str]
    command_failures: list[int]
    attempt_count: int
    require_all_attempts: bool = False

    def status_passed(self, status: ScenarioStatus) -> bool:
        if not status.passed:
            return False
        if not self.require_all_attempts:
            return True
        return (
            status.attempts_seen == self.attempt_count
            and len(status.samples) == self.attempt_count
            and all(status.sample_passed(sample) for sample in status.samples)
        )

    @property
    def passed(self) -> bool:
        if self.require_all_attempts:
            attempts_complete = not self.command_failures and all(
                status.attempts_seen == self.attempt_count
                and len(status.samples) == self.attempt_count
                for status in self.statuses
            )
        else:
            attempts_complete = len(self.command_failures) < self.attempt_count
        return (
            not self.missing_requirements
            and attempts_complete
            and bool(self.statuses)
            and all(self.status_passed(status) for status in self.statuses)
        )


def _benchmark_binary_command(
    benchmark_binary: Path, test_name: str | None = None
) -> list[str]:
    command = [str(benchmark_binary)]
    if test_name is not None:
        command.append(test_name)
    command.extend(["--nocapture", "--ignored", "--test-threads=1"])
    return command


def _benchmark_commands(
    language: str | None,
    benchmark_binary: Path | None = None,
    test_name: str | None = None,
) -> list[list[str]]:
    if benchmark_binary is not None:
        if test_name is not None:
            return [_benchmark_binary_command(benchmark_binary, test_name)]
        if language is None:
            return [_benchmark_binary_command(benchmark_binary)]
        return [
            _benchmark_binary_command(benchmark_binary, name)
            for name in benchmark_stats.BENCHMARK_TESTS_BY_LANGUAGE[language]
        ]
    if test_name is not None:
        return [benchmark_stats.benchmark_command_for_test(test_name)]
    if language is None:
        return benchmark_stats.benchmark_commands_for_all()
    return benchmark_stats.benchmark_commands_for_language(language)


def _format_elapsed(seconds: float) -> str:
    total = int(seconds)
    minutes, secs = divmod(total, 60)
    return f"{minutes:d}m{secs:02d}s"


def _command_label(command: list[str]) -> str:
    if len(command) >= 2 and not command[1].startswith("--"):
        return command[1]
    return Path(command[0]).name


def run_benchmarks_once(
    log_path: Path,
    language: str | None = None,
    benchmark_binary: Path | None = None,
    test_name: str | None = None,
    watchdog_config: perf_watchdog.WatchdogConfig | None = None,
) -> BenchmarkRun:
    watchdog_config = watchdog_config or perf_watchdog.config_from_env()
    returncode = 0
    commands = _benchmark_commands(language, benchmark_binary, test_name)
    total_start = time.monotonic()
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with log_path.open("w", encoding="utf-8", buffering=1) as log:
        for cmd_index, command in enumerate(commands, start=1):
            label = _command_label(command)

            def status(message: str) -> None:
                line = f"[perf-guard] {message}\n"
                log.write(line)
                log.flush()
                sys.stdout.write(line)
                sys.stdout.flush()

            status(
                (
                    f"[{cmd_index}/{len(commands)}] "
                    f"[T+{_format_elapsed(time.monotonic() - total_start)}] starting {label}"
                )
            )
            cache_dir = Path(tempfile.mkdtemp(prefix="zccache-perf-guard-cache-"))
            env = _benchmark_env(cache_dir, language)
            cmd_start = time.monotonic()
            timed_out = False
            try:
                result = perf_watchdog.run_streamed_command(
                    command,
                    cwd=REPO_ROOT,
                    env=_env.child_env(env),
                    log=log,
                    output_dir=log_path.parent,
                    cache_dir=cache_dir,
                    label=label,
                    config=watchdog_config,
                    status=status,
                )
                timed_out = result.timed_out
                cmd_returncode = result.returncode
                if cmd_returncode != 0 and returncode == 0:
                    returncode = cmd_returncode
                cmd_elapsed = time.monotonic() - cmd_start
                status(
                    (
                        f"[{cmd_index}/{len(commands)}] finished {label} "
                        f"(exit={cmd_returncode}, elapsed={_format_elapsed(cmd_elapsed)})"
                    )
                )
            finally:
                audit_label = f"{cmd_index}-{label}"
                audit_targets = perf_watchdog.audit_cache_targets(
                    cache_dir, log_path.parent, label
                )
                audit_ok = True
                for root_index, target in enumerate(audit_targets):
                    root_ok = audit_cache_logs(
                        target.root,
                        log_path.parent,
                        f"{audit_label}-root-{root_index}",
                        target.context,
                    )
                    audit_ok = root_ok and audit_ok
                if not audit_ok and returncode == 0:
                    returncode = 1
                if audit_ok:
                    perf_watchdog.preserve_runtime_logs_and_remove_cache(
                        cache_dir, log_path.parent, label
                    )
                else:
                    perf_watchdog.preserve_zccache_logs(
                        cache_dir,
                        log_path.parent / "runtime-logs" / audit_label,
                        runtime_roots_file=perf_watchdog.runtime_roots_file(
                            log_path.parent, label
                        ),
                    )
                    retained = ", ".join(str(target.root) for target in audit_targets)
                    status(f"retaining cache roots after log audit failure: {retained}")
            if timed_out:
                marker = log_path.parent.parent / ".watchdog-timeout"
                marker.write_text(f"{label}\n", encoding="utf-8")
                status(f"stopping this attempt after {label} timed out")
                break
    return BenchmarkRun(returncode, log_path.read_text(encoding="utf-8"))


def audit_cache_logs(
    cache_dir: Path,
    output_dir: Path,
    label: str,
    context: perf_watchdog.AuditContext,
) -> bool:
    """Run the Rust-owned cache-root audit before teardown.

    The report is retained beside runtime evidence and copied into the Actions
    summary by the normal perf report path; Python deliberately does not
    interpret individual lifecycle events.
    """
    command = [
        _env.get(EnvKey.ZCCACHE_CI_BIN, "zccache-ci"),
        "audit-logs",
        str(cache_dir),
        "--context",
        context.to_wire(),
    ]
    report_dir = output_dir / "log-audits"
    json_path = report_dir / f"{label}.json"
    human_path = report_dir / f"{label}.txt"
    report_dir.mkdir(parents=True, exist_ok=True)
    try:
        result = subprocess.run(
            command,
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as error:
        json_path.write_text(
            json.dumps(to_json(AuditLaunchFailure(str(error), command))) + "\n",
            encoding="utf-8",
        )
        human_path.write_text(f"log audit could not start: {error}\n", encoding="utf-8")
        _append_step_summary(
            (
                f"\n### Log audit: `{label}` ({context.to_wire()})\n\n"
                f"failed to start — reports: `{json_path}`, `{human_path}`\n"
            )
        )
        return False
    json_path.write_text(result.stdout, encoding="utf-8")
    human_report = result.stderr or "log audit produced no human report\n"
    human_path.write_text(human_report, encoding="utf-8")
    summary_report = human_report.rstrip().replace("```", "'''")
    _append_step_summary(
        (
            f"\n### Log audit: `{label}` ({context.to_wire()})\n\n"
            f"{'passed' if result.returncode == 0 else 'failed'} — "
            f"reports: `{json_path}`, `{human_path}`\n\n"
            f"```text\n{summary_report}\n```\n"
        )
    )
    return result.returncode == 0


def _benchmark_env(cache_dir: Path, language: str | None) -> dict[str, str]:
    env = _env.snapshot()
    env["ZCCACHE_CACHE_DIR"] = str(cache_dir)
    env["ZCCACHE_COMPILE_PRIORITY"] = "auto"
    # #1792: gate the same explicit delivery chain the published benchmarks
    # use (reflink, else hardlink, else copy), not the standalone AUTO.
    env["ZCCACHE_MODE"] = "REFLINK_OR_LINK_OR_COPY"
    if language is not None:
        match Language(language):
            case Language.RUST:
                env["ZCCACHE_PROFILE_RUST_MISS"] = "1"
            case Language.C | Language.CPP | Language.EMSCRIPTEN:
                # Issue #535: emit the non-rustc cold-miss profile for
                # c-static-library-link / cpp-driver-link / emscripten-link
                # cold rows so perf-guard logs include phase data the same way
                # the rust language path already does.
                env["ZCCACHE_PROFILE_CC_MISS"] = "1"
    env.pop("RUSTC_WRAPPER", None)
    return env


def _required_rows(rows: list[TableRow], languages: tuple[str, ...]) -> list[TableRow]:
    return [
        row for row in rows if row.language in languages and row.mode in REQUIRED_MODES
    ]


def _required_scenarios(languages: tuple[str, ...]) -> tuple[perf_floor.RowKey, ...]:
    if Language.CPP.to_wire() not in languages:
        return ()
    return (
        perf_floor.RowKey(
            CPP_SIBLING_REMAP_BENCHMARK, CPP_SIBLING_REMAP_WITH_FILE_SCENARIO
        ),
    )


@dataclass(frozen=True, slots=True)
class FloorPair:
    bare: float
    sccache: float

    def for_baseline(self, baseline: Baseline) -> float:
        match baseline:
            case Baseline.BARE:
                return self.bare
            case Baseline.SCCACHE:
                return self.sccache


def _dedicated_cold_floors(row: TableRow, language: Language) -> FloorPair | None:
    """Floors for cold rows whose own cost profile overrides the defaults."""
    if (
        language is Language.RUST
        and row.benchmark == "rust"
        and row.scenario == RUST_BUILD_COLD_SCENARIO
    ):
        return FloorPair(
            RUST_BUILD_COLD_BARE_THRESHOLD, RUST_BUILD_COLD_SCCACHE_THRESHOLD
        )
    if (
        language is Language.RUST
        and row.benchmark == RUST_WORKSPACE_LINK_BENCHMARK
        and row.scenario == RUST_WORKSPACE_LINK_COLD_SCENARIO
    ):
        return FloorPair(
            RUST_WORKSPACE_LINK_COLD_BARE_THRESHOLD,
            RUST_WORKSPACE_LINK_COLD_SCCACHE_THRESHOLD,
        )
    if (
        language is Language.C
        and row.benchmark == C_STATIC_LIBRARY_LINK_BENCHMARK
        and row.scenario == C_STATIC_LIBRARY_LINK_COLD_SCENARIO
    ):
        return FloorPair(
            C_STATIC_LIBRARY_LINK_COLD_BARE_THRESHOLD,
            C_STATIC_LIBRARY_LINK_COLD_SCCACHE_THRESHOLD,
        )
    return None


def _comparison_threshold(
    row: TableRow,
    baseline: Baseline,
    default_floors: FloorPair,
    *,
    apply_warm_ratchet: bool = False,
) -> float:
    if apply_warm_ratchet and row.mode is Mode.WARM:
        # #1773: release-profile ratchet. Takes priority over the generic
        # 1.5x default for every row it has hosted samples for; rows without
        # samples (e.g. emscripten) fall through to the checks below.
        warm_floor = perf_floor.warm_ratio_floor(
            row.benchmark, row.scenario, baseline.to_wire()
        )
        if warm_floor is not None:
            return warm_floor
    language = Language(row.language)
    if row.mode is Mode.COLD:
        dedicated = _dedicated_cold_floors(row, language)
        if dedicated is not None:
            return dedicated.for_baseline(baseline)
    if baseline is Baseline.SCCACHE and language is Language.CPP:
        match row.mode:
            case Mode.COLD:
                return CPP_COLD_SCCACHE_THRESHOLD
            case Mode.WARM:
                if (
                    row.benchmark == CPP_SIBLING_REMAP_BENCHMARK
                    and row.scenario == CPP_SIBLING_REMAP_NO_FILE_SCENARIO
                ):
                    return CPP_SIBLING_REMAP_NO_FILE_SCCACHE_THRESHOLD
    return default_floors.for_baseline(baseline)


def _baseline_comparisons(row: TableRow) -> tuple[BaselineComparison, ...]:
    return (
        BaselineComparison(
            Baseline.BARE, row.bare_label, row.zccache_vs_bare_ratio, row.bare_seconds
        ),
        BaselineComparison(
            Baseline.SCCACHE,
            Baseline.SCCACHE.to_wire(),
            row.zccache_vs_sccache_ratio,
            row.sccache_seconds,
        ),
    )


def _record_comparison(
    status: ScenarioStatus,
    attempt: int,
    zccache_seconds: float | None,
    comparison: BaselineComparison,
) -> None:
    """Count one attempt against `status` and keep its best and raw samples."""
    status.attempts_seen += 1
    ratio = comparison.ratio
    baseline_seconds = comparison.baseline_seconds
    if ratio is None:
        return
    if zccache_seconds is not None and baseline_seconds is not None:
        status.samples.append(
            ScenarioSample(
                attempt=attempt,
                ratio=float(ratio),
                zccache_seconds=float(zccache_seconds),
                baseline_seconds=float(baseline_seconds),
            )
        )
    if status.best_ratio is None or ratio > status.best_ratio:
        status.best_ratio = float(ratio)
        status.best_attempt = attempt
        if zccache_seconds is not None:
            status.best_zccache_seconds = float(zccache_seconds)
        if baseline_seconds is not None:
            status.best_baseline_seconds = float(baseline_seconds)


def evaluate_attempts(
    attempts: list[list[TableRow]],
    *,
    threshold: float | None = None,
    bare_threshold: float = DEFAULT_BARE_THRESHOLD,
    sccache_threshold: float = DEFAULT_SCCACHE_THRESHOLD,
    cold_bare_threshold: float = DEFAULT_COLD_BARE_THRESHOLD,
    cold_sccache_threshold: float = DEFAULT_COLD_SCCACHE_THRESHOLD,
    command_failures: list[int] | None = None,
    languages: tuple[str, ...] = REQUIRED_LANGUAGES,
    require_coverage: bool = True,
    require_all_attempts: bool = False,
    apply_warm_ratchet: bool = False,
) -> GuardReport:
    if threshold is not None:
        bare_threshold = threshold
        sccache_threshold = threshold
        cold_bare_threshold = threshold
        cold_sccache_threshold = threshold
    statuses: dict[ScenarioKey, ScenarioStatus] = {}
    language_modes: set[LanguageMode] = set()
    seen_scenarios: set[perf_floor.RowKey] = set()

    for attempt_index, rows in enumerate(attempts, start=1):
        for row in _required_rows(rows, languages):
            language_modes.add(LanguageMode(row.language, row.mode))
            seen_scenarios.add(perf_floor.RowKey(row.benchmark, row.scenario))
            match row.mode:
                case Mode.COLD:
                    default_floors = FloorPair(
                        cold_bare_threshold, cold_sccache_threshold
                    )
                    hit_budget = None
                case Mode.WARM:
                    default_floors = FloorPair(bare_threshold, sccache_threshold)
                    hit_budget = (
                        perf_floor.warm_hit_budget_seconds(row.benchmark, row.scenario)
                        if apply_warm_ratchet
                        else None
                    )
            for comparison in _baseline_comparisons(row):
                key = ScenarioKey(row.benchmark, row.scenario, comparison.baseline)
                status = statuses.get(key)
                if status is None:
                    status = ScenarioStatus(
                        key=key,
                        benchmark_label=row.benchmark_label,
                        language=row.language,
                        mode=row.mode,
                        scenario=row.scenario,
                        baseline=comparison.baseline,
                        baseline_label=comparison.label,
                        threshold=_comparison_threshold(
                            row,
                            comparison.baseline,
                            default_floors,
                            apply_warm_ratchet=apply_warm_ratchet,
                        ),
                        reference_baseline_seconds=perf_floor.reference_bare_seconds(
                            key.benchmark, key.scenario, key.baseline.to_wire()
                        ),
                        hit_budget_seconds=hit_budget,
                    )
                    statuses[key] = status
                _record_comparison(
                    status, attempt_index, row.zccache_seconds, comparison
                )

    if require_coverage:
        missing = [
            required.to_wire()
            for language in languages
            for mode in REQUIRED_MODES
            if (required := LanguageMode(language, mode)) not in language_modes
        ]
        missing.extend(
            f"{required.benchmark} / {required.scenario}"
            for required in _required_scenarios(languages)
            if required not in seen_scenarios
        )
    else:
        missing = []

    ordered = sorted(
        statuses.values(),
        key=lambda item: (
            item.language,
            item.benchmark_label,
            REQUIRED_MODES.index(item.mode),
            item.scenario,
            item.baseline.to_wire(),
        ),
    )
    return GuardReport(
        statuses=ordered,
        missing_requirements=missing,
        command_failures=command_failures or [],
        attempt_count=len(attempts),
        require_all_attempts=require_all_attempts,
    )


def _format_seconds(value: float | None) -> str:
    if value is None:
        return "n/a"
    if value >= 1.0:
        return f"{value:.3f}s"
    return f"{value * 1000:.1f}ms"


def _selected_sample(
    report: GuardReport, status: ScenarioStatus
) -> ScenarioSample | None:
    if not status.samples:
        return None
    selector = min if report.require_all_attempts else max
    return selector(
        status.samples, key=lambda sample: sample.ratio / status.floor_for(sample)
    )


def format_report(
    report: GuardReport,
    bare_threshold: float,
    sccache_threshold: float,
    cold_bare_threshold: float = DEFAULT_COLD_BARE_THRESHOLD,
    cold_sccache_threshold: float = DEFAULT_COLD_SCCACHE_THRESHOLD,
) -> str:
    lines = [
        "## zccache perf guard",
        "",
        f"Warm bare threshold: bare compiler / zccache >= {bare_threshold:.2f}x",
        f"Warm sccache threshold: pinned sccache / zccache >= {sccache_threshold:.2f}x",
        f"Cold bare threshold: bare compiler / zccache >= {cold_bare_threshold:.2f}x",
        f"Cold sccache threshold: pinned sccache / zccache >= {cold_sccache_threshold:.2f}x",
        "",
        "| Status | Language | Benchmark | Scenario | Baseline | zccache | baseline | Ratio | Threshold | Attempt | Seen |",
        "|---|---|---|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    for status in report.statuses:
        sample = _selected_sample(report, status)
        state = "PASS" if report.status_passed(status) else "FAIL"
        ratio = "n/a" if sample is None else f"{sample.ratio:.3f}x"
        zc_time = _format_seconds(None if sample is None else sample.zccache_seconds)
        bl_time = _format_seconds(None if sample is None else sample.baseline_seconds)
        attempt = "n/a" if sample is None else str(sample.attempt)
        lines.append(
            (
                "| "
                f"{state} | {status.language} | {status.benchmark_label} | "
                f"{status.scenario} | {status.baseline_label} | {zc_time} | {bl_time} | {ratio} | "
                f"{status.floor_for(sample):.2f}x | {attempt} | {status.attempts_seen} |"
            )
        )

    if report.missing_requirements:
        lines.extend(["", "### Missing required coverage", ""])
        lines.extend(f"- {item}" for item in report.missing_requirements)

    if report.command_failures:
        lines.extend(["", "### Failed benchmark attempts", ""])
        lines.extend(f"- Attempt {attempt}" for attempt in report.command_failures)

    lines.extend(["", format_benchmark_summary(report).rstrip()])

    return "\n".join(lines) + "\n"


def _format_status_check(report: GuardReport, status: ScenarioStatus) -> str:
    sample = _selected_sample(report, status)
    actual = "n/a" if sample is None else f"{sample.ratio:.3f}x"
    zc_time = _format_seconds(None if sample is None else sample.zccache_seconds)
    bl_time = _format_seconds(None if sample is None else sample.baseline_seconds)
    floor = status.floor_for(sample)
    rebased = ""
    if floor != status.threshold and status.reference_baseline_seconds is not None:
        # #1445: say why the floor moved, so a fast-runner pass is not
        # mistaken for a weaker gate.
        reference = status.reference_baseline_seconds
        rebased = (
            f" ({status.threshold:.2f}x floor re-based: this runner's bare run beat "
            f"the {_format_seconds(reference)} reference, so zccache keeps the "
            f"{_format_seconds((1 / status.threshold - 1) * reference)} added-time budget)"
        )
    if status.hit_budget_seconds is not None:
        # #1807: say why this row is not a ratio floor, so the absolute budget
        # is not mistaken for a ratio that quietly went missing.
        return (
            f"{status.language} {status.benchmark_label} / {status.scenario} "
            f"vs {status.baseline_label}: expected zccache hit <= "
            f"{_format_seconds(status.hit_budget_seconds)} (absolute warm-hit "
            f"budget; the ratio against a sub-millisecond hit tracks runner "
            f"speed, not zccache), actual {zc_time} "
            f"(ratio {actual} vs baseline {bl_time})"
        )
    return (
        f"{status.language} {status.benchmark_label} / {status.scenario} "
        f"vs {status.baseline_label}: expected >= {floor:.2f}x{rebased}, "
        f"actual {actual} (zccache {zc_time} vs baseline {bl_time})"
    )


def format_floor_margin(status: ScenarioStatus, sample: ScenarioSample | None) -> str:
    """How much faster zccache had to be for this check to clear its floor.

    Derived arithmetic on numbers already in the report -- no calibration
    constant. Ratios here are `baseline / zccache`, so the passing time is
    `baseline / threshold` and the margin is how far the observed time
    overshot it.

    The point is to make an unresolvable assertion self-evident. "0.849x vs a
    0.85x floor" reads like a near miss until you see it is 11ms on a 7s
    benchmark; a driver-link row failing by 4ms on a 46ms baseline is asking
    a shared runner to resolve single-digit milliseconds, which is the
    substance of #1445. Stating the margin lets a reader judge that without
    picking a resolvability threshold here.
    """
    if sample is None:
        return ""
    floor = status.floor_for(sample)
    if floor <= 0:
        return ""
    required = sample.baseline_seconds / floor
    overshoot = sample.zccache_seconds - required
    if overshoot <= 0:
        return ""
    return _format_seconds(overshoot)


def format_attempt_spread(status: ScenarioStatus) -> str:
    """Ratios for every retained attempt, in attempt order.

    Empty when there is nothing to compare -- fewer than two samples means
    there is no spread to report and the caller should say nothing.

    A single "actual 0.849x" cannot distinguish a regression from run-to-run
    variance, so reading the failure meant downloading the job log and
    diffing against neighbouring commits (#1445). The distribution is already
    retained on `status.samples` (#1115); this only renders it.
    """
    if len(status.samples) < 2:
        return ""
    ordered = sorted(status.samples, key=lambda sample: sample.attempt)
    return ", ".join(f"{sample.ratio:.3f}x" for sample in ordered)


def _format_status_summary_line(report: GuardReport, status: ScenarioStatus) -> str:
    sample = _selected_sample(report, status)
    attempt = "n/a" if sample is None else str(sample.attempt)
    state = "PASS" if report.status_passed(status) else "FAIL"
    attempt_label = "worst" if report.require_all_attempts else "best"
    spread = format_attempt_spread(status)
    spread_note = f"; ratios {spread}" if spread else ""
    return (
        f"- {state}: {_format_status_check(report, status)} "
        f"({attempt_label} attempt {attempt}; seen {status.attempts_seen}{spread_note})"
    )


def format_benchmark_summary(report: GuardReport) -> str:
    passed = [status for status in report.statuses if report.status_passed(status)]
    failed = [status for status in report.statuses if not report.status_passed(status)]
    lines = [
        "### Benchmark summary",
        "",
        f"- Passed checks: {len(passed)}",
        f"- Failed checks: {len(failed)}",
    ]

    if report.missing_requirements:
        lines.append(f"- Missing coverage: {', '.join(report.missing_requirements)}")
    else:
        lines.append("- Missing coverage: none")

    if report.command_failures:
        attempts = ", ".join(str(attempt) for attempt in report.command_failures)
        lines.append(f"- Failed benchmark attempts: {attempts}")
    else:
        lines.append("- Failed benchmark attempts: none")

    if failed:
        lines.extend(["", "#### Failed checks", ""])
        lines.extend(_format_status_summary_line(report, status) for status in failed)

    if passed:
        lines.extend(["", "#### Passed checks", ""])
        lines.extend(_format_status_summary_line(report, status) for status in passed)

    return "\n".join(lines) + "\n"


def _selected_margin(
    report: GuardReport, status: ScenarioStatus, missing: float
) -> float:
    sample = _selected_sample(report, status)
    if sample is None:
        return missing
    return sample.ratio / status.floor_for(sample)


def format_final_status(report: GuardReport) -> str:
    if report.passed:
        weakest = min(
            report.statuses,
            key=lambda status: _selected_margin(report, status, float("inf")),
        )
        return (
            "PERF GUARD OK: all checks meet configured floors; weakest check "
            f"{_format_status_check(report, weakest)}."
        )

    if report.require_all_attempts:
        if report.command_failures:
            attempts = ", ".join(str(attempt) for attempt in report.command_failures)
            return (
                "PERF GUARD FAILED: distribution mode requires every benchmark "
                f"attempt to succeed; failed attempts: {attempts}."
            )
        incomplete = [
            status
            for status in report.statuses
            if status.attempts_seen != report.attempt_count
            or len(status.samples) != report.attempt_count
        ]
        if incomplete:
            first = incomplete[0]
            return (
                "PERF GUARD FAILED: distribution mode requires complete numeric "
                f"samples for every attempt; {first.language} {first.benchmark_label} / "
                f"{first.scenario} vs {first.baseline_label} retained "
                f"{len(first.samples)}/{report.attempt_count}."
            )

    failed_statuses = [
        status for status in report.statuses if not report.status_passed(status)
    ]
    if failed_statuses:
        worst = min(
            failed_statuses,
            key=lambda status: _selected_margin(report, status, -1.0),
        )
        count = len(failed_statuses)
        spread = format_attempt_spread(worst)
        spread_note = f" Attempt ratios: {spread}." if spread else ""
        margin = format_floor_margin(worst, _selected_sample(report, worst))
        margin_note = f" Missed the floor by {margin}." if margin else ""
        return (
            f"PERF GUARD FAILED: {count} check{'s' if count != 1 else ''} "
            f"below floor; worst {_format_status_check(report, worst)}."
            f"{margin_note}{spread_note}"
        )

    if report.missing_requirements:
        missing = ", ".join(report.missing_requirements)
        return f"PERF GUARD FAILED: missing required benchmark coverage for {missing}."

    if report.command_failures:
        attempts = ", ".join(str(attempt) for attempt in report.command_failures)
        return (
            "PERF GUARD FAILED: benchmark command failed on all "
            f"{report.attempt_count} attempt{'s' if report.attempt_count != 1 else ''} "
            f"({attempts})."
        )

    return "PERF GUARD FAILED: no benchmark rows were parsed."


def format_distribution_report(report: GuardReport) -> str:
    return perf_distribution.format_markdown(report.statuses)


def _status_summary(report: GuardReport, status: ScenarioStatus) -> StatusSummary:
    return StatusSummary(
        passed=report.status_passed(status),
        benchmark=status.key.benchmark,
        benchmark_label=status.benchmark_label,
        language=status.language,
        mode=status.mode,
        scenario=status.scenario,
        baseline=status.baseline,
        baseline_label=status.baseline_label,
        threshold=status.threshold,
        reference_baseline_seconds=status.reference_baseline_seconds,
        hit_budget_seconds=status.hit_budget_seconds,
        best_ratio=status.best_ratio,
        best_attempt=status.best_attempt,
        attempts_seen=status.attempts_seen,
        samples=[
            SampleSummary(
                attempt=sample.attempt,
                ratio=sample.ratio,
                floor=status.floor_for(sample),
                zccache_seconds=sample.zccache_seconds,
                baseline_seconds=sample.baseline_seconds,
                attempt_json=f"attempt-{sample.attempt}.json",
                raw_log=(
                    f"attempt-{sample.attempt}.log"
                    if report.require_all_attempts
                    else None
                ),
            )
            for sample in status.samples
        ],
        distributions=(
            perf_distribution.status_distributions(status) if status.samples else None
        ),
    )


def format_report_json(
    report: GuardReport,
    bare_threshold: float,
    sccache_threshold: float,
    languages: tuple[str, ...] = REQUIRED_LANGUAGES,
    *,
    cold_bare_threshold: float = DEFAULT_COLD_BARE_THRESHOLD,
    cold_sccache_threshold: float = DEFAULT_COLD_SCCACHE_THRESHOLD,
    metadata: RunMetadata | None = None,
) -> str:
    """The text of `perf-guard-summary.json`."""
    return dump_record(
        GuardSummary(
            schema_version=2,
            passed=report.passed,
            attempt_policy=(
                AttemptPolicy.ALL_REQUIRED
                if report.require_all_attempts
                else AttemptPolicy.BEST_PASSING
            ),
            languages=list(languages),
            thresholds=ThresholdSummary(
                bare=bare_threshold,
                sccache=sccache_threshold,
                cold_bare=cold_bare_threshold,
                cold_sccache=cold_sccache_threshold,
            ),
            attempt_count=report.attempt_count,
            command_failures=report.command_failures,
            missing_requirements=report.missing_requirements,
            statuses=[_status_summary(report, status) for status in report.statuses],
            metadata=metadata,
        )
    )


def _write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def write_attempt_json(
    output_dir: Path,
    attempt: int,
    rows: list[TableRow],
    returncode: int | None,
    *,
    source: AttemptSource,
    language: str | None = None,
) -> None:
    _write_text(
        output_dir / f"attempt-{attempt}.json",
        dump_record(
            AttemptRecord(
                schema_version=1,
                attempt=attempt,
                recorded_at_unix_ns=time.time_ns(),
                source=source,
                language=language,
                returncode=returncode,
                row_count=len(rows),
                rows=rows,
            )
        ),
    )


def write_report_json(
    output_dir: Path,
    report: GuardReport,
    bare_threshold: float,
    sccache_threshold: float,
    languages: tuple[str, ...] = REQUIRED_LANGUAGES,
    *,
    cold_bare_threshold: float = DEFAULT_COLD_BARE_THRESHOLD,
    cold_sccache_threshold: float = DEFAULT_COLD_SCCACHE_THRESHOLD,
    metadata: RunMetadata | None = None,
) -> None:
    _write_text(
        output_dir / "perf-guard-summary.json",
        format_report_json(
            report,
            bare_threshold,
            sccache_threshold,
            languages,
            cold_bare_threshold=cold_bare_threshold,
            cold_sccache_threshold=cold_sccache_threshold,
            metadata=metadata,
        ),
    )


def write_final_status(output_dir: Path, final_status: str) -> None:
    path = output_dir / "perf-guard-result.txt"
    path.write_text(final_status + "\n", encoding="utf-8")


def _append_step_summary(markdown: str) -> None:
    summary_path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if not summary_path:
        return
    with open(summary_path, "a", encoding="utf-8") as handle:
        handle.write(markdown)


def parse_attempt_log(text: str) -> list[TableRow]:
    """Parse one benchmark attempt's output into guard rows."""
    return perf_precision.apply_metric_precision(
        benchmark_stats.parse_benchmark_log(text), text
    )


def parse_runner_identity(text: str) -> list[runner_identity.RunnerIdentity]:
    """Parse the runner-identity block(s) from a Perf Guard job log (#1861)."""
    return runner_identity.parse_runner_identity(text)


def _load_input_log(path: Path) -> list[list[TableRow]]:
    text = path.read_text(encoding="utf-8")
    return [parse_attempt_log(text)]


def collect_run_metadata(command: list[str]) -> RunMetadata:
    benchmark = benchmark_stats.collect_metadata()
    dirty = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    return RunMetadata(
        benchmark=benchmark,
        dirty=dirty.returncode != 0 or bool(dirty.stdout.strip()),
        command=command,
    )


def _run_attempts(
    output_dir: Path,
    attempts: int,
    bare_threshold: float,
    sccache_threshold: float,
    cold_bare_threshold: float,
    cold_sccache_threshold: float,
    languages: tuple[str, ...],
    benchmark_language: str | None,
    benchmark_binary: Path | None,
    test_name: str | None = None,
    require_coverage: bool = True,
    collect_all_attempts: bool = False,
    apply_warm_ratchet: bool = False,
) -> AttemptRuns:
    parsed_attempts: list[list[TableRow]] = []
    command_failures: list[int] = []

    for attempt in range(1, attempts + 1):
        log_path = output_dir / f"attempt-{attempt}.log"
        print(f"=== Perf guard attempt {attempt}/{attempts} ===")
        run = run_benchmarks_once(
            log_path, benchmark_language, benchmark_binary, test_name
        )
        returncode = run.returncode
        rows = parse_attempt_log(run.output)
        parsed_attempts.append(rows)
        write_attempt_json(
            output_dir,
            attempt,
            rows,
            returncode,
            source=(
                AttemptSource.BENCHMARK_BINARY
                if benchmark_binary
                else AttemptSource.BENCHMARK_RUN
            ),
            language=benchmark_language,
        )
        if returncode != 0:
            command_failures.append(attempt)
        if returncode == perf_watchdog.TIMEOUT_EXIT_CODE:
            break

        interim = evaluate_attempts(
            parsed_attempts,
            bare_threshold=bare_threshold,
            sccache_threshold=sccache_threshold,
            cold_bare_threshold=cold_bare_threshold,
            cold_sccache_threshold=cold_sccache_threshold,
            command_failures=command_failures,
            languages=languages,
            require_coverage=require_coverage,
            apply_warm_ratchet=apply_warm_ratchet,
        )
        if not collect_all_attempts and returncode == 0 and interim.passed:
            break

    return AttemptRuns(parsed_attempts, command_failures)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--input-log", type=Path, help="Evaluate a saved benchmark log."
    )
    parser.add_argument(
        "--run-benchmarks", action="store_true", help="Run perf benchmarks."
    )
    parser.add_argument("--output-dir", type=Path, default=DEFAULT_OUTPUT_DIR)
    parser.add_argument(
        "--threshold", type=float, help="Set all thresholds to this value."
    )
    parser.add_argument(
        "--bare-threshold",
        type=float,
        default=DEFAULT_BARE_THRESHOLD,
        help="Warm-row bare compiler / zccache floor.",
    )
    parser.add_argument(
        "--sccache-threshold",
        type=float,
        default=DEFAULT_SCCACHE_THRESHOLD,
        help="Warm-row pinned sccache / zccache floor.",
    )
    parser.add_argument(
        "--cold-bare-threshold",
        type=float,
        default=DEFAULT_COLD_BARE_THRESHOLD,
        help="Cold-row bare compiler / zccache floor.",
    )
    parser.add_argument(
        "--cold-sccache-threshold",
        type=float,
        default=DEFAULT_COLD_SCCACHE_THRESHOLD,
        help="Cold-row pinned sccache / zccache floor.",
    )
    parser.add_argument("--attempts", type=int, default=DEFAULT_ATTEMPTS)
    parser.add_argument(
        "--collect-all-attempts",
        action="store_true",
        help="Run every requested attempt and require every sample to pass.",
    )
    parser.add_argument(
        "--benchmark-binary",
        type=Path,
        help="Run a prebuilt perf_bench_test binary instead of invoking cargo test.",
    )
    parser.add_argument(
        "--language",
        choices=KNOWN_LANGUAGES,
        help="Run and require only one benchmark language.",
    )
    parser.add_argument(
        "--test",
        help="Run a single benchmark test by name (requires --language).",
    )
    args = parser.parse_args()

    if args.threshold is not None:
        args.bare_threshold = args.threshold
        args.sccache_threshold = args.threshold
        args.cold_bare_threshold = args.threshold
        args.cold_sccache_threshold = args.threshold
    if args.bare_threshold <= 0:
        parser.error("--bare-threshold must be greater than zero")
    if args.sccache_threshold <= 0:
        parser.error("--sccache-threshold must be greater than zero")
    if args.cold_bare_threshold <= 0:
        parser.error("--cold-bare-threshold must be greater than zero")
    if args.cold_sccache_threshold <= 0:
        parser.error("--cold-sccache-threshold must be greater than zero")
    if args.attempts < 1:
        parser.error("--attempts must be at least 1")
    if bool(args.input_log) == bool(args.run_benchmarks):
        parser.error("use exactly one of --input-log or --run-benchmarks")
    if args.benchmark_binary and not args.run_benchmarks:
        parser.error("--benchmark-binary requires --run-benchmarks")
    if args.collect_all_attempts and not args.run_benchmarks:
        parser.error("--collect-all-attempts requires --run-benchmarks")
    if args.benchmark_binary and not args.benchmark_binary.is_file():
        parser.error(f"--benchmark-binary does not exist: {args.benchmark_binary}")
    if args.test and not args.language:
        parser.error("--test requires --language")
    if args.test:
        known_tests = benchmark_stats.BENCHMARK_TESTS_BY_LANGUAGE.get(args.language, ())
        if args.test not in known_tests:
            parser.error(
                (
                    f"--test {args.test!r} is not a known test for language {args.language!r}; "
                    f"known tests: {', '.join(known_tests)}"
                )
            )

    languages = (args.language,) if args.language else REQUIRED_LANGUAGES
    require_coverage = args.test is None
    args.output_dir.mkdir(parents=True, exist_ok=True)
    if args.input_log:
        attempts = _load_input_log(args.input_log)
        write_attempt_json(
            args.output_dir,
            1,
            attempts[0],
            None,
            source=AttemptSource.INPUT_LOG,
            language=args.language,
        )
        command_failures: list[int] = []
    else:
        runs = _run_attempts(
            args.output_dir,
            args.attempts,
            args.bare_threshold,
            args.sccache_threshold,
            args.cold_bare_threshold,
            args.cold_sccache_threshold,
            languages,
            args.language,
            args.benchmark_binary,
            test_name=args.test,
            require_coverage=require_coverage,
            collect_all_attempts=args.collect_all_attempts,
            apply_warm_ratchet=True,
        )
        attempts, command_failures = runs.rows, runs.command_failures

    report = evaluate_attempts(
        attempts,
        bare_threshold=args.bare_threshold,
        sccache_threshold=args.sccache_threshold,
        cold_bare_threshold=args.cold_bare_threshold,
        cold_sccache_threshold=args.cold_sccache_threshold,
        command_failures=command_failures,
        languages=languages,
        require_coverage=require_coverage,
        require_all_attempts=args.collect_all_attempts,
        apply_warm_ratchet=True,
    )
    markdown = format_report(
        report,
        args.bare_threshold,
        args.sccache_threshold,
        args.cold_bare_threshold,
        args.cold_sccache_threshold,
    )
    if args.collect_all_attempts:
        markdown += "\n" + format_distribution_report(report)
    final_status = format_final_status(report)
    report_path = args.output_dir / "perf-guard-summary.md"
    report_path.write_text(markdown + "\n" + final_status + "\n", encoding="utf-8")
    write_report_json(
        args.output_dir,
        report,
        args.bare_threshold,
        args.sccache_threshold,
        languages,
        cold_bare_threshold=args.cold_bare_threshold,
        cold_sccache_threshold=args.cold_sccache_threshold,
        metadata=collect_run_metadata([sys.executable, *sys.argv])
        if args.collect_all_attempts
        else None,
    )
    write_final_status(args.output_dir, final_status)
    print(markdown)
    print(final_status)
    _append_step_summary(markdown + "\n" + final_status + "\n")

    return 0 if report.passed else 1


if __name__ == "__main__":
    raise SystemExit(main())

"""Generate durable zccache benchmark stats artifacts.

The benchmark runner reuses `perf_bench_test` and turns its markdown tables into
generated files suitable for publishing from an orphan branch:

- `index.html` for humans
- `latest.json` for machines
- `benchmark-c.jpg`, `benchmark-cpp.jpg`, and `benchmark-rust.jpg` for README embedding
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Sequence
from dataclasses import dataclass
from html import escape
from pathlib import Path
from typing import Any

from ci import benchmark_history, benchmark_metrics
from ci import typed_env as _env
from ci.benchmark_metrics import BenchmarkReport, BenchmarkResult
from ci.benchmark_records import (
    BenchmarkMetadata,
    BenchmarkTable,
    ChartKey,
    ChartRow,
    DisplayedComparison,
    MaterializationMode,
    Mode,
    RunnerMetadata,
    ScaleReference,
    ScaleSource,
    Series,
    SeriesBytes,
    SeriesSeconds,
    TableRow,
    VersionsMetadata,
)
from ci.env_keys import EnvKey


@dataclass(frozen=True, slots=True)
class SeriesColorPair:
    cold: str
    warm: str


REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_OUTPUT_DIR = REPO_ROOT / "benchmark-stats"
DEFAULT_PAGES_URL = "https://zackees.github.io/zccache/"
DEFAULT_RAW_IMAGE_BASE_URL = (
    "https://raw.githubusercontent.com/zackees/zccache/benchmark-stats"
)
BENCHMARK_STATS_BRANCH_URL = "https://github.com/zackees/zccache/tree/benchmark-stats"
# #1792: the delivery chain the published numbers were measured under, named
# explicitly: reflink, else hardlink, else copy. zccache's standalone AUTO is
# reflink-else-copy; soldr and these benchmarks use the full chain.
BENCHMARK_MATERIALIZATION_MODE = "REFLINK_OR_LINK_OR_COPY"
PUBLISHED_MATERIALIZATION = MaterializationMode(BENCHMARK_MATERIALIZATION_MODE)
LANGUAGES = ("c", "c++", "emscripten", "rust")
LANGUAGE_LABELS = {
    "c": "C",
    "c++": "C++",
    "emscripten": "Emscripten",
    "rust": "Rust",
}
LANGUAGE_IMAGE_FILES = {
    "c": "benchmark-c.jpg",
    "c++": "benchmark-cpp.jpg",
    "emscripten": "benchmark-emscripten.jpg",
    "rust": "benchmark-rust.jpg",
}
RATIO_COLORS = {
    "faster": "#3fb950",
    "slower": "#f85149",
    "neutral": "#8b949e",
}
# Display-rounded zeroes above this speedup are still suspicious enough to
# treat as missing data. This preserves the #443 guard against broken timing
# while allowing legitimate sub-millisecond warm cache hits such as 87x-96x.
MAX_DISPLAY_ROUNDED_ZERO_RATIO = 1000.0
ANSI_CSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
SOLDR_TABLE_PREFIX_RE = re.compile(r"^\d+(?:\.\d+)?\s+(?=## |\|)")
# `--release`: chart the optimized daemon users run, matching Perf Guard and
# the standalone campaign; a dev-profile bench overstates zccache's overhead.
BENCHMARK_BASE_COMMAND = [
    "soldr",
    "cargo",
    "test",
    "--release",
    "-p",
    "zccache",
    "--test",
    "perf_bench_test",
]
BENCHMARK_TESTS_BY_LANGUAGE = {
    "c": (
        "perf_c_zccache_vs_bare",
        "perf_c_archive_link",
    ),
    "c++": (
        "perf_warm_cache_zccache_vs_sccache",
        "perf_response_file",
        "perf_cpp_sibling_remap_warm",
        "perf_cpp_driver_link",
    ),
    "emscripten": (
        "perf_emcc_warm_cache_zccache_vs_sccache",
        "perf_emcc_sibling_remap_warm",
        "perf_emcc_link",
    ),
    "rust": (
        "perf_rustc_zccache_vs_sccache",
        "perf_rustc_sibling_remap_warm",
        "perf_rust_workspace_link",
    ),
}
TABLES: dict[str, BenchmarkTable] = {
    "## C Benchmark:": BenchmarkTable(
        id="c-inline",
        label="C inline args",
        language="c",
        bare_label="Bare clang",
    ),
    "## C Static-Library Link Benchmark:": BenchmarkTable(
        id="c-static-library-link",
        label="C static-library link",
        language="c",
        bare_label="Bare ar",
    ),
    "## Benchmark:": BenchmarkTable(
        id="cpp-inline",
        label="C++ inline args",
        language="c++",
        bare_label="Bare clang",
    ),
    "## Response-File Benchmark:": BenchmarkTable(
        id="cpp-response-file",
        label="C++ response files",
        language="c++",
        bare_label="Bare clang",
    ),
    "## C++ Sibling-Workspace Remap Benchmark:": BenchmarkTable(
        id="cpp-sibling-remap",
        label="C++ sibling git remap",
        language="c++",
        bare_label="Bare clang",
    ),
    "## C++ Driver-Link Benchmark:": BenchmarkTable(
        id="cpp-driver-link",
        label="C++ driver link",
        language="c++",
        bare_label="Bare clang++",
    ),
    "## Emscripten Benchmark:": BenchmarkTable(
        id="emscripten",
        label="Emscripten em++",
        language="emscripten",
        bare_label="Bare em++",
    ),
    "## Emscripten Sibling-Workspace Remap Benchmark:": BenchmarkTable(
        id="emscripten-sibling-remap",
        label="Emscripten sibling git remap",
        language="emscripten",
        bare_label="Bare em++",
    ),
    "## Emscripten Link Benchmark:": BenchmarkTable(
        id="emscripten-link",
        label="Emscripten link",
        language="emscripten",
        bare_label="Bare em++",
    ),
    "## Rust Benchmark:": BenchmarkTable(
        id="rust",
        label="Rust rustc",
        language="rust",
        bare_label="Bare rustc",
    ),
    "## Rust Sibling-Workspace Remap Benchmark:": BenchmarkTable(
        id="rust-sibling-remap",
        label="Rust sibling git remap",
        language="rust",
        bare_label="Bare rustc",
    ),
    "## Rust Workspace Link Benchmark:": BenchmarkTable(
        id="rust-workspace-link",
        label="Rust workspace link",
        language="rust",
        bare_label="Bare rustc",
    ),
}


def benchmark_command_for_test(test_name: str) -> list[str]:
    return [
        *BENCHMARK_BASE_COMMAND,
        "--",
        test_name,
        "--nocapture",  # ci-lint: allow RUST-017 one timed benchmark; output is the result
        "--ignored",
        "--test-threads=1",
    ]


def benchmark_commands_for_language(language: str) -> list[list[str]]:
    try:
        test_names = BENCHMARK_TESTS_BY_LANGUAGE[language]
    except KeyError as exc:
        supported = ", ".join(sorted(BENCHMARK_TESTS_BY_LANGUAGE))
        message = f"unsupported benchmark language {language!r}; expected {supported}"
        raise ValueError(message) from exc
    return [benchmark_command_for_test(test_name) for test_name in test_names]


def benchmark_commands_for_all() -> list[list[str]]:
    """Return only the benchmark tests represented in the published report."""
    return [
        benchmark_command_for_test(test_name)
        for language in LANGUAGES
        for test_name in BENCHMARK_TESTS_BY_LANGUAGE[language]
    ]


def _utc_now() -> str:
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat()


def _run_quiet(cmd: list[str], cwd: Path = REPO_ROOT) -> str | None:
    try:
        result = subprocess.run(
            cmd,
            cwd=cwd,
            text=True,
            encoding="utf-8",
            errors="replace",
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )
    except OSError:
        return None
    output = result.stdout.strip()
    if result.returncode != 0:
        return output or None
    return output or None


def _first_line(value: str | None) -> str | None:
    if not value:
        return None
    for line in value.splitlines():
        line = line.strip()
        if line:
            return line
    return None


def _git_sha() -> str | None:
    return _env.get(EnvKey.GITHUB_SHA) or _first_line(
        _run_quiet(["git", "rev-parse", "HEAD"])
    )


def _git_ref() -> str | None:
    return _env.get(EnvKey.GITHUB_REF_NAME) or _first_line(
        _run_quiet(["git", "rev-parse", "--abbrev-ref", "HEAD"])
    )


def collect_metadata() -> BenchmarkMetadata:
    run_id = _env.get(EnvKey.GITHUB_RUN_ID)
    repository = _env.get(EnvKey.GITHUB_REPOSITORY, "zackees/zccache")
    raw_image_base_url = _env.get(
        EnvKey.ZCCACHE_BENCHMARK_RAW_BASE_URL, DEFAULT_RAW_IMAGE_BASE_URL
    ).rstrip("/")
    run_url = None
    if run_id:
        run_url = f"https://github.com/{repository}/actions/runs/{run_id}"

    runner = RunnerMetadata(
        os=_env.get(EnvKey.RUNNER_OS) or platform.system(),
        arch=platform.machine(),
        platform=platform.platform(),
        cpu_count=os.cpu_count(),
    )
    versions = VersionsMetadata(
        soldr=_first_line(_run_quiet(["soldr", "version"])),
        rustc=_first_line(_run_quiet(["soldr", "rustc", "--version"])),
        clang=_first_line(_run_quiet(["clang++", "--version"])),
        sccache=_first_line(_run_quiet(["sccache", "--version"])),
    )
    return BenchmarkMetadata(
        generated_at=_utc_now(),
        repository=repository,
        git_sha=_git_sha(),
        git_ref=_git_ref(),
        run_url=run_url,
        runner=runner,
        versions=versions,
        benchmark_command=" ; ".join(
            shlex.join(command) for command in benchmark_commands_for_all()
        ),
        pages_url=_env.get(EnvKey.ZCCACHE_BENCHMARK_PAGES_URL, DEFAULT_PAGES_URL),
        materialization_mode=PUBLISHED_MATERIALIZATION,
        raw_image_base_url=raw_image_base_url,
        raw_image_urls={
            language: f"{raw_image_base_url}/{image_file}"
            for language, image_file in LANGUAGE_IMAGE_FILES.items()
        },
    )


def benchmark_env(cache_dir: Path) -> dict[str, str]:
    """Env used by `run_benchmarks` to invoke the bench binary.

    Mirrors `ci.perf_guard._benchmark_env` for the rust-relevant bits so the
    nightly benchmark-stats run captures the same per-phase
    `zccache_rust_miss_profile` lines perf_guard already emits — issue #517
    needs that breakdown in the published bench log to identify which phase
    of the rust-workspace-link Cold path owns the 91 ms of overhead.
    """
    env = _env.snapshot()
    env["ZCCACHE_CACHE_DIR"] = str(cache_dir)
    env["ZCCACHE_PROFILE_RUST_MISS"] = "1"
    # Issue #535: emit the non-rustc cold-miss profile too. The daemon
    # gates on this env independently of the rust one, so both the
    # `zccache_rust_miss_profile` and `zccache_cc_miss_profile` lines
    # land in the published bench log — letting future investigations
    # read C/C++ link-path phase data without re-running the bench.
    env["ZCCACHE_PROFILE_CC_MISS"] = "1"
    env["ZCCACHE_MODE"] = BENCHMARK_MATERIALIZATION_MODE
    env.pop("RUSTC_WRAPPER", None)
    return env


def materialization_label(mode: MaterializationMode | None) -> str:
    """The delivery chain a run used; runs before #1792 did not record it."""
    match mode:
        case MaterializationMode.REFLINK_OR_LINK_OR_COPY:
            return "ZCCACHE_MODE=REFLINK_OR_LINK_OR_COPY"
        case None:
            return "ZCCACHE_MODE=AUTO (pre-#1792)"


def run_benchmarks(log_path: Path) -> str:
    cache_dir = Path(tempfile.mkdtemp(prefix="zccache-benchmark-cache-"))
    env = benchmark_env(cache_dir)

    try:
        outputs: list[str] = []
        returncode = 0
        commands = benchmark_commands_for_all()
        for command in commands:
            result = subprocess.run(
                command,
                cwd=REPO_ROOT,
                env=_env.child_env(env),
                text=True,
                encoding="utf-8",
                errors="replace",
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                check=False,
            )
            outputs.append(result.stdout)
            if result.returncode != 0:
                returncode = result.returncode
                break
    finally:
        shutil.rmtree(cache_dir, ignore_errors=True)

    output = "".join(outputs)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_path.write_text(output, encoding="utf-8")
    print(output, end="")
    if returncode != 0:
        raise SystemExit(returncode)
    return output


def _clean_cell(cell: str) -> str:
    text = cell.strip()
    text = text.replace("**", "")
    text = text.replace("`", "")
    return text.strip()


def _duration_seconds(value: str) -> float | None:
    text = _clean_cell(value)
    if not text or text in {"-", "\u2014", "n/a", "N/A"}:
        return None
    match = re.fullmatch(r"([0-9]+(?:\.[0-9]+)?)\s*(ms|s)", text)
    if match is None:
        return None
    number = float(match.group(1))
    unit = match.group(2)
    if number == 0.0:
        # #443: a reading that rounds to 0 is not a real measurement — a cold
        # (or even warm cache-hit) compile/link is never instant; only a broken
        # measurement (e.g. timing the IPC send instead of the daemon
        # round-trip) reads 0.000s. Return None instead of silently inflating
        # it to a tiny value, so it can't feed an absurd speedup ratio.
        return None
    if unit == "ms":
        return round(number / 1000.0, 6)
    return round(number, 6)


def _bytes_from_text(value: str) -> int | None:
    text = _clean_cell(value)
    if not text or text in {"-", "\u2014", "n/a", "N/A"}:
        return None
    match = re.fullmatch(r"([0-9]+(?:\.[0-9]+)?)\s*(B|KiB|MiB|GiB|KB|MB|GB)", text)
    if match is None:
        return None
    number = float(match.group(1))
    unit = match.group(2)
    factors = {
        "B": 1,
        "KiB": 1024,
        "MiB": 1024**2,
        "GiB": 1024**3,
        "KB": 1000,
        "MB": 1000**2,
        "GB": 1000**3,
    }
    return int(round(number * factors[unit]))


def _ratio_from_text(value: str) -> float | None:
    text = _clean_cell(value)
    if text == "~same":
        return 1.0
    match = re.fullmatch(r"([0-9]+(?:\.[0-9]+)?)x\s+(faster|slower)", text)
    if match is None:
        return None
    number = float(match.group(1))
    if number <= 0:
        return None
    if match.group(2) == "slower":
        return round(1.0 / number, 3)
    return round(number, 3)


def _is_display_rounded_zero(value: str) -> bool:
    text = _clean_cell(value)
    match = re.fullmatch(r"0+(?:\.0+)?\s*(ms|s)", text)
    return match is not None


def _duration_from_display_rounded_zero(
    mode: Mode,
    zccache_cell: str,
    comparisons: Sequence[DisplayedComparison],
) -> float | None:
    if mode is not Mode.WARM or not _is_display_rounded_zero(zccache_cell):
        return None

    candidates: list[float] = []
    for comparison in comparisons:
        ratio = _ratio_from_text(comparison.ratio_text)
        if ratio is None or ratio <= 1.0:
            continue
        if ratio > MAX_DISPLAY_ROUNDED_ZERO_RATIO:
            return None
        if comparison.baseline_seconds is not None:
            candidates.append(comparison.baseline_seconds / ratio)

    if not candidates:
        return None
    return round(sum(candidates) / len(candidates), 6)


def _ratio(baseline: float | None, candidate: float | None) -> float | None:
    if baseline is None or candidate is None or candidate <= 0:
        return None
    return round(baseline / candidate, 3)


def parse_benchmark_log(text: str) -> list[TableRow]:
    current: BenchmarkTable | None = None
    results: list[TableRow] = []

    for raw_line in text.splitlines():
        line = ANSI_CSI_RE.sub("", raw_line).strip()
        # soldr's diagnostic capture prefixes even Markdown headings and rows
        # with elapsed seconds; leave all other log text untouched (#1752).
        line = SOLDR_TABLE_PREFIX_RE.sub("", line)
        for prefix, table in TABLES.items():
            if line.startswith(prefix):
                current = table
                break
        else:
            if current is None or not line.startswith("|"):
                continue
            cells = [_clean_cell(cell) for cell in line.strip("|").split("|")]
            if len(cells) < 6 or cells[0] == "Scenario" or set(cells[0]) <= {":", "-"}:
                continue

            bare_seconds = _duration_seconds(cells[1])
            sccache_seconds = _duration_seconds(cells[2])
            zccache_seconds = _duration_seconds(cells[3])
            if len(cells) >= 9:
                bare_cache_bytes = _bytes_from_text(cells[4])
                sccache_cache_bytes = _bytes_from_text(cells[5])
                zccache_cache_bytes = _bytes_from_text(cells[6])
                vs_sccache_cell = cells[7]
                vs_bare_cell = cells[8]
            else:
                bare_cache_bytes = 0
                sccache_cache_bytes = 0
                zccache_cache_bytes = 0
                vs_sccache_cell = cells[4]
                vs_bare_cell = cells[5]
            cache_bytes_reported = len(cells) >= 9
            scenario = cells[0]
            mode = Mode.WARM if "warm" in scenario.lower() else Mode.COLD
            zccache_rounded_to_zero = (
                zccache_seconds is None and _is_display_rounded_zero(cells[3])
            )
            if zccache_rounded_to_zero:
                zccache_seconds = _duration_from_display_rounded_zero(
                    mode,
                    cells[3],
                    (
                        DisplayedComparison(sccache_seconds, vs_sccache_cell),
                        DisplayedComparison(bare_seconds, vs_bare_cell),
                    ),
                )

            sccache_ratio = _ratio(sccache_seconds, zccache_seconds)
            bare_ratio = _ratio(bare_seconds, zccache_seconds)
            if zccache_seconds is not None and zccache_rounded_to_zero:
                sccache_ratio = _ratio_from_text(vs_sccache_cell) or sccache_ratio
                bare_ratio = _ratio_from_text(vs_bare_cell) or bare_ratio
            results.append(
                TableRow(
                    benchmark=current.id,
                    benchmark_label=current.label,
                    language=current.language,
                    scenario=scenario,
                    mode=mode,
                    bare_label=current.bare_label,
                    bare_seconds=bare_seconds,
                    sccache_seconds=sccache_seconds,
                    zccache_seconds=zccache_seconds,
                    bare_cache_bytes=bare_cache_bytes or 0,
                    sccache_cache_bytes=sccache_cache_bytes or 0,
                    zccache_cache_bytes=zccache_cache_bytes or 0,
                    cache_bytes_reported=cache_bytes_reported,
                    zccache_vs_sccache_ratio=sccache_ratio,
                    zccache_vs_bare_ratio=bare_ratio,
                    vs_sccache_text=vs_sccache_cell,
                    vs_bare_text=vs_bare_cell,
                )
            )

    return results


def _format_seconds(value: float | None) -> str:
    return benchmark_metrics.format_seconds(value)


def _format_bytes(value: int | float | None) -> str:
    if not isinstance(value, (int, float)) or value < 0:
        return "n/a"
    units = ("B", "KiB", "MiB", "GiB")
    amount = float(value)
    unit = units[0]
    for unit in units:
        if amount < 1024 or unit == units[-1]:
            break
        amount /= 1024
    if unit == "B":
        return f"{int(amount)} B"
    if amount < 10 or unit in ("MiB", "GiB"):
        return f"{amount:.1f} {unit}"
    return f"{amount:.0f} {unit}"


def _format_ratio(value: float | None) -> str:
    if value is None:
        return "n/a"
    if value >= 1:
        return f"{value:.1f}x faster"
    return f"{1 / value:.1f}x slower"


def ratio_tone(value: float | None) -> str:
    if value is None or value == 1:
        return "neutral"
    if value > 1:
        return "faster"
    return "slower"


def ratio_color(value: float | None) -> str:
    return RATIO_COLORS[ratio_tone(value)]


def _grouped_results(
    results: Sequence[BenchmarkResult],
) -> dict[str, list[BenchmarkResult]]:
    groups: dict[str, list[BenchmarkResult]] = {}
    for result in results:
        groups.setdefault(result.benchmark_label, []).append(result)
    return groups


def group_results_by_language(
    results: Sequence[BenchmarkResult],
) -> dict[str, list[BenchmarkResult]]:
    return {
        language: [row for row in results if row.language == language]
        for language in LANGUAGES
    }


def render_html(report: BenchmarkReport) -> str:
    metadata = report.metadata
    rows_html: list[str] = []
    for group, rows in _grouped_results(report.results).items():
        rows_html.append(
            '<tr class="group"><th colspan="9">' + escape(group) + "</th></tr>"
        )
        for row in rows:
            rows_html.append(
                (
                    "<tr>"
                    f"<td>{escape(row.scenario)}</td>"
                    f"<td>{escape(_format_seconds(row.bare_seconds))}</td>"
                    f"<td>{escape(_format_seconds(row.sccache_seconds))}</td>"
                    f'<td class="strong">{escape(_format_seconds(row.zccache_seconds))}</td>'
                    f"<td>{escape(_format_bytes(row.bare_cache_bytes))}</td>"
                    f"<td>{escape(_format_bytes(row.sccache_cache_bytes))}</td>"
                    f"<td>{escape(_format_bytes(row.zccache_cache_bytes))}</td>"
                    f"<td>{escape(_format_ratio(row.zccache_vs_sccache_ratio))}</td>"
                    f"<td>{escape(_format_ratio(row.zccache_vs_bare_ratio))}</td>"
                    "</tr>"
                )
            )

    versions = (
        ("soldr", metadata.versions.soldr),
        ("rustc", metadata.versions.rustc),
        ("clang", metadata.versions.clang),
        ("sccache", metadata.versions.sccache),
    )
    version_items = "\n".join(
        f"<li><strong>{escape(name)}</strong>: {escape(value or 'n/a')}</li>"
        for name, value in versions
    )
    run_link = ""
    if metadata.run_url:
        run_link = f' | <a href="{escape(metadata.run_url)}">workflow run</a>'

    image_links = "\n".join(
        f'<li><a href="{escape(image_file)}">{escape(image_file)}</a></li>'
        for image_file in LANGUAGE_IMAGE_FILES.values()
    )
    image_figures = "\n".join(
        (
            "<figure>"
            f'<a href="{escape(image_file)}">'
            f'<img src="{escape(image_file)}" '
            f'alt="Latest zccache {escape(LANGUAGE_LABELS[language])} benchmark stats" />'
            "</a>"
            f"<figcaption>{escape(LANGUAGE_LABELS[language])}</figcaption>"
            "</figure>"
        )
        for language, image_file in LANGUAGE_IMAGE_FILES.items()
    )

    return f"""<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
    <title>zccache benchmark stats</title>
    <style>
      body {{
        margin: 0;
        padding: 32px 20px 44px;
        font-family: Arial, sans-serif;
        color: #f0f6fc;
        background: #0d1117;
      }}
      main {{
        max-width: 1080px;
        margin: 0 auto;
      }}
      h1 {{
        margin: 0 0 10px;
        font-size: 34px;
      }}
      h2 {{
        margin: 28px 0 10px;
        font-size: 22px;
      }}
      p, li {{
        line-height: 1.5;
      }}
      .meta {{
        color: #8b949e;
      }}
      .note {{
        padding: 12px 14px;
        background: #161b22;
        border: 1px solid #30363d;
      }}
      a {{
        color: #58a6ff;
      }}
      .images {{
        display: grid;
        gap: 16px;
        grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
        margin: 20px 0;
      }}
      figure {{
        margin: 0;
      }}
      figcaption {{
        color: #8b949e;
        font-size: 13px;
        margin-top: 6px;
      }}
      .table-wrap {{
        overflow-x: auto;
      }}
      table {{
        width: 100%;
        min-width: 820px;
        border-collapse: collapse;
        margin-top: 18px;
        background: #161b22;
      }}
      th, td {{
        border: 1px solid #30363d;
        padding: 10px 12px;
        text-align: left;
        font-size: 14px;
      }}
      thead th, tr.group th {{
        background: #21262d;
      }}
      .strong {{
        font-weight: 700;
      }}
      img {{
        max-width: 100%;
        border: 1px solid #30363d;
      }}
    </style>
  </head>
  <body>
    <main>
      <h1>zccache benchmark stats</h1>
      <p class="meta">
        Generated {escape(metadata.generated_at)} |
        ref {escape(metadata.git_ref or "n/a")} |
        sha {escape((metadata.git_sha or "n/a")[:12])} |
        {escape(materialization_label(metadata.materialization_mode))}{run_link}
      </p>
      <p class="note">
        Raw machine-readable data: <a href="latest.json">latest.json</a> and
        <a href="history.jsonl">history.jsonl</a>.
        Per-language README images:
      </p>
      <ul>
        {image_links}
      </ul>
      <div class="images">
        {image_figures}
      </div>
      <div class="table-wrap">
        <table>
          <thead>
            <tr>
              <th>Scenario</th>
              <th>Bare compiler</th>
              <th>sccache</th>
              <th>zccache</th>
              <th>bare cache</th>
              <th>sccache cache</th>
              <th>zccache cache</th>
              <th>zccache vs sccache</th>
              <th>zccache vs bare</th>
            </tr>
          </thead>
          <tbody>
            {"".join(rows_html)}
          </tbody>
        </table>
      </div>
      <h2>Environment</h2>
      <ul>
        <li><strong>Runner</strong>: {escape(metadata.runner.platform)}</li>
        <li><strong>Benchmark command</strong>: <code>{escape(metadata.benchmark_command)}</code></li>
        {version_items}
      </ul>
    </main>
  </body>
</html>
"""


def _font(size: int, bold: bool = False) -> Any:
    candidates = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf" if bold else "",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "C:/Windows/Fonts/arialbd.ttf" if bold else "",
        "C:/Windows/Fonts/arial.ttf",
    ]
    for candidate in candidates:
        if candidate and Path(candidate).exists():
            try:
                from PIL import ImageFont

                return ImageFont.truetype(candidate, size)
            except OSError:
                continue
    from PIL import ImageFont

    return ImageFont.load_default()


def _text_width(draw: Any, value: str, font: Any) -> int:
    bbox = draw.textbbox((0, 0), value, font=font)
    return bbox[2] - bbox[0]


def _truncate_to_width(draw: Any, value: str, font: Any, max_width: int) -> str:
    if _text_width(draw, value, font) <= max_width:
        return value
    ellipsis = "..."
    if _text_width(draw, ellipsis, font) > max_width:
        return ""
    while value and _text_width(draw, value.rstrip() + ellipsis, font) > max_width:
        value = value[:-1]
    return value.rstrip() + ellipsis


def _compact_benchmark_label(language: str, label: str) -> str:
    prefix = f"{LANGUAGE_LABELS.get(language, language)} "
    if label.startswith(prefix):
        return label[len(prefix) :]
    return label


SERIES_ORDER: tuple[Series, ...] = tuple(Series)

# Cold/warm color pairs per series. Cold is the muted back layer, warm is the
# vivid foreground that overlays it — the cache hit is the headline, and the
# eye should land on it.  zccache uses GitHub-red so it pops against the
# muted bare/sccache pair.  Issue #667.
SERIES_COLOR_PAIRS: dict[Series, SeriesColorPair] = {
    Series.BARE: SeriesColorPair(cold="#3b4046", warm="#8b949e"),
    Series.SCCACHE: SeriesColorPair(cold="#1f3a7a", warm="#79c0ff"),
    Series.ZCCACHE: SeriesColorPair(cold="#5b1f1c", warm="#f85149"),
}

WARM_VIOLATION_OUTLINE = "#ffd43b"
# How much slower (relative to cold) warm has to be before we flag it as a
# violation.  Some noise is normal; >10% is meaningful.
WARM_VIOLATION_MARGIN = 1.10


_MODE_SUFFIX_RE = re.compile(r",\s*(Cold|Warm)\s*$", re.IGNORECASE)


def _strip_mode_suffix(scenario: str) -> str:
    """Drop a trailing ', Cold' / ', Warm' marker from a scenario label.

    Combining cold and warm rows into one entry needs a stable root key; the
    parser leaves the mode marker baked into the scenario name.  Rows that
    don't carry the marker (already-canonical scenarios) are returned as-is.
    """
    return _MODE_SUFFIX_RE.sub("", scenario).strip()


def _chart_seconds(rows: Sequence[BenchmarkResult], mode: Mode) -> SeriesSeconds:
    def last(values: list[float | None]) -> float | None:
        usable = [float(value) for value in values if value is not None and value > 0]
        return usable[-1] if usable else None

    measured = [row for row in rows if row.mode is mode]
    return SeriesSeconds(
        bare=last([row.bare_seconds for row in measured]),
        sccache=last([row.sccache_seconds for row in measured]),
        zccache=last([row.zccache_seconds for row in measured]),
    )


def _chart_bytes(rows: Sequence[BenchmarkResult], mode: Mode) -> SeriesBytes:
    def last(values: list[int | None]) -> int | None:
        usable = [value for value in values if value is not None and value >= 0]
        return usable[-1] if usable else None

    measured = [row for row in rows if row.mode is mode]
    return SeriesBytes(
        bare=last([row.bare_cache_bytes for row in measured]),
        sccache=last([row.sccache_cache_bytes for row in measured]),
        zccache=last([row.zccache_cache_bytes for row in measured]),
    )


def build_combined_image_rows(results: Sequence[BenchmarkResult]) -> list[ChartRow]:
    """Merge per-mode rows into one entry per (benchmark, scenario root).

    Each combined entry exposes cold and warm seconds for every series so the
    bar chart can render both bars side-by-side under the same scenario
    heading.  Either side may be absent (warm-only benchmarks are common).
    """
    groups: dict[ChartKey, list[BenchmarkResult]] = {}
    for row in results:
        scenario_root = row.scenario_id or _strip_mode_suffix(row.scenario)
        groups.setdefault(ChartKey(row.benchmark, scenario_root), []).append(row)
    return [
        ChartRow(
            benchmark=key.benchmark,
            benchmark_label=rows[0].benchmark_label,
            language=rows[0].language,
            bare_label=rows[0].bare_label,
            scenario_root=key.scenario_root,
            compact_label=_compact_benchmark_label(
                rows[0].language, rows[0].benchmark_label
            ),
            compact_scenario=_strip_mode_suffix(rows[0].scenario),
            cold=_chart_seconds(rows, Mode.COLD),
            warm=_chart_seconds(rows, Mode.WARM),
            cold_cache_bytes=_chart_bytes(rows, Mode.COLD),
            warm_cache_bytes=_chart_bytes(rows, Mode.WARM),
        )
        for key, rows in groups.items()
    ]


def _normalization_reference(
    cold: SeriesSeconds, warm: SeriesSeconds
) -> ScaleReference:
    """The duration that normalizes every bar in a scenario.

    Spec (#667): the max cold time is the 100% mark; everything scales against
    it.  When no cold values exist (warm-only scenarios) we fall back to the
    max warm so the bars still render at a useful scale.  Without usable data
    the reference is 1.0 so callers can divide safely.
    """
    if cold_values := cold.usable():
        return ScaleReference(max(cold_values), ScaleSource.COLD)
    if warm_values := warm.usable():
        return ScaleReference(max(warm_values), ScaleSource.WARM)
    return ScaleReference(1.0, ScaleSource.NONE)


def _scale_note(reference: ScaleReference) -> str:
    match reference.source:
        case ScaleSource.COLD:
            return f"100% = cold max {reference.seconds:.3f}s"
        case ScaleSource.WARM:
            return f"100% = warm max {reference.seconds:.3f}s (no cold data)"
        case ScaleSource.NONE:
            return "no data"


def _series_label(series: Series, bare_label: str) -> str:
    """The bare row names the actual compiler."""
    match series:
        case Series.BARE:
            return (bare_label or "bare").lower()
        case Series.SCCACHE:
            return "sccache"
        case Series.ZCCACHE:
            return "zccache"


def _warm_violations(cold: SeriesSeconds, warm: SeriesSeconds) -> dict[Series, str]:
    """Series -> human-readable violation reason.

    Cache "regression" = warm visibly slower than cold (>10%).  We don't flag
    parity differences (noise floor), only the kind of warm-too-slow result
    that means something is wrong with the cache for that series.
    """
    flags: dict[Series, str] = {}
    for series in SERIES_ORDER:
        cold_value = cold.get(series)
        warm_value = warm.get(series)
        if cold_value is None or cold_value <= 0:
            continue
        if warm_value is None or warm_value <= 0:
            continue
        if warm_value > cold_value * WARM_VIOLATION_MARGIN:
            flags[series] = f"warm {warm_value:.3f}s > cold {cold_value:.3f}s"
    return flags


def _format_seconds_label(value: float | None) -> str:
    """Tight value label for the bar annotation. n/a when no datum."""
    if not isinstance(value, (int, float)) or value <= 0:
        return "n/a"
    return benchmark_metrics.format_seconds(value)


def render_language_jpg(report: BenchmarkReport, language: str, path: Path) -> None:
    """Render a per-language benchmark image as combined cold+warm bar charts.

    One section per scenario.  Inside the section, one row per series (bare
    <compiler> / sccache / zccache) showing the cold bar in the back and the
    warm bar overlaid in front, both normalized against the per-scenario
    cold-max (#667).  Warm-only scenarios fall back to warm-max so the bars
    still scale.  Warm-slower-than-cold (>10%) is flagged with an outline.
    """
    try:
        from PIL import Image, ImageDraw
    except ImportError as exc:
        raise SystemExit(
            (
                "Pillow is required to write benchmark JPGs. Install it with "
                "`uv run --with pillow` or `python -m pip install Pillow`."
            )
        ) from exc

    language_results = group_results_by_language(report.results)[language]
    combined_rows = build_combined_image_rows(language_results)
    title = f"zccache {LANGUAGE_LABELS[language]} benchmarks"

    width = 900
    margin = 20
    header_band_h = 140
    chart_top = 156
    footer_h = 56
    legend_h = 64

    bar_row_h = 108
    scenario_label_h = 58
    scenario_gap = 16
    scenario_padding_top = 10
    scenario_padding_bottom = 12
    empty_section_h = 90

    def scenario_block_height() -> int:
        return (
            scenario_padding_top
            + scenario_label_h
            + bar_row_h * len(SERIES_ORDER)
            + scenario_padding_bottom
        )

    if combined_rows:
        chart_h = (
            legend_h
            + (scenario_block_height() + scenario_gap) * len(combined_rows)
            - scenario_gap
        )
    else:
        chart_h = legend_h + empty_section_h

    height = max(460, chart_top + chart_h + footer_h)

    scale = 4
    image = Image.new("RGB", (width * scale, height * scale), "#0d1117")
    draw = ImageDraw.Draw(image)

    title_font = _font(32 * scale, bold=True)
    subtitle_font = _font(14 * scale)
    scenario_font = _font(20 * scale, bold=True)
    series_font = _font(17 * scale, bold=True)
    value_font = _font(15 * scale, bold=True)
    legend_font = _font(14 * scale, bold=True)
    small_font = _font(13 * scale)

    def draw_rect(
        left: int,
        top: int,
        right: int,
        bottom: int,
        *,
        fill: str,
        outline: str | None = None,
        outline_width: int = 0,
    ) -> None:
        draw.rectangle(
            (left * scale, top * scale, right * scale, bottom * scale),
            fill=fill,
            outline=outline,
            width=outline_width * scale,
        )

    def draw_fit(
        x: int,
        y: int,
        value: str,
        font: Any,
        fill: str,
        max_width: int,
    ) -> None:
        draw.text(
            (x * scale, y * scale),
            _truncate_to_width(draw, value, font, max_width * scale),
            font=font,
            fill=fill,
        )

    # Header band ------------------------------------------------------------
    draw_rect(0, 0, width, height, fill="#0d1117")
    draw_rect(0, 0, width, header_band_h, fill="#161b22")
    draw.text((margin * scale, 22 * scale), title, font=title_font, fill="#f0f6fc")
    metadata = report.metadata
    sha = (metadata.git_sha or "n/a")[:12]
    metadata_line = (
        f"Generated {metadata.generated_at} | ref {metadata.git_ref or 'n/a'} | "
        f"sha {sha} | {materialization_label(metadata.materialization_mode)}"
    )
    draw_fit(
        margin,
        70,
        metadata_line,
        subtitle_font,
        "#8b949e",
        width - margin * 2,
    )
    draw_fit(
        margin,
        92,
        (
            f"Runner: {metadata.runner.os or 'n/a'} / "
            f"{metadata.runner.arch or 'n/a'} | full provenance: latest.json"
        ),
        subtitle_font,
        "#8b949e",
        width - margin * 2,
    )
    draw_fit(
        margin,
        113,
        "Per-scenario bars use the cold maximum (100%); warm-only uses its warm maximum.",
        subtitle_font,
        "#8b949e",
        width - margin * 2,
    )

    # Chart geometry ---------------------------------------------------------
    x0 = margin
    chart_w = width - margin * 2
    series_label_w = 160
    value_label_w = 200
    inner_padding = 16
    bar_area_x0 = x0 + inner_padding + series_label_w
    bar_area_x1 = x0 + chart_w - inner_padding - value_label_w
    bar_area_w = max(1, bar_area_x1 - bar_area_x0)

    # Legend at the top of the chart area --------------------------------------
    def draw_legend(y: int) -> int:
        legend_top = y + 8
        # Sample swatches: cold (back, full height) + warm (front, narrower)
        swatch_x = x0 + inner_padding
        swatch_w = 60
        cold_top = legend_top
        cold_bottom = legend_top + 20
        warm_top = legend_top + 5
        warm_bottom = legend_top + 15
        # cold sample (uses zccache-cold to telegraph "this is the protagonist")
        draw_rect(
            swatch_x,
            cold_top,
            swatch_x + swatch_w,
            cold_bottom,
            fill=SERIES_COLOR_PAIRS[Series.ZCCACHE].cold,
        )
        draw_rect(
            swatch_x,
            warm_top,
            swatch_x + int(swatch_w * 0.42),
            warm_bottom,
            fill=SERIES_COLOR_PAIRS[Series.ZCCACHE].warm,
        )
        draw_fit(
            swatch_x + swatch_w + 12,
            legend_top + 2,
            "cold (back)  +  warm (front, overlays cold)",
            legend_font,
            "#c9d1d9",
            chart_w - swatch_w - 40,
        )
        # A second line avoids clipping the explanatory legend at 900px.
        violation_x = x0 + inner_padding
        draw_rect(
            violation_x,
            warm_top + 30,
            violation_x + 30,
            warm_bottom + 30,
            fill=SERIES_COLOR_PAIRS[Series.ZCCACHE].warm,
            outline=WARM_VIOLATION_OUTLINE,
            outline_width=2,
        )
        draw_fit(
            violation_x + 38,
            legend_top + 32,
            "warm > cold = cache regression",
            legend_font,
            WARM_VIOLATION_OUTLINE,
            chart_w - 80,
        )
        return y + legend_h

    def draw_scenario_block(y: int, combined_row: ChartRow, index: int) -> int:
        block_h = scenario_block_height()
        # Subtle alternating background per scenario
        fill = "#0f1620" if index % 2 == 0 else "#11202d"
        draw_rect(x0, y, x0 + chart_w, y + block_h, fill=fill)

        # Per-scenario normalization
        reference = _normalization_reference(combined_row.cold, combined_row.warm)
        violations = _warm_violations(combined_row.cold, combined_row.warm)

        # Scenario heading
        heading = f"{combined_row.compact_label} - {combined_row.compact_scenario}"
        draw_fit(
            x0 + inner_padding,
            y + scenario_padding_top,
            heading,
            scenario_font,
            "#f0f6fc",
            chart_w - inner_padding * 2,
        )
        # Per-scenario scale note (right-aligned in the heading row)
        draw.text(
            ((x0 + inner_padding) * scale, (y + scenario_padding_top + 28) * scale),
            _scale_note(reference),
            font=subtitle_font,
            fill="#8b949e",
        )

        bars_y = y + scenario_padding_top + scenario_label_h
        cold_bar_thickness = 28
        warm_bar_thickness = 16

        for series_index, series in enumerate(SERIES_ORDER):
            row_top = bars_y + series_index * bar_row_h
            cold_top = row_top + (bar_row_h - cold_bar_thickness) // 2
            cold_bottom = cold_top + cold_bar_thickness
            warm_top = row_top + (bar_row_h - warm_bar_thickness) // 2
            warm_bottom = warm_top + warm_bar_thickness

            cold_seconds = combined_row.cold.get(series)
            warm_seconds = combined_row.warm.get(series)
            cold_cache_bytes = combined_row.cold_cache_bytes.get(series)
            warm_cache_bytes = combined_row.warm_cache_bytes.get(series)
            pair = SERIES_COLOR_PAIRS[series]

            # Series label (use bare_label for the "bare" row)
            draw_fit(
                x0 + inner_padding,
                row_top + (bar_row_h - 19) // 2,
                _series_label(series, combined_row.bare_label),
                series_font,
                pair.warm,
                series_label_w - 8,
            )

            # Background track
            track_top = row_top + bar_row_h // 2 - 2
            draw_rect(
                bar_area_x0,
                track_top,
                bar_area_x1,
                track_top + 4,
                fill="#21262d",
            )

            # Cold bar (back)
            if cold_seconds is not None and cold_seconds > 0:
                fraction = max(0.0, min(1.0, cold_seconds / reference.seconds))
                bar_end = bar_area_x0 + max(3, int(round(bar_area_w * fraction)))
                draw_rect(
                    bar_area_x0,
                    cold_top,
                    bar_end,
                    cold_bottom,
                    fill=pair.cold,
                )

            # Warm bar (front, overlay)
            if warm_seconds is not None and warm_seconds > 0:
                fraction = max(0.0, min(1.0, warm_seconds / reference.seconds))
                bar_end = bar_area_x0 + max(3, int(round(bar_area_w * fraction)))
                if series in violations:
                    draw_rect(
                        bar_area_x0,
                        warm_top,
                        bar_end,
                        warm_bottom,
                        fill=pair.warm,
                        outline=WARM_VIOLATION_OUTLINE,
                        outline_width=2,
                    )
                else:
                    draw_rect(
                        bar_area_x0,
                        warm_top,
                        bar_end,
                        warm_bottom,
                        fill=pair.warm,
                    )

            # One duration/cache pair per measured mode. Omit a whole absent
            # mode instead of drawing phantom "cold n/a" on warm-only tests.
            value_x = bar_area_x1 + 12
            warm_color = (
                WARM_VIOLATION_OUTLINE
                if series in violations
                else (
                    pair.warm
                    if warm_seconds is not None and warm_seconds > 0
                    else "#6e7681"
                )
            )
            if combined_row.cold.has_samples():
                draw_fit(
                    value_x,
                    row_top + 2,
                    f"cold {_format_seconds_label(cold_seconds)}",
                    value_font,
                    pair.cold,
                    value_label_w - 12,
                )
                draw_fit(
                    value_x,
                    row_top + 27,
                    f"cold cache {_format_bytes(cold_cache_bytes)}",
                    small_font,
                    "#8b949e",
                    value_label_w - 12,
                )
            if combined_row.warm.has_samples():
                warm_label_y = row_top + (57 if combined_row.cold.has_samples() else 27)
                draw_fit(
                    value_x,
                    warm_label_y,
                    f"warm {_format_seconds_label(warm_seconds)}",
                    value_font,
                    warm_color,
                    value_label_w - 12,
                )
                draw_fit(
                    value_x,
                    warm_label_y + 25,
                    f"warm cache {_format_bytes(warm_cache_bytes)}",
                    small_font,
                    "#8b949e",
                    value_label_w - 12,
                )

        # Subtle separator under the block
        draw.line(
            (
                (x0 + inner_padding) * scale,
                (y + block_h - 1) * scale,
                (x0 + chart_w - inner_padding) * scale,
                (y + block_h - 1) * scale,
            ),
            fill="#30363d",
            width=scale,
        )
        return y + block_h

    # Chart body -------------------------------------------------------------
    y = chart_top
    y = draw_legend(y)
    if not combined_rows:
        draw_rect(x0, y, x0 + chart_w, y + empty_section_h, fill="#161b22")
        draw_fit(
            x0 + inner_padding,
            y + 28,
            "Benchmark data is not available yet.",
            scenario_font,
            "#f0f6fc",
            chart_w - inner_padding * 2,
        )
        y += empty_section_h
    else:
        for index, combined_row in enumerate(combined_rows):
            y = draw_scenario_block(y, combined_row, index)
            if index != len(combined_rows) - 1:
                y += scenario_gap

    # Footer -----------------------------------------------------------------
    draw_rect(margin, height - 36, width - margin, height - 34, fill="#30363d")
    footer = "Data: latest.json | images: benchmark-{c,cpp,emscripten,rust}.jpg"
    draw_fit(
        margin,
        height - 26,
        footer,
        small_font,
        "#8b949e",
        width - margin * 2,
    )

    path.parent.mkdir(parents=True, exist_ok=True)
    resampling = Image.Resampling.LANCZOS
    image = image.resize((width, height), resampling)
    image.save(path, format="JPEG", quality=90, optimize=True)


def write_outputs(report: BenchmarkReport, output_dir: Path) -> None:
    output_dir.mkdir(parents=True, exist_ok=True)
    (output_dir / "latest.json").write_text(
        json.dumps(report, indent=2, default=benchmark_metrics.json_default) + "\n",
        encoding="utf-8",
    )
    benchmark_history.write_history_jsonl(report, output_dir)
    (output_dir / "index.html").write_text(render_html(report), encoding="utf-8")
    (output_dir / ".nojekyll").write_text("", encoding="utf-8")
    allowed_images = set(LANGUAGE_IMAGE_FILES.values())
    for image_path in output_dir.glob("benchmark*.jpg"):
        if image_path.name not in allowed_images:
            image_path.unlink()
    for language, image_file in LANGUAGE_IMAGE_FILES.items():
        render_language_jpg(report, language, output_dir / image_file)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, default=DEFAULT_OUTPUT_DIR)
    parser.add_argument(
        "--input-log",
        type=Path,
        help="Parse an existing perf log instead of running benchmarks.",
    )
    parser.add_argument(
        "--run-benchmarks",
        action="store_true",
        help="Run the ignored perf benchmark suite before generating artifacts.",
    )
    parser.add_argument(
        "--log-path", type=Path, default=DEFAULT_OUTPUT_DIR / "benchmark.log"
    )
    args = parser.parse_args(argv)

    if args.input_log:
        text = args.input_log.read_text(encoding="utf-8")
    elif args.run_benchmarks:
        text = run_benchmarks(args.log_path)
    else:
        parser.error("use --run-benchmarks or --input-log")

    tables = {table.id: table for table in TABLES.values()}
    records = benchmark_metrics.parse_metric_records(text, tables)
    results = benchmark_metrics.records_to_results(records, tables)
    report = benchmark_metrics.make_report(results, collect_metadata())
    write_outputs(report, args.output_dir)
    print(f"wrote benchmark stats to {args.output_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

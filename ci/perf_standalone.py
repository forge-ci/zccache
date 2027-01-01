"""Run the registered standalone performance suite in pinned Linux Docker."""

from __future__ import annotations

import argparse
import csv
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import time
from dataclasses import dataclass, replace
from pathlib import Path

from ci import benchmark_stats, perf_sample_monitor
from ci.perf_records import JsonObject, parse_json_object, to_json
from ci.perf_sample_monitor import ContainerActivity, HostProcess, MonitoredExit
from ci.perf_standalone_artifacts import (
    _enrich_summary,
    _load_json,
    _peak_rss_bytes,
    _sample_cache_telemetry,
    _write_json,
    artifact_paths,
    validate_sample_summary,
)
from ci.perf_standalone_records import (
    BenchmarkTest,
    Campaign,
    CampaignCommands,
    CampaignIdentity,
    DockerIdentity,
    Fixture,
    FixtureHashes,
    HostFacts,
    HostIdentity,
    SampleInvalidity,
    SampleResult,
    VerifiedTools,
    parse_campaign,
    parse_docker_identity,
    parse_tool_versions,
    validate_resume_identity,
)

REPO_ROOT = Path(__file__).resolve().parents[1]
DOCKERFILE = REPO_ROOT / "ci/docker/standalone-perf.Dockerfile"
IMAGE = "zccache-standalone-perf:1"
DEFAULT_RESULTS_ROOT = REPO_ROOT / ".perf-standalone/results"
DEFAULT_ATTEMPTS = 5
BUILD_VOLUMES = {
    "zccache-standalone-soldr-home": "/root/.soldr",
    "zccache-standalone-target": "/target",
}
FIXTURE_HASH_FIELDS = {
    "perf_bench_test": "benchmark_sha256",
    "zccache-ci": "zccache_ci_sha256",
}
TOOL_VERSION_MARKERS = {
    "rustc": "rustc 1.102.0-nightly",
    "clang": "clang version 14.",
    "sccache": "sccache 0.10.0",
    "emscripten": "3.1.74",
    "soldr": "0.8.16",
}
COMPETING_CONTAINERS = ("perf", "docker-build-soldr")
COMPETING_PROCESSES = {
    "cargo",
    "clang",
    "clang++",
    "em++",
    "emcc",
    "perf_bench_test",
    "rustc",
    "sccache",
}
BUSY_CPU_PERCENT = 5.0
# Floor for the CPU-progress threshold. The threshold is derived from the
# measured sample gap, and a coarse monotonic clock can report that gap as
# exactly 0.0 -- which would make `delta >= threshold` true for a process
# that burned no CPU at all, i.e. report every idle process as busy.
MINIMUM_CPU_PROGRESS_SECONDS = 0.001
HOST_PROCESS_ENUMERATION_TIMEOUT_SECONDS = 30
RECIPE_FILES = (
    DOCKERFILE,
    REPO_ROOT / "ci/docker/standalone_perf_entrypoint.sh",
    REPO_ROOT / "rust-toolchain.toml",
)


def campaign_inventory() -> list[BenchmarkTest]:
    return [
        BenchmarkTest(language, test_name)
        for language in benchmark_stats.LANGUAGES
        for test_name in benchmark_stats.BENCHMARK_TESTS_BY_LANGUAGE[language]
    ]


def recipe_sha256() -> str:
    digest = hashlib.sha256()
    for path in RECIPE_FILES:
        digest.update(path.relative_to(REPO_ROOT).as_posix().encode())
        digest.update(b"\0")
        digest.update(path.read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()


def docker_build_command() -> list[str]:
    return [
        "docker",
        "build",
        "--build-arg",
        f"CAMPAIGN_RECIPE_SHA={recipe_sha256()}",
        "--file",
        str(DOCKERFILE),
        "--tag",
        IMAGE,
        str(REPO_ROOT),
    ]


def default_campaign_dir(
    commit: str,
    language: str | None,
    test_name: str | None,
    attempts: int,
) -> Path:
    selection = "full" if language is None else f"{language}-{test_name or 'all'}"
    slug = re.sub(r"[^a-z0-9]+", "-", selection.lower()).strip("-")
    return DEFAULT_RESULTS_ROOT / f"{commit[:12]}-{slug}-a{attempts}"


def _mount(source: str | Path, destination: str, *, kind: str, readonly: bool) -> str:
    value = f"type={kind},src={source},dst={destination}"
    return value + (",readonly" if readonly else "")


def docker_run_command(
    *,
    repo_root: Path,
    results_dir: Path,
    container_name: str,
    entrypoint_args: list[str],
    artifacts_dir: Path | None = None,
    artifacts_read_only: bool = True,
    results_read_only: bool = False,
) -> list[str]:
    artifacts_dir = artifacts_dir or results_dir / "fixture"
    command = ["docker", "run", "--rm", "--name", container_name]
    command.extend(
        [
            "--mount",
            _mount(repo_root.resolve(), "/src", kind="bind", readonly=True),
            "--mount",
            _mount(
                results_dir.resolve(),
                "/results",
                kind="bind",
                readonly=results_read_only,
            ),
            "--mount",
            _mount(
                artifacts_dir.resolve(),
                "/artifacts",
                kind="bind",
                readonly=artifacts_read_only,
            ),
        ]
    )
    for volume, destination in BUILD_VOLUMES.items():
        command.extend(
            [
                "--mount",
                _mount(
                    volume,
                    destination,
                    kind="volume",
                    readonly=False,
                ),
            ]
        )
    command.extend([IMAGE, *entrypoint_args])
    return command


def validate_tool_versions(versions: JsonObject) -> None:
    for tool, marker in TOOL_VERSION_MARKERS.items():
        actual = versions.text(tool)
        if actual is None or marker not in actual:
            raise ValueError(
                f"{tool} version mismatch: expected marker {marker!r}, got {versions.value(tool)!r}"
            )


def busy_reasons(
    containers: list[ContainerActivity], process_names: list[str]
) -> list[str]:
    reasons = []
    for container in containers:
        lowered = container.name.lower()
        if (
            any(marker in lowered for marker in COMPETING_CONTAINERS)
            and container.cpu_percent >= BUSY_CPU_PERCENT
        ):
            reasons.append(
                f"container {container.name} is using {container.cpu_percent:.2f}% CPU"
            )
    for name in sorted(set(process_names)):
        normalized = Path(name).stem.lower()
        if normalized in COMPETING_PROCESSES:
            reasons.append(f"host process {name} is active")
    return reasons


def _quarantine_contaminated_sample(sample_dir: Path) -> Path:
    destination = sample_dir.with_name(
        f"{sample_dir.name}.contaminated-{time.time_ns()}"
    )
    sample_dir.rename(destination)
    return destination


def _reject_contaminated_sample(sample_dir: Path, contamination: list[str]) -> None:
    _write_json(
        sample_dir / "infrastructure-invalid.json",
        SampleInvalidity(
            valid=False,
            invalid_reasons=[
                f"timed sample overlapped {reason}" for reason in contamination
            ],
        ),
    )
    quarantine = _quarantine_contaminated_sample(sample_dir)
    raise RuntimeError(
        (f"timed sample was contaminated; evidence retained at {quarantine}: ")
        + "; ".join(contamination)
    )


class SampleGuardFailure(RuntimeError):
    """A sample that ran cleanly and then failed its perf floor.

    Carries the recorded result so the campaign can index the evidence before
    it stops. Distinct from an infrastructure failure, where there is no valid
    sample to record.
    """

    def __init__(self, item: SampleResult, cause: Exception) -> None:
        super().__init__(str(cause))
        self.item = item


def failed_rows(results: list[SampleResult]) -> list[BenchmarkTest]:
    """The test of every recorded sample that missed its floor.

    Reads the campaign index rather than a parallel tally, so a run cannot
    report success while `campaign.json` records a failure.
    """
    return [item.test_key for item in results if not item.met_floor]


def validate_completed_results(
    campaign_dir: Path, results: list[SampleResult], expected_attempts: int
) -> None:
    for item in results:
        artifacts = item.artifacts
        if (
            len(artifacts.raw_logs) != expected_attempts
            or len(artifacts.attempt_json) != expected_attempts
        ):
            raise ValueError(
                "completed campaign result has incomplete sample artifacts"
            )
        missing = [
            path for path in artifacts.paths() if not (campaign_dir / path).is_file()
        ]
        if missing:
            raise ValueError(
                "completed campaign result is missing artifacts: " + ", ".join(missing)
            )
        validate_sample_summary(
            _load_json(campaign_dir / artifacts.summary_json), expected_attempts
        )


def _run(
    command: list[str],
    *,
    capture: bool = False,
    check: bool = True,
    timeout_seconds: float | None = None,
) -> subprocess.CompletedProcess[str]:
    print("+ " + subprocess.list2cmdline(command), flush=True)
    return subprocess.run(
        command,
        cwd=REPO_ROOT,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=capture,
        check=check,
        timeout=timeout_seconds,
    )


def _run_sample_command(command: list[str], container_name: str) -> MonitoredExit:
    print("+ " + subprocess.list2cmdline(command), flush=True)
    process = subprocess.Popen(command, cwd=REPO_ROOT, text=True, encoding="utf-8")
    return perf_sample_monitor.monitor_sample_process(
        process,
        container_name,
        lambda finished: _sample_process_names(container_name, finished),
        _container_stats,
        busy_reasons,
    )


def _git_output(*args: str) -> str:
    return _run(["git", *args], capture=True).stdout.strip()


def _ensure_clean_checkout() -> str:
    if _git_output("status", "--porcelain"):
        raise RuntimeError("standalone campaign requires a clean committed checkout")
    return _git_output("rev-parse", "HEAD")


def _build_image(rebuild: bool) -> None:
    inspected = subprocess.run(
        [
            "docker",
            "image",
            "inspect",
            "--format",
            '{{index .Config.Labels "org.zccache.campaign.recipe"}}',
            IMAGE,
        ],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    current_recipe = inspected.stdout.strip() if inspected.returncode == 0 else None
    if rebuild or current_recipe != recipe_sha256():
        _run(docker_build_command())


def _ensure_volumes() -> None:
    for volume in BUILD_VOLUMES:
        _run(["docker", "volume", "create", volume], capture=True)


def _image_digest() -> str:
    return _run(
        ["docker", "image", "inspect", "--format", "{{.Id}}", IMAGE],
        capture=True,
    ).stdout.strip()


def _container_stats() -> list[ContainerActivity]:
    try:
        output = _run(
            [
                "docker",
                "stats",
                "--no-stream",
                "--format",
                "{{.Name}}|{{.CPUPerc}}",
            ],
            capture=True,
            timeout_seconds=15,
        ).stdout
    except subprocess.TimeoutExpired as error:
        raise RuntimeError("Docker container activity probe timed out") from error
    parsed = []
    for line in output.splitlines():
        name, separator, percent = line.partition("|")
        if separator:
            try:
                parsed.append(ContainerActivity(name, float(percent.rstrip("%"))))
            except ValueError:
                continue
    return parsed


def _process_names() -> list[str]:
    if os.name == "nt":
        try:
            result = subprocess.run(
                ["tasklist", "/fo", "csv", "/nh"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                check=False,
                timeout=HOST_PROCESS_ENUMERATION_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired as error:
            raise RuntimeError("host process enumeration timed out") from error
        if result.returncode != 0 or not result.stdout.strip():
            raise RuntimeError("host process enumeration failed")
        output = result.stdout
        return [row[0] for row in csv.reader(output.splitlines()) if row]
    output = subprocess.run(
        ["ps", "-eo", "comm="],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    ).stdout
    return [line.strip() for line in output.splitlines() if line.strip()]


def _sample_container_process_ids(container_name: str) -> set[int]:
    top = subprocess.run(
        ["docker", "top", container_name, "-eo", "pid"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
        timeout=HOST_PROCESS_ENUMERATION_TIMEOUT_SECONDS,
    )
    if top.returncode != 0:
        raise RuntimeError("sample container process enumeration failed")
    return {
        int(line.strip()) for line in top.stdout.splitlines() if line.strip().isdigit()
    }


def _linux_sample_process_names(container_name: str) -> list[str]:
    container_pids_before = _sample_container_process_ids(container_name)
    host = subprocess.run(
        ["ps", "-eo", "pid=,ppid=,comm="],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
        timeout=HOST_PROCESS_ENUMERATION_TIMEOUT_SECONDS,
    )
    if host.returncode != 0:
        raise RuntimeError("host process enumeration failed")
    processes = []
    for line in host.stdout.splitlines():
        fields = line.strip().split(maxsplit=2)
        if len(fields) == 3 and fields[0].isdigit() and fields[1].isdigit():
            processes.append(HostProcess(int(fields[0]), int(fields[1]), fields[2]))
    container_pids_after = _sample_container_process_ids(container_name)
    return perf_sample_monitor.process_names_outside_container(
        processes, container_pids_before, container_pids_after
    )


def _sample_process_names(container_name: str, finished: bool) -> list[str]:
    """Competing processes seen during a timed sample.

    The Windows branch deliberately skips the container-tree exclusion that
    #1438 added for Linux, and that is safe for a reason worth stating rather
    than leaving implicit: under Docker Desktop's WSL2 backend, container
    processes live in the WSL VM and are **invisible** to Windows process
    enumeration. Verified directly -- a container running a process named
    `rustc` yields zero hits from `Get-Process rustc` on the host -- so the
    sample cannot flag its own container work no matter what it compiles.

    Two consequences:

    - Adding the exclusion here would be dead code. Container PIDs are Linux
      PIDs in the VM and would never match a Windows PID.
    - The safety is a property of the *backend*, not of a guard in this file.
      If the Docker backend ever changes to one whose container processes are
      visible to the host (Windows containers, process isolation), a campaign
      would start flagging itself and this branch would need a real exclusion.

    `finished` takes the same path because a completed sample has no container
    tree left to exclude.
    """
    if os.name == "nt" or finished:
        return _active_process_names()
    return _linux_sample_process_names(container_name)


@dataclass(frozen=True, slots=True)
class ProcessCpu:
    """One process of a host snapshot and the CPU time it has used so far."""

    name: str
    cpu_seconds: float


def active_windows_process_names(
    first: dict[int, ProcessCpu],
    second: dict[int, ProcessCpu],
    minimum_cpu_seconds: float = 0.001,
) -> list[str]:
    def progressed(pid: int, cpu_seconds: float) -> bool:
        """Burned CPU between the two samples, or appeared during them.

        A process that arrives mid-sample has no baseline to compare against
        and is assumed active -- it may be about to do work.
        """
        previous = first.get(pid)
        return previous is None or (
            cpu_seconds - previous.cpu_seconds >= minimum_cpu_seconds
        )

    # A cargo that is *working* implies rustc children are imminent even if
    # none has burned measurable CPU yet. A cargo sitting idle implies
    # nothing, which is the distinction this used to miss.
    cargo_active = any(
        Path(process.name).stem.lower() == "cargo"
        and progressed(pid, process.cpu_seconds)
        for pid, process in second.items()
    )

    active = []
    for pid, process in second.items():
        normalized = Path(process.name).stem.lower()
        if normalized not in COMPETING_PROCESSES:
            continue
        if normalized == "rustc" and cargo_active:
            active.append(process.name)
            continue
        # Presence alone used to mean "busy" for everything except rustc, so a
        # single idle orphan -- a cargo left behind by a killed build, burning
        # no CPU -- marked the host permanently busy and blocked every
        # campaign. Consuming no CPU between two samples is not competing for
        # it, whatever the process is called.
        if progressed(pid, process.cpu_seconds):
            active.append(process.name)
    return active


def _windows_process_snapshot() -> dict[int, ProcessCpu] | None:
    import ctypes
    from ctypes import wintypes

    try:
        result = subprocess.run(
            ["tasklist", "/fo", "csv", "/nh"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
            timeout=HOST_PROCESS_ENUMERATION_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired:
        return None
    if result.returncode != 0 or not result.stdout.strip():
        return None

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.GetProcessTimes.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(wintypes.FILETIME),
        ctypes.POINTER(wintypes.FILETIME),
        ctypes.POINTER(wintypes.FILETIME),
        ctypes.POINTER(wintypes.FILETIME),
    ]
    kernel32.GetProcessTimes.restype = wintypes.BOOL
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    snapshot: dict[int, ProcessCpu] = {}
    for row in csv.reader(result.stdout.splitlines()):
        if len(row) < 2 or Path(row[0]).stem.lower() not in COMPETING_PROCESSES:
            continue
        try:
            pid = int(row[1])
        except ValueError:
            continue
        handle = kernel32.OpenProcess(0x1000, False, pid)
        if not handle:
            continue
        try:
            creation = wintypes.FILETIME()
            exit_time = wintypes.FILETIME()
            kernel = wintypes.FILETIME()
            user = wintypes.FILETIME()
            if not kernel32.GetProcessTimes(
                handle,
                ctypes.byref(creation),
                ctypes.byref(exit_time),
                ctypes.byref(kernel),
                ctypes.byref(user),
            ):
                continue
            kernel_ticks = kernel.dwLowDateTime | (kernel.dwHighDateTime << 32)
            user_ticks = user.dwLowDateTime | (user.dwHighDateTime << 32)
            snapshot[pid] = ProcessCpu(row[0], (kernel_ticks + user_ticks) / 10_000_000)
        finally:
            kernel32.CloseHandle(handle)
    return snapshot


def _active_process_names() -> list[str]:
    if os.name != "nt":
        return _process_names()
    names = _process_names()
    competing = [
        name for name in names if Path(name).stem.lower() in COMPETING_PROCESSES
    ]
    if not competing:
        return competing
    # Previously this short-circuited unless rustc was the *only* competing
    # process type, so the CPU-progress filter below was unreachable whenever
    # a cargo was present -- and an idle orphan cargo then marked the host
    # permanently busy. Sample whenever anything competing is present, and let
    # the filter decide from CPU progress rather than from presence.
    first = _windows_process_snapshot()
    if first is None:
        # No snapshot means no evidence of idleness. Report presence, which is
        # the conservative answer: refusing to time is safer than timing under
        # unknown load.
        return competing
    started = time.monotonic()
    time.sleep(1.0)
    second = _windows_process_snapshot()
    if second is None:
        return competing
    elapsed = time.monotonic() - started
    minimum_cpu_seconds = max(
        elapsed * max(os.cpu_count() or 1, 1) * BUSY_CPU_PERCENT / 100.0,
        MINIMUM_CPU_PROGRESS_SECONDS,
    )
    return active_windows_process_names(first, second, minimum_cpu_seconds)


def _require_quiet_host(samples: int = 3, delay_seconds: float = 2.0) -> None:
    for sample in range(samples):
        process_reasons = busy_reasons([], _active_process_names())
        if process_reasons:
            raise RuntimeError("host is busy: " + "; ".join(process_reasons))
        reasons = busy_reasons(_container_stats(), [])
        if reasons:
            raise RuntimeError("host is busy: " + "; ".join(reasons))
        if sample + 1 < samples:
            time.sleep(delay_seconds)


def _docker_identity() -> DockerIdentity:
    docker = _run(
        ["docker", "info", "--format", "{{json .}}"], capture=True
    ).stdout.strip()
    return parse_docker_identity(parse_json_object(docker))


def fingerprint_host(facts: HostFacts) -> HostIdentity:
    canonical = json.dumps(to_json(facts), sort_keys=True, separators=(",", ":"))
    return HostIdentity(facts, hashlib.sha256(canonical.encode()).hexdigest())


def _host_identity() -> HostIdentity:
    return fingerprint_host(
        HostFacts(
            node=platform.node(),
            platform=platform.platform(),
            machine=platform.machine(),
            processor=platform.processor(),
            cpu_count=os.cpu_count(),
            docker=_docker_identity(),
        )
    )


def _benchmark_build_command(campaign_dir: Path) -> list[str]:
    return docker_run_command(
        repo_root=REPO_ROOT,
        results_dir=campaign_dir,
        container_name="zccache-standalone-build",
        entrypoint_args=["build"],
        artifacts_dir=campaign_dir / "fixture",
        artifacts_read_only=False,
    )


def _build_benchmark(campaign_dir: Path) -> list[str]:
    command = _benchmark_build_command(campaign_dir)
    _run(command)
    return command


def _fixture_hash(versions: JsonObject, artifact: str) -> str:
    sha256 = versions.text(FIXTURE_HASH_FIELDS[artifact]) or ""
    if not re.fullmatch(r"[0-9a-f]{64}", sha256):
        raise ValueError(f"{artifact} fixture SHA-256 is missing or invalid")
    return sha256


def _tool_versions(campaign_dir: Path) -> VerifiedTools:
    command = docker_run_command(
        repo_root=REPO_ROOT,
        results_dir=campaign_dir,
        container_name="zccache-standalone-verify",
        entrypoint_args=["verify"],
        artifacts_dir=campaign_dir / "fixture",
        results_read_only=True,
    )
    versions = parse_json_object(_run(command, capture=True).stdout)
    validate_tool_versions(versions)
    return VerifiedTools(
        versions=parse_tool_versions(versions),
        fixture_hashes=FixtureHashes(
            perf_bench_test=_fixture_hash(versions, "perf_bench_test"),
            zccache_ci=_fixture_hash(versions, "zccache-ci"),
        ),
        command=command,
    )


def _run_sample(
    campaign_dir: Path,
    language: str,
    test_name: str,
    attempts: int,
    identity: CampaignIdentity,
) -> SampleResult:
    sample_dir = campaign_dir / language.replace("+", "p") / test_name
    sample_dir.mkdir(parents=True, exist_ok=True)
    container_name = f"zccache-standalone-{language.replace('+', 'p')}-{test_name}"[:63]
    command = docker_run_command(
        repo_root=REPO_ROOT,
        results_dir=sample_dir,
        container_name=container_name,
        entrypoint_args=["run", language, test_name, str(attempts)],
        artifacts_dir=campaign_dir / "fixture",
    )
    result = _run_sample_command(command, container_name)
    contamination = result.contamination
    summary_path = sample_dir / "perf-guard-summary.json"
    if contamination and not summary_path.is_file():
        _reject_contaminated_sample(sample_dir, contamination)
    if not summary_path.is_file():
        raise RuntimeError(
            f"benchmark did not produce {summary_path} (exit={result.returncode})"
        )
    telemetry = _sample_cache_telemetry(sample_dir)
    summary = _enrich_summary(
        summary_path, result.returncode, identity, command, telemetry, contamination
    )
    if contamination:
        _reject_contaminated_sample(sample_dir, contamination)
    item = SampleResult(
        language=language,
        test=test_name,
        passed=True,
        peak_rss_bytes=_peak_rss_bytes(sample_dir / "resource-usage.txt"),
        command=command,
        cache_telemetry=telemetry,
        artifacts=artifact_paths(campaign_dir, sample_dir),
    )
    try:
        validate_sample_summary(summary, attempts)
    except (ValueError, RuntimeError) as error:
        # The sample is real evidence -- it ran, produced artifacts, and was
        # measured. Losing it from the index because it missed a floor is
        # exactly backwards: a failing row is the row you most want linked.
        failed = replace(item, passed=False, failure=str(error))
        raise SampleGuardFailure(failed, error) from error
    return item


def _render_markdown(identity: CampaignIdentity, results: list[SampleResult]) -> str:
    lines = [
        "# Standalone Linux Docker performance campaign",
        "",
        f"- Commit: `{identity.commit}`",
        f"- Image: `{identity.image_digest}`",
        f"- Attempts per test: {identity.attempts}",
        f"- Host: `{identity.host_fingerprint}`",
        "",
        "| Language | Test | Status | Peak RSS | Summary | Raw logs |",
        "|---|---|---|---:|---|---|",
    ]
    for item in results:
        rss = item.peak_rss_bytes
        rss_text = "n/a" if rss is None else f"{rss / 1024 / 1024:.1f} MiB"
        log_links = ", ".join(
            f"[#{index}]({path})"
            for index, path in enumerate(item.artifacts.raw_logs, start=1)
        )
        lines.append(
            (
                f"| {item.language} | `{item.test}` | "
                f"{'PASS' if item.met_floor else 'FAIL'} | {rss_text} | "
                f"[JSON]({item.artifacts.summary_json}) | {log_links} |"
            )
        )
    return "\n".join(lines) + "\n"


def _selected_inventory(
    language: str | None, test_name: str | None
) -> list[BenchmarkTest]:
    inventory = campaign_inventory()
    if language:
        inventory = [item for item in inventory if item.language == language]
    if test_name:
        inventory = [item for item in inventory if item.test == test_name]
    if not inventory:
        raise ValueError("no registered benchmark matches the requested filters")
    return inventory


def run_campaign(args: argparse.Namespace) -> Path:
    commit = _ensure_clean_checkout()
    inventory = _selected_inventory(args.language, args.test)
    campaign_dir = (
        args.output_dir
        or default_campaign_dir(commit, args.language, args.test, args.attempts)
    ).resolve()
    identity_path = campaign_dir / "campaign-identity.json"
    if args.resume:
        if not identity_path.is_file():
            raise RuntimeError(f"cannot resume campaign without {identity_path}")
    else:
        campaign_dir.mkdir(parents=True, exist_ok=True)
        if identity_path.exists():
            raise RuntimeError(
                f"campaign already exists: {campaign_dir}; pass --resume"
            )
        (campaign_dir / "fixture").mkdir(parents=True, exist_ok=True)

    _build_image(args.rebuild_image)
    _ensure_volumes()
    benchmark_build_command = (
        _benchmark_build_command(campaign_dir)
        if args.resume
        else _build_benchmark(campaign_dir)
    )
    tools = _tool_versions(campaign_dir)
    host = _host_identity()
    identity = CampaignIdentity(
        commit=commit,
        ref=_git_output("rev-parse", "--abbrev-ref", "HEAD"),
        dirty=False,
        image_digest=_image_digest(),
        host_fingerprint=host.fingerprint,
        inventory=[item.to_wire() for item in inventory],
        attempts=args.attempts,
        fixture=Fixture(tools.fixture_hashes),
    )
    if args.resume:
        validate_resume_identity(_load_json(identity_path), identity)
    else:
        _write_json(identity_path, identity)

    campaign_path = campaign_dir / "campaign.json"
    campaign = (
        parse_campaign(_load_json(campaign_path))
        if args.resume and campaign_path.exists()
        else Campaign(
            schema_version=1,
            identity=identity,
            host=host,
            tool_versions=tools.versions,
            commands=CampaignCommands(
                image_build=docker_build_command(),
                benchmark_build=benchmark_build_command,
                verify=tools.command,
            ),
            results=[],
        )
    )
    if args.resume:
        validate_completed_results(campaign_dir, campaign.results, args.attempts)
    # Only passing samples count as done, so `--resume` retries a row that
    # missed its floor rather than treating the failure as settled.
    completed = {item.test_key for item in campaign.results if item.met_floor}

    def record(item: SampleResult) -> None:
        nonlocal campaign
        others = [
            existing
            for existing in campaign.results
            if existing.test_key != item.test_key
        ]
        campaign = replace(campaign, results=[*others, item])
        _write_json(campaign_path, campaign)
        (campaign_dir / "README.md").write_text(
            _render_markdown(campaign.identity, campaign.results), encoding="utf-8"
        )

    for selected in inventory:
        if selected in completed:
            continue
        _require_quiet_host()
        try:
            item = _run_sample(
                campaign_dir,
                selected.language,
                selected.test,
                args.attempts,
                identity,
            )
        except SampleGuardFailure as failure:
            record(failure.item)
            if not getattr(args, "keep_going", False):
                raise
            # Coverage mode: a row that misses its floor is recorded and the
            # campaign moves on. #1116's close criterion wants evidence for
            # all four language families, and at least one row is failing for
            # structural reasons rather than fixable ones (#1437), so
            # stopping at the first red row makes that criterion unreachable.
            print(
                (
                    f"WARNING: {selected.language}/{selected.test} missed its floor; continuing "
                    "because --keep-going was passed"
                ),
                file=sys.stderr,
            )
            continue
        record(item)
    return campaign_dir


def build_arg_parser() -> argparse.ArgumentParser:
    """Campaign CLI. Split out of `main` so flag defaults are testable."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--language", choices=benchmark_stats.LANGUAGES)
    parser.add_argument("--test")
    parser.add_argument("--attempts", type=int, default=DEFAULT_ATTEMPTS)
    parser.add_argument("--output-dir", type=Path)
    parser.add_argument("--resume", action="store_true")
    parser.add_argument("--rebuild-image", action="store_true")
    parser.add_argument(
        "--keep-going",
        action="store_true",
        help=(
            "record a sample that misses its perf floor and continue, instead "
            "of stopping. Still exits non-zero. Use to gather full "
            "four-language coverage when a row is failing (#1116)."
        ),
    )
    return parser


def main() -> int:
    parser = build_arg_parser()
    args = parser.parse_args()
    if args.attempts < 1:
        parser.error("--attempts must be at least 1")
    if args.test and not args.language:
        parser.error("--test requires --language")
    try:
        output = run_campaign(args)
    except (RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    # Derived from the recorded results rather than tracked separately, so the
    # exit code cannot disagree with the campaign index (#1458 records a
    # failing sample; this reads it back).
    failed = failed_rows(parse_campaign(_load_json(output / "campaign.json")).results)
    if failed:
        rows = ", ".join(f"{item.language}/{item.test}" for item in failed)
        print(f"campaign complete with failing rows: {output}")
        print(f"ERROR: {len(failed)} sample(s) below floor: {rows}", file=sys.stderr)
        return 1
    print(f"campaign complete: {output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

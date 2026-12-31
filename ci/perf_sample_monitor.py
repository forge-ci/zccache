"""Host-contention monitoring for standalone performance samples."""

from __future__ import annotations

import subprocess
import time
from collections.abc import Callable
from dataclasses import dataclass

SAMPLE_MONITOR_INTERVAL_SECONDS = 2.0
SAMPLE_CONTAINER_MONITOR_INTERVAL_SECONDS = 10.0


@dataclass(frozen=True, slots=True)
class HostProcess:
    pid: int
    parent_pid: int
    name: str


@dataclass(frozen=True, slots=True)
class ContainerActivity:
    name: str
    cpu_percent: float


@dataclass(frozen=True, slots=True)
class MonitoredExit:
    """A finished sample and the competing activity seen while it ran."""

    returncode: int
    contamination: list[str]


def process_names_outside_container(
    processes: list[HostProcess],
    container_pids_before: set[int],
    container_pids_after: set[int],
) -> list[str]:
    excluded_pids = container_pids_before | container_pids_after
    while True:
        descendants = {
            process.pid
            for process in processes
            if process.parent_pid in excluded_pids and process.pid not in excluded_pids
        }
        if not descendants:
            break
        excluded_pids.update(descendants)
    return [process.name for process in processes if process.pid not in excluded_pids]


def monitor_sample_process(
    process: subprocess.Popen[str],
    container_name: str,
    process_probe: Callable[[bool], list[str]],
    container_probe: Callable[[], list[ContainerActivity]],
    busy_reasons: Callable[[list[ContainerActivity], list[str]], list[str]],
) -> MonitoredExit:
    """Wait for a timed sample while recording any competing host activity."""
    detected: set[str] = set()
    next_container_probe = 0.0
    while True:
        try:
            return_code = process.wait(timeout=SAMPLE_MONITOR_INTERVAL_SECONDS)
            finished = True
        except subprocess.TimeoutExpired:
            finished = False

        try:
            detected.update(busy_reasons([], process_probe(finished)))
        except (RuntimeError, subprocess.SubprocessError) as error:
            detected.add(f"host process monitor failed: {error}")
        now = time.monotonic()
        if finished or now >= next_container_probe:
            try:
                containers = [
                    item for item in container_probe() if item.name != container_name
                ]
                detected.update(busy_reasons(containers, []))
            except (RuntimeError, subprocess.SubprocessError) as error:
                detected.add(f"container monitor failed: {error}")
            next_container_probe = now + SAMPLE_CONTAINER_MONITOR_INTERVAL_SECONDS
        if finished:
            return MonitoredExit(return_code, sorted(detected))

"""Parse the runner-identity block that `ci/runner_identity.sh` logs (#1861, #1807).

Perf Guard prints, once per job, a delimited block of `runner.<key>=<value>`
lines plus a closing `runner-identity-delta` line. This module turns a raw
GitHub Actions log (timestamp prefixes and all) back into typed records so an
analysis script can group attempts by runner CPU model. Observability only:
nothing here feeds a threshold or pass/fail decision.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, replace

BEGIN_MARKER = "runner-identity-begin"
END_MARKER = "runner-identity-end"
DELTA_MARKER = "runner-identity-delta"
KEY_PREFIX = "runner."

# `2026-09-30T12:00:00.1234567Z ` prefix on raw Actions log lines.
_TIMESTAMP = re.compile(r"^\d{4}-\d{2}-\d{2}T[\d:.]+Z\s+")


@dataclass(frozen=True, slots=True)
class RunnerDelta:
    """Load and CPU steal over the job. `None` means the probe had no number."""

    steal_ticks: int | None
    total_ticks: int | None
    steal_pct: float | None
    load1_end: float | None
    load5_end: float | None


@dataclass(frozen=True, slots=True)
class RunnerIdentity:
    """One probe block. The probe prints `unknown` for a value it cannot read:
    text fields keep that word, numeric fields become `None`."""

    cpu_model: str | None
    logical_cores: int | None
    mem_total_kb: int | None
    kernel: str | None
    image_os: str | None
    image_version: str | None
    name: str | None
    arch: str | None
    steal_ticks_begin: int | None
    total_ticks_begin: int | None
    load1_begin: float | None
    load5_begin: float | None
    delta: RunnerDelta | None = None


@dataclass(frozen=True, slots=True)
class CpuModelGroup:
    cpu_model: str
    blocks: list[RunnerIdentity]


def _int(value: str | None) -> int | None:
    try:
        return int(value) if value is not None else None
    except ValueError:
        return None


def _float(value: str | None) -> float | None:
    try:
        return float(value) if value is not None else None
    except ValueError:
        return None


def _clean(line: str) -> str:
    return _TIMESTAMP.sub("", line.rstrip("\r\n").strip())


def _parse_block(values: dict[str, str]) -> RunnerIdentity:
    return RunnerIdentity(
        cpu_model=values.get("cpu_model"),
        logical_cores=_int(values.get("logical_cores")),
        mem_total_kb=_int(values.get("mem_total_kb")),
        kernel=values.get("kernel"),
        image_os=values.get("image_os"),
        image_version=values.get("image_version"),
        name=values.get("name"),
        arch=values.get("arch"),
        steal_ticks_begin=_int(values.get("steal_ticks_begin")),
        total_ticks_begin=_int(values.get("total_ticks_begin")),
        load1_begin=_float(values.get("load1_begin")),
        load5_begin=_float(values.get("load5_begin")),
    )


def _parse_delta(line: str) -> RunnerDelta:
    values: dict[str, str] = {}
    for token in line.split()[1:]:
        key, sep, value = token.partition("=")
        if sep:
            values[key] = value
    return RunnerDelta(
        steal_ticks=_int(values.get("steal_ticks")),
        total_ticks=_int(values.get("total_ticks")),
        steal_pct=_float(values.get("steal_pct")),
        load1_end=_float(values.get("load1_end")),
        load5_end=_float(values.get("load5_end")),
    )


def parse_runner_identity(text: str) -> list[RunnerIdentity]:
    """Return one record per runner-identity block found in `text`.

    `delta` is set when a `runner-identity-delta` line followed the block.
    Blocks that never reach the end marker are skipped. Returns `[]` when the
    log has no block.
    """
    blocks: list[RunnerIdentity] = []
    current: dict[str, str] | None = None
    for raw in text.splitlines():
        line = _clean(raw)
        if line.startswith(BEGIN_MARKER):
            current = {}
        elif line.startswith(END_MARKER):
            if current is not None:
                blocks.append(_parse_block(current))
            current = None
        elif current is not None:
            if line.startswith(KEY_PREFIX) and "=" in line:
                key, _, value = line[len(KEY_PREFIX) :].partition("=")
                current[key] = value
        elif line.startswith(DELTA_MARKER) and blocks:
            blocks[-1] = replace(blocks[-1], delta=_parse_delta(line))
    return blocks


def group_by_cpu_model(blocks: list[RunnerIdentity]) -> list[CpuModelGroup]:
    """Group parsed blocks by `cpu_model` (missing model groups as "unknown")."""
    groups: dict[str, list[RunnerIdentity]] = {}
    for block in blocks:
        groups.setdefault(block.cpu_model or "unknown", []).append(block)
    return [CpuModelGroup(model, members) for model, members in groups.items()]

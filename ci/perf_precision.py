"""Nanosecond timings for rows gated on an absolute warm-hit budget."""

from __future__ import annotations

import json
from dataclasses import dataclass, replace

from ci import benchmark_metrics, perf_floor
from ci.benchmark_records import Mode, TableRow


@dataclass(frozen=True, slots=True)
class WarmRecord:
    """Nanosecond durations of one warm record; None where a field is unusable."""

    row: perf_floor.RowKey
    bare_ns: int | None
    sccache_ns: int | None
    zccache_ns: int | None


def _usable_ns(value: object) -> int | None:
    if isinstance(value, int) and not isinstance(value, bool) and value > 0:
        return value
    return None


def parse_warm_record(line: str) -> WarmRecord | None:
    """The warm metric record on a log line, if it carries a readable one."""
    _, marker, encoded = line.partition(benchmark_metrics.RECORD_PREFIX)
    if not marker:
        return None
    try:
        record: object = json.loads(encoded)
    except json.JSONDecodeError:
        return None
    if not isinstance(record, dict) or record.get("mode") != Mode.WARM.value:
        return None
    return WarmRecord(
        row=perf_floor.RowKey(
            str(record.get("benchmark")), str(record.get("scenario"))
        ),
        bare_ns=_usable_ns(record.get("bare_duration_ns")),
        sccache_ns=_usable_ns(record.get("sccache_duration_ns")),
        zccache_ns=_usable_ns(record.get("zccache_duration_ns")),
    )


def _refined(row: TableRow, record: WarmRecord | None) -> TableRow:
    if (
        record is None
        or record.zccache_ns is None
        or row.mode is not Mode.WARM
        or perf_floor.warm_hit_budget_seconds(row.benchmark, row.scenario) is None
    ):
        return row
    zccache_ns = record.zccache_ns
    refined = replace(row, zccache_seconds=zccache_ns / 1e9)
    if record.bare_ns is not None:
        refined = replace(
            refined,
            bare_seconds=record.bare_ns / 1e9,
            zccache_vs_bare_ratio=round(record.bare_ns / zccache_ns, 3),
        )
    if record.sccache_ns is not None:
        refined = replace(
            refined,
            sccache_seconds=record.sccache_ns / 1e9,
            zccache_vs_sccache_ratio=round(record.sccache_ns / zccache_ns, 3),
        )
    return refined


def apply_metric_precision(rows: list[TableRow], text: str) -> list[TableRow]:
    """Replace display-rounded timings of budget-gated warm rows with the ns record.

    The benchmark table prints durations as `{:.3}s`, i.e. whole milliseconds,
    so a 0.33 ms hit reads `0.000s` and a 0.6 ms hit reads `0.001s`; the table
    parser then reconstructs the hit from an integer-rounded ratio. That is
    not accurate enough for an absolute budget near a rounding boundary, so
    for rows in `WARM_HIT_BUDGET_SECONDS` take the nanosecond durations from
    the `ZCCACHE_BENCH_METRIC_V1` record the same run already emitted and
    recompute the ratios from them. Rows without a usable record keep their
    table values for compatibility with older benchmark binaries.
    """
    # The last record of a row wins.
    records = {
        record.row: record
        for line in text.splitlines()
        if (record := parse_warm_record(line)) is not None
    }
    return [
        _refined(row, records.get(perf_floor.RowKey(row.benchmark, row.scenario)))
        for row in rows
    ]

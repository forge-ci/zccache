"""Runner-invariant ratio floors for fixed-overhead cold checks (#1445).

A cold miss costs the bare compile plus zccache's own work (dispatch, include
scan, hashing, store). That added cost is roughly constant in wall-clock
terms, not a fraction of the compile, so the `bare / zccache` ratio depends on
how fast the runner's compiler is: the same overhead `o` over a bare time `b`
gives `b / (b + o)`, which falls as `b` falls.

Hosted `ubuntu-latest` jobs land on two runner classes. On the class the
floors were calibrated on, the 50-file C cold row's bare run takes about 2.2s;
on the faster class it takes 1.1-1.8s. Over 60 `main` runs (2026-09-17..26)
zccache's added cold time stayed in the same 0.3-0.55s band on both, yet every
C cold-row failure since 2026-09-23 was on the fast class, where a 0.80x floor
leaves ~0.3s for that band. The verdict came from the hardware lottery.

For a check listed in `REFERENCE_BARE_SECONDS`, the floor keeps the absolute
meaning it had on the calibration runner: the allowed added time is
`(1 / floor - 1) * reference`. A runner at or slower than the reference gets
exactly the configured floor; a faster runner is held to the same added-time
budget, expressed as a lower ratio. A real regression (the added time growing)
fails on both classes as it does today on the calibration class.
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True, slots=True)
class RowKey:
    """One benchmark row, whatever it is compared against."""

    benchmark: str
    scenario: str


@dataclass(frozen=True, slots=True)
class CheckKey:
    """One benchmark row compared against one baseline (`bare` or `sccache`)."""

    benchmark: str
    scenario: str
    baseline: str


# (benchmark id, scenario, baseline) -> median bare seconds on the runner class
# the floor was calibrated on. Values are the median bare time of the check's
# passing `main` runs, 2026-09-17..26 (see #1445 for the per-run data).
REFERENCE_BARE_SECONDS: dict[CheckKey, float] = {
    CheckKey("c-inline", "Single-file, Cold", "bare"): 2.17,
    CheckKey("rust", "Check, Cold", "bare"): 1.29,
}


def reference_bare_seconds(
    benchmark: str, scenario: str, baseline: str
) -> float | None:
    """The calibration-runner bare time for a check, or None if it is not re-based."""
    return REFERENCE_BARE_SECONDS.get(CheckKey(benchmark, scenario, baseline))


def effective_floor(
    threshold: float,
    reference_seconds: float | None,
    baseline_seconds: float | None,
) -> float:
    """Ratio floor for one sample measured with `baseline_seconds` of bare time.

    Identical to `threshold` unless the check is re-based and this runner's
    bare run beat the reference, in which case the floor is lowered only as far
    as keeps the reference runner's added-time budget.
    """
    if (
        reference_seconds is None
        or baseline_seconds is None
        or baseline_seconds <= 0
        or not 0 < threshold < 1
        or baseline_seconds >= reference_seconds
    ):
        return threshold
    allowed_added_seconds = (1 / threshold - 1) * reference_seconds
    return baseline_seconds / (baseline_seconds + allowed_added_seconds)


# #1773: warm-row ratio floors, ratcheted against release-profile Perf Guard
# samples collected after #1767 switched the hosted daemon build from dev to
# release profile.
#
# Every hosted `main`-push Perf Guard run that actually reached the
# `perf-guard` matrix job (the job that exercises the benchmark rows) is
# gated behind the `Cache pre-prune barrier`; most pushes in this window
# failed that unrelated barrier before the benchmark job ever started (#1758,
# fixed by #1781). Three release-profile runs produced full benchmark data in
# the window after #1767 merged (2026-09-28T21:14:21Z):
#
#   - 36478788423 (workflow_dispatch on the #1767 branch, same code as main
#     post-merge; cited in #1767's own PR body as "the first release-profile
#     hosted run")
#   - 36493296576 (main push)
#   - 36504459992 (main push)
#
# That is 3 runs (3-4 samples per row: `rust` rows retried an extra internal
# attempt), short of the >=10 the issue asks for -- there simply were not 10
# green hosted runs in the available window. Recorded honestly here and in
# `ci/perf_threshold_history.json`; collecting more samples as `main` produces
# them is tracked as a follow-up under #1779/#1778.
#
# Each floor below is `min(observed warm ratio) / 1.2` -- 20% headroom under
# the worst sample seen, on the same "min or percentile times a margin"
# convention `effective_floor` above and the existing per-scenario overrides
# in `ci/perf_guard.py` already use. Warm ratios only (cold floors already
# have runner-class rebasing via `REFERENCE_BARE_SECONDS` above, and their
# release-profile shift was mild -- 0.73-0.77x dev to 0.83-0.84x release --
# so they are left as-is).
#
# (benchmark, scenario, baseline) -> floor. See ci/perf_threshold_history.json
# for the full per-row sample table (n, min/median/max, margin, run ids).
#
# #1807 revisions (provenance record in ci/perf_threshold_history.json):
# * The four sub-millisecond link rows (`c-static-library-link`,
#   `cpp-driver-link`, bare + sccache) moved to `WARM_HIT_BUDGET_SECONDS`.
# * The `cpp-response-file` "Multi-file RSP, Warm" floors were re-derived with
#   the same `min / 1.2` rule over 15 main runs (per-run best of the retained
#   attempts, the statistic the gate uses) instead of 3. The original 3 all came
#   from the slow hosted runner class (bare ~9.9 s); the fast class (bare
#   ~4.5 s) lands at 407-455x, below the old 411.2x / 408.5x floors.
# Every other row's worst per-run best ratio in those 15 runs clears its floor.
WARM_RATIO_FLOORS: dict[CheckKey, float] = {
    CheckKey("c-inline", "Single-file, Warm", "bare"): 24.35,
    CheckKey("c-inline", "Single-file, Warm", "sccache"): 2.85,
    CheckKey("cpp-inline", "Single-file, Warm", "bare"): 104.3,
    CheckKey("cpp-inline", "Single-file, Warm", "sccache"): 3.06,
    CheckKey("cpp-response-file", "Multi-file RSP, Warm", "bare"): 339.1,
    CheckKey("cpp-response-file", "Multi-file RSP, Warm", "sccache"): 337.2,
    CheckKey("cpp-response-file", "Single-file RSP, Warm", "bare"): 79.1,
    CheckKey("cpp-response-file", "Single-file RSP, Warm", "sccache"): 2.34,
    CheckKey("cpp-sibling-remap", "Sibling-workspace no __FILE__, Warm", "bare"): 93.5,
    CheckKey(
        "cpp-sibling-remap", "Sibling-workspace no __FILE__, Warm", "sccache"
    ): 2.79,
    CheckKey(
        "cpp-sibling-remap", "Sibling-workspace with __FILE__, Warm", "bare"
    ): 92.8,
    CheckKey(
        "cpp-sibling-remap", "Sibling-workspace with __FILE__, Warm", "sccache"
    ): 122.4,
    CheckKey("rust", "Build, Warm", "bare"): 9.69,
    CheckKey("rust", "Build, Warm", "sccache"): 12.2,
    CheckKey("rust", "Check, Warm", "bare"): 6.72,
    CheckKey("rust", "Check, Warm", "sccache"): 9.98,
    CheckKey("rust-sibling-remap", "Sibling-workspace, Warm", "bare"): 10.2,
    CheckKey("rust-sibling-remap", "Sibling-workspace, Warm", "sccache"): 12.39,
}


def warm_ratio_floor(benchmark: str, scenario: str, baseline: str) -> float | None:
    """The ratcheted release-profile warm floor for a row, or None if unlisted.

    Falls back to the caller's existing default (currently 1.5x) for any row
    not in `WARM_RATIO_FLOORS` -- e.g. emscripten warm rows, which this
    ratchet has no hosted release-profile samples for.
    """
    return WARM_RATIO_FLOORS.get(CheckKey(benchmark, scenario, baseline))


# #1807: absolute zccache warm-hit budgets for rows whose hit is sub-millisecond.
#
# `bare / zccache` is the wrong statistic there. The hit itself is ~0.25-0.43 ms
# and steady, but the bare baseline (a 50-object `ar` / driver link) swings
# 36-70 ms with the hosted runner class, so the ratio swung 100-200x while
# zccache did not change (run 36735417112: 0.33 ms against a 38 ms baseline is
# 115x; a 0.38 ms hit against a 62 ms baseline in run 36540216239 is 165x). A
# floor on that ratio is a floor on the runner lottery. A regression changes
# the added time, so gate that directly: the hit must stay under a fixed budget.
#
# Budget = 2 x the worst hit seen in 15 release-profile main runs (max 0.426 ms
# for the archive link, 0.432 ms for the driver link), rounded up to 0.9 ms.
# That is 2x headroom over the noise and below #1768's ~1 ms/hit regression
# (warm C hit 1.4 ms -> 0.2 ms): a hit back at >= 1 ms fails. It applies to both
# the bare and sccache comparison, which share one zccache time. The precise
# hit time comes from the benchmark's ns metric record, not the table, which
# prints it in whole milliseconds (see `perf_guard.apply_metric_precision`).
# Provenance: ci/perf_threshold_history.json.
#
# (benchmark, scenario) -> max zccache warm-hit seconds.
# C++ batched warm: the compiler baseline varies 4.6-10.2 s while hits stay
# 7.97-15.42 ms. The old 581.3x/577.2x floors reject faster hits on faster
# runners. Reuse the absolute-budget policy, using ALL 17 retained attempts
# from 11 consecutive completed main runs (including failures), not best tries.
# Budget = ceil(max(hit_ns) * 1.2 / 100_000) * 100_000 ns = 18.5 ms.
# Same 20% calibration margin as the ratio ratchet; provenance and exact ns
# samples live in ci/perf_threshold_history.json. A 20 ms hit fails regardless
# of compiler speed. Each sample is already the median of five warm trials.
# Rust workspace link warm (#2430): the bare/sccache baseline varies
# 23.5-47.3 ms across hosted runner classes while zccache warm hits stay
# 7.15-12.34 ms. The old 3.25x/4.09x floors rejected faster hits (7.28 ms on
# run 49552512309 and 11.04 ms on run 49582332786) on faster runners while
# passing slower hits (11.22 ms on run 49582045038) on slower runners.
# Reuse the absolute-budget policy over ALL 25 retained attempts from 11
# consecutive completed main runs (including failures).
# Budget = ceil(max(hit_ns) * 1.2 / 100_000) * 100_000 ns = 14.9 ms.
# Still fails a +1 ms/hit (+5 ms over 5 trials -> 15 ms) regression on every
# runner class; provenance lives in ci/perf_threshold_history.json.
WARM_HIT_BUDGET_SECONDS: dict[RowKey, float] = {
    RowKey("c-static-library-link", "Static archive, Warm"): 0.0009,
    RowKey("cpp-driver-link", "Driver link, Warm"): 0.0009,
    RowKey("cpp-inline", "Multi-file, Warm"): 0.0185,
    RowKey("rust-workspace-link", "Workspace staticlib link, Warm"): 0.0149,
}


def warm_hit_budget_seconds(benchmark: str, scenario: str) -> float | None:
    """Absolute warm-hit budget for a calibrated row, or None if ratio-gated."""
    return WARM_HIT_BUDGET_SECONDS.get(RowKey(benchmark, scenario))


def hit_budget_floor(budget_seconds: float, baseline_seconds: float) -> float:
    """The `baseline / zccache` ratio equivalent to holding the hit to `budget`.

    `zccache <= budget` is `baseline / zccache >= baseline / budget`. Reports,
    the weakest-check pick and the miss margin all speak in ratio floors, so a
    budget row states its floor the same way `effective_floor` does for cold
    rows; the pass/fail decision itself compares times, not this ratio.
    """
    return baseline_seconds / budget_seconds

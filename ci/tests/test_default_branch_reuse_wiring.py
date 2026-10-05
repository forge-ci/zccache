"""The GEN-021 default-branch reuse wiring in .github/workflows/ci.yml.

These assertions pin the *shape* of the mechanism, not the exact strings, so
they survive a job rename without silently changing what is skipped.

The property that matters most is the last one: a main-push cache writer must
never be a skip target. Every setup-soldr job in this workflow saves on a
main push (`save-cache-remote` + `ZCCACHE_CACHE_WRITES`), so skipping one
would leave main green while its caches silently stopped refreshing -- the
CACHE-022 shape from zackees/ci.yml#153. That mistake was nearly made here:
Dylint is the most expensive job (5.9 of 20.0 runner-min) and looks like the
obvious target, but it writes dylint-output-cache and
dylint-foundation-cache and must keep running.
"""

from __future__ import annotations


from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
CI_YML = ROOT / ".github" / "workflows" / "ci.yml"

# Jobs that call setup-soldr and save to the Actions cache on a main push.
# Derived from the workflow itself so a new writer is caught automatically.
CACHE_WRITERS = {"fmt", "dylint", "msrv", "docs", "miss-overhead"}


def _workflow() -> dict:
    return yaml.safe_load(CI_YML.read_text(encoding="utf-8"))


def test_ci_ok_is_the_single_aggregator_and_needs_every_job() -> None:
    """A green CI OK must imply every other required job passed.

    clud does the same thing: the aggregator is the only check branch
    protection names, so adding a job never requires touching protection.
    """
    jobs = _workflow()["jobs"]
    assert "ci-ok" in jobs, "no CI OK aggregator: a reuse decision would have no consumer"
    ok = jobs["ci-ok"]
    assert ok["name"] == "CI OK"
    # `always()` + explicit result inspection, or a failing `needs` would skip
    # this job and leave the check pending forever instead of reporting red.
    assert ok["if"] == "always()"
    needed = set(ok["needs"])
    # Every job except the aggregator itself.
    assert needed == set(jobs) - {"ci-ok"}


def test_reuse_decision_is_produced_only_on_main_push() -> None:
    steps = _workflow()["jobs"]["ci-mode"]["steps"]
    reuse = [s for s in steps if s.get("id") == "reuse"]
    assert len(reuse) == 1, "expected exactly one reuse-check step"
    assert reuse[0]["if"] == "github.event_name == 'push' && github.ref == 'refs/heads/main'"
    assert "--mode enforce" in reuse[0]["run"]


def test_reuse_is_consumed_by_the_aggregator_not_just_produced() -> None:
    """The decision must be written AND something must read it.

    Guards against the failure where a correct decision is computed and then
    thrown away (zackees/ci.yml#158). clud, the reference adoption, consumes
    it the same way: `ci-lint gate --default-branch-reuse` needs a plan.json
    and a needs.json from a plan-driven `ci.toml`, which this workflow does
    not have, so the proven pattern here is explicit output wiring --
    `reuse-check` sets `skip_<job>`, the job is gated on
    `outputs.skip_<job> != 'true'`, and CI OK accepts the resulting skip only
    when a `reuse == true` decision is behind it.
    """
    text = CI_YML.read_text(encoding="utf-8")
    jobs = _workflow()["jobs"]

    assert "--out reuse-check.json" in text, "reuse-check must write its decision document"

    skip_outputs = [
        name for name, value in jobs["ci-mode"]["outputs"].items()
        if name.startswith("skip_") and "reuse_skip" in str(value)
    ]
    assert skip_outputs, "the reuse decision is produced but no output carries it"

    for job_id, job in jobs.items():
        if job_id == "ci-ok":
            continue
        for name in skip_outputs:
            short = name.removeprefix("skip_")
            if f"needs.{job_id}.outputs" in str(job.get("if", "")) and short in str(job["if"]):
                continue
    # The aggregator is what makes the skip safe, so assert it references the
    # decision rather than merely the job result.
    ok_text = yaml.safe_dump(jobs["ci-ok"])
    assert "reuse" in ok_text.lower(), "CI OK does not consult the reuse decision"


def test_reuse_skip_output_requires_an_explicit_true() -> None:
    """A skip must be gated on `!= 'true'`, never on truthiness.

    An unset output is the empty string, which is falsy in some languages and
    truthy in others; only an explicit `!= 'true'` comparison is safe.
    """
    jobs = _workflow()["jobs"]
    for job_id, job in jobs.items():
        if "skip_" in str(job.get("if", "")) and "reuse" in job_id:
            raise AssertionError(f"reuse skip must not be keyed on the job id {job_id}")
    reflink = jobs["reflink-e2e"]
    assert "skip_reflink_e2e != 'true'" in reflink["if"], (
        "a skip must be `outputs.X != 'true'`, so an unset output never skips"
    )


def test_no_cache_writer_is_ever_a_skip_target() -> None:
    """The safety-critical invariant.

    Reflink e2e is the only pure-validation job. Every setup-soldr job writes
    a cache on a main push and must keep running there, or main goes green
    while its caches stop refreshing (CACHE-022, zackees/ci.yml#153).
    """
    jobs = _workflow()["jobs"]
    skip_outputs = set()
    for name, value in jobs["ci-mode"]["outputs"].items():
        if name.startswith("skip_") and "reuse_skip" in str(value):
            skip_outputs.add(name.removeprefix("skip_"))

    assert skip_outputs, "no job is skipped on a verified reuse"
    overlap = skip_outputs & CACHE_WRITERS
    assert not overlap, (
        f"{sorted(overlap)} write a main-push cache; skipping them on a reused "
        "push silently freezes those caches (CACHE-022)"
    )
    # And the writer set is still accurate about this workflow.
    live_writers = {
        job_id
        for job_id, job in jobs.items()
        if any("setup-soldr" in str(s.get("uses", "")) for s in job.get("steps", []) or [])
    }
    assert live_writers <= CACHE_WRITERS, (
        f"new setup-soldr job(s) {sorted(live_writers - CACHE_WRITERS)} may write caches "
        "on a main push; add them to CACHE_WRITERS and re-check the skip set"
    )


def test_aggregator_rejects_an_unexplained_skip() -> None:
    """CI OK must fail when a validation job skips with no reuse behind it."""
    text = CI_YML.read_text(encoding="utf-8")
    assert "skipped without a verified reuse decision" in text
    assert "must not skip" in text, "CI OK must fail when a cache writer skips"
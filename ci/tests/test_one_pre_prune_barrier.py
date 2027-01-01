"""One pre-prune barrier per SHA, and no runner held only to wait for it.

The barrier is the ``cache-pre-prune.yml`` run of the pushed SHA. Each writer
job asks for its result in its own ``wait-cache-pre-prune`` step, which alone
decides whether that job may save. The extra ``Cache pre-prune barrier`` jobs
that every workflow also called only delayed writers by up to 63 seconds and
took 4 small jobs per PR run and 7 or 8 per main push.
"""

from __future__ import annotations

from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github/workflows"
GATE = "./.github/actions/wait-cache-pre-prune"


def _jobs(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))["jobs"]


def test_no_workflow_starts_a_job_only_to_wait_for_the_pre_prune() -> None:
    assert not (WORKFLOWS / "wait-cache-pre-prune.yml").exists()
    for path in WORKFLOWS.glob("*.yml"):
        for name, job in _jobs(path.name).items():
            assert name != "cache-pre-prune", path.name
            assert "wait-cache-pre-prune" not in str(job.get("uses", "")), path.name


def test_dispatcher_probe_is_a_step_of_the_first_job() -> None:
    for workflow, job in (("ci.yml", "ci-mode"), ("auto-release.yml", "detect-bump")):
        jobs = _jobs(workflow)
        assert "pool-status" not in jobs, workflow
        assert "needs" not in jobs[job], workflow
        assert any(step.get("id") == "signal" for step in jobs[job]["steps"])
        assert jobs[job]["outputs"]["pool-unavailable"] == (
            "${{ steps.signal.outputs.pool-unavailable }}"
        )


def test_every_remote_cache_writer_still_gates_itself() -> None:
    """The protection: no save by a SHA before its prune has succeeded."""
    seen = 0
    for path in WORKFLOWS.glob("*.yml"):
        for name, job in _jobs(path.name).items():
            gated = False
            for step in job.get("steps", []):
                gated = gated or step.get("uses") == GATE
                policy = str((step.get("with") or {}).get("save-cache-remote", ""))
                if "ZCCACHE_CACHE_WRITES" in policy:
                    seen += 1
                    assert gated, f"{path.name}:{name}"
    assert seen >= 10

"""The writer barrier waits for jobs that can still save, not for older runs.

A job saves to the main cache only if ``wait-cache-pre-prune`` allowed it: its
SHA's pre-prune had succeeded and the SHA was still main's head. The barrier
used to wait for every unfinished older run, queued ones included, so a busy
main gave up after 15 minutes (run 53089357817) and saved nothing.

These tests run the workflow's own script against a fake API and clock.
"""

from __future__ import annotations

import json
import subprocess
import tempfile
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
NEW = "c" * 40
OLD = "a" * 40
MID = "b" * 40

HARNESS = r"""
const input = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
process.env.GITHUB_WORKSPACE = input.root;
let now = Date.parse("2027-01-01T01:00:00Z");
Date.now = () => now;
const start = now;
global.setTimeout = (done, ms) => { now += ms; done(); };
const live = (job) => job.until === undefined || now - start < job.until * 1000;
const rest = {
  repos: { getBranch: async () => ({ data: { commit: { sha: input.sha } } }) },
  actions: {
    listWorkflowRunsForRepo: async ({ status }) => input.runs.filter(
      (run) => run.status === status && input.jobs[run.id].some(live)),
    listWorkflowRuns: async () => ({ data: { workflow_runs: input.prunes } }),
    listJobsForWorkflowRun: async ({ run_id }) => input.jobs[run_id].map(
      (job) => (live(job) ? job : { ...job, status: "completed" })),
  },
};
const github = { rest, paginate: async (method, args) => method(args) };
const outputs = {};
const core = {
  setOutput: (name, value) => { outputs[name] = value; },
  info() {}, notice() {}, warning() {},
};
const context = { sha: input.sha, repo: { owner: "o", repo: "r" } };
const AsyncFunction = (async () => {}).constructor;
new AsyncFunction("github", "context", "core", "require", input.script)(
  github, context, core, require,
).then(
  () => ({ ready: outputs.ready }),
  (error) => ({ error: error.message }),
).then((result) => process.stdout.write(
  JSON.stringify({ ...result, seconds: (now - start) / 1000 })));
"""


def _script() -> str:
    workflow = yaml.safe_load(
        (ROOT / ".github/workflows/cache-pre-prune.yml").read_text(encoding="utf-8")
    )
    steps = workflow["jobs"]["wait-older-writers"]["steps"]
    return next(s for s in steps if s.get("id") == "writer-barrier")["with"]["script"]


def _at(minute: int) -> str:
    return f"2027-01-01T00:{minute:02d}:00Z"


def _prune(sha: str, pushed: int, done: int, conclusion: str = "success") -> dict:
    return {
        "head_sha": sha,
        "event": "push",
        "created_at": _at(pushed),
        "updated_at": _at(done),
        "status": "completed",
        "conclusion": conclusion,
        "run_attempt": 1,
    }


def _run(run_id: int, sha: str, status: str = "in_progress") -> dict:
    return {
        "id": run_id,
        "name": "CI",
        "head_sha": sha,
        "head_branch": "main",
        "event": "push",
        "status": status,
    }


def _job(job_id: int, started: int, status: str = "in_progress", **extra) -> dict:
    return {"id": job_id, "status": status, "started_at": _at(started), **extra}


def _barrier(prunes: list[dict], runs: list[dict], jobs: dict[int, list]) -> dict:
    payload = {
        "root": str(ROOT),
        "sha": NEW,
        "script": _script(),
        "prunes": prunes,
        "runs": runs,
        "jobs": jobs,
    }
    with tempfile.TemporaryFile("w+", encoding="utf-8") as out:
        subprocess.run(
            ["node", "-e", HARNESS],
            input=json.dumps(payload),
            check=True,
            stdout=out,
            text=True,
            encoding="utf-8",
        )
        out.seek(0)
        return json.loads(out.read())


# OLD is pushed at :00 and pruned by :05; NEW is pushed at :20.
PRUNES = [_prune(NEW, 20, 20), _prune(OLD, 0, 5)]


def test_two_writers_race_waits_only_for_the_one_that_can_still_save() -> None:
    result = _barrier(
        PRUNES,
        [_run(1, OLD)],
        {
            1: [
                # Allowed to write before :20, saves when it ends.
                _job(11, 10, until=300),
                # Still queued: its gate will see that main has moved.
                _job(12, 10, "queued"),
                # Started after NEW was pushed: refused by its gate.
                _job(13, 25),
            ]
        },
    )
    # 300 s for the writer, then the 120 s quiet window.
    assert result == {"ready": "true", "seconds": 420}


def test_a_writer_that_outlasts_the_bound_still_refuses_the_prune() -> None:
    result = _barrier(PRUNES, [_run(1, OLD)], {1: [_job(11, 10)]})
    assert "did not settle" in result["error"]


def test_runs_that_can_never_write_are_not_waited_for() -> None:
    """RED before the fix: run 53089357817 timed out on runs like these."""
    for conclusion, done in (
        ("cancelled", 5),
        ("failure", 5),
        # Succeeded only after NEW moved main, so every gate refused.
        ("success", 25),
    ):
        result = _barrier(
            [_prune(NEW, 20, 20), _prune(OLD, 0, done, conclusion)],
            [_run(1, OLD), _run(2, OLD, "queued")],
            {1: [_job(11, 10)], 2: [_job(21, 10, "queued")]},
        )
        assert result == {"ready": "true", "seconds": 120}, conclusion


def test_main_moved_at_the_next_push_not_at_this_one() -> None:
    # MID was pushed at :08, so OLD's job from :10 was never allowed to write.
    result = _barrier(
        [*PRUNES, _prune(MID, 8, 9, "cancelled")], [_run(1, OLD)], {1: [_job(11, 10)]}
    )
    assert result == {"ready": "true", "seconds": 120}


def test_an_unknown_or_rerun_prune_is_assumed_to_have_allowed_writes() -> None:
    rerun = {**_prune(OLD, 0, 30), "run_attempt": 2}
    for prunes in ([_prune(NEW, 20, 20)], [_prune(NEW, 20, 20), rerun]):
        result = _barrier(prunes, [_run(1, OLD)], {1: [_job(11, 10)]})
        assert "did not settle" in result["error"]

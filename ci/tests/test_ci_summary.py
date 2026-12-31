import pathlib
import unittest

import pytest
import yaml

from ci import ci_summary
from ci.ci_summary import EXEMPT_PREFIXES, BlockedJob, blocking_jobs


def job(name, conclusion):
    return {"name": name, "conclusion": conclusion}


@pytest.mark.parametrize(
    ("name", "completed", "label"),
    [
        ("Lint (soldr lint)", "2026-11-13T04:08:01Z", "68m"),
        ("Dylint library tests", "2026-11-13T03:28:01Z", "28m"),
    ],
)
def test_dylint_runtime_guard_blocks_a_green_job_before_timeout(
    monkeypatch, capsys, name, completed, label
):
    row = {
        **job(name, "success"),
        "started_at": "2026-11-13T03:00:00Z",
        "completed_at": completed,
    }
    monkeypatch.setattr(ci_summary, "fetch_jobs", lambda *args: [row])
    assert ci_summary.main([]) == 1
    output = capsys.readouterr().out
    assert name in output and "runtime" in output and label in output


@pytest.mark.parametrize("completed", ["2026-11-13T03:00:01Z", "2026-11-13T04:08:00Z"])
def test_dylint_runtime_guard_accepts_up_to_eighty_percent(completed):
    row = {
        **job("Lint (soldr lint)", "success"),
        "started_at": "2026-11-13T03:00:00Z",
        "completed_at": completed,
    }
    assert ci_summary.runtime_violations([row]) == []


@pytest.mark.parametrize(
    "field,value",
    [
        ("started_at", None),
        ("completed_at", "invalid"),
        ("completed_at", "2026-11-13T02:59:59Z"),
        ("started_at", "2026-11-13T03:00:00"),
    ],
)
def test_dylint_runtime_guard_rejects_missing_or_invalid_evidence(field, value):
    row = {
        **job("Lint (soldr lint)", "success"),
        "started_at": "2026-11-13T03:00:00Z",
        "completed_at": "2026-11-13T03:01:00Z",
        field: value,
    }
    assert ci_summary.runtime_violations([row])


def test_dylint_runtime_guard_ignores_skips_and_other_jobs():
    assert (
        ci_summary.runtime_violations(
            [
                job("Lint (soldr lint)", "skipped"),
                job("Dylint library tests", "skipped"),
                job("Integration (Linux)", "success"),
            ]
        )
        == []
    )


def test_dylint_runtime_guard_tracks_the_workflow_budget():
    wf = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
    jobs = yaml.safe_load(wf.read_text())["jobs"]
    dylint = {
        j["name"]: j
        for key, j in jobs.items()
        if key == "lint" or key.startswith("dylint")
    }
    assert set(dylint) == ci_summary.DYLINT_JOBS
    for name, j in dylint.items():
        budget = ci_summary.JOB_RUNTIME_BUDGET_MINUTES[name]
        assert j["timeout-minutes"] == budget.timeout_min
        assert budget.budget_min == budget.timeout_min * 80 // 100


class BlockingJobsTest(unittest.TestCase):
    def test_green_and_skipped_pass(self):
        jobs = [job("Dylint", "success"), job("Formatting", "skipped")]
        self.assertEqual(blocking_jobs(jobs), [])

    def test_each_blocking_conclusion_fails(self):
        name = "Reflink e2e / Reflink e2e (btrfs)"
        for c in (
            "failure",
            "cancelled",
            "timed_out",
            "startup_failure",
            "action_required",
        ):
            self.assertEqual(blocking_jobs([job(name, c)]), [BlockedJob(name, c)])

    def test_displaced_janitor_sweep_does_not_block(self):
        # A newer request for the repo-wide `cache-janitor` group cancels the
        # pending sweep and does the same work itself.
        self.assertEqual(blocking_jobs([job("Cache janitor", "cancelled")]), [])

    def test_unfinished_janitor_does_not_block(self):
        jobs = [
            {**job("Cache janitor", None), "status": status}
            for status in ("queued", "pending", "waiting", "in_progress")
        ]
        self.assertEqual(blocking_jobs(jobs), [])

    def test_displaced_janitor_exempts_nothing_else(self):
        jobs = [job("Cache janitor", "cancelled"), job("MSRV (1.100.1)", "cancelled")]
        self.assertEqual(
            blocking_jobs(jobs), [BlockedJob("MSRV (1.100.1)", "cancelled")]
        )
        for conclusion in (
            "failure",
            "timed_out",
            "startup_failure",
            "action_required",
        ):
            self.assertEqual(
                blocking_jobs([job("Cache janitor", conclusion)]),
                [BlockedJob("Cache janitor", conclusion)],
            )

    def test_exempt_and_in_progress_ignored(self):
        jobs = [
            job("CI summary", None),
            job("Cache janitor", "success"),
            job("Cancel superseded queue runs", "success"),
            job("MSRV (1.100.1)", None),
        ]
        self.assertEqual(blocking_jobs(jobs), [])


class SummaryNeedsEveryJobTest(unittest.TestCase):
    """The gate must wait for every job but the janitor, or it can pass early."""

    def test_needs_lists_every_gated_job(self):
        wf = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
        jobs = yaml.safe_load(wf.read_text())["jobs"]
        gated = {
            key
            for key, job in jobs.items()
            if key not in {"ci-summary", "cache-janitor"}
            and not job.get("name", "").startswith(EXEMPT_PREFIXES)
        }
        summary = jobs["ci-summary"]
        self.assertEqual(set(summary["needs"]), gated)
        self.assertEqual(summary["name"], "CI summary")
        # Survives upstream failure; skips only cancelled and closing-PR runs.
        self.assertEqual(
            summary["if"],
            "${{ !cancelled() && github.event.action != 'closed' }}",
        )


class JanitorOrderTest(unittest.TestCase):
    """The merge never waits for the repo-wide janitor group (#2489)."""

    def setUp(self):
        wf = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
        self.jobs = yaml.safe_load(wf.read_text())["jobs"]

    def test_janitor_runs_after_the_gate_and_every_other_job(self):
        # GEN-022: transitively after everything, so the gate cannot need it.
        seen, todo = set(), list(self.jobs["cache-janitor"]["needs"])
        while todo:
            key = todo.pop()
            if key in seen:
                continue
            seen.add(key)
            needs = self.jobs[key].get("needs", [])
            todo.extend([needs] if isinstance(needs, str) else needs)
        self.assertIn("ci-summary", self.jobs["cache-janitor"]["needs"])
        self.assertEqual(seen, set(self.jobs) - {"cache-janitor"})

    def test_cancelled_run_does_not_sweep(self):
        # A dead queue attempt must not hold the janitor group.
        self.assertEqual(
            self.jobs["cache-janitor"]["if"],
            "${{ always() && !cancelled() && fromJSON(needs.ci-mode.outputs.plan || '{}').run_cache_janitor }}",
        )


class WorkflowOwnershipTest(unittest.TestCase):
    def test_all_pr_checks_belong_to_ci(self):
        root = pathlib.Path(__file__).resolve().parents[2]
        workflows = root / ".github/workflows"
        ci = yaml.safe_load((workflows / "ci.yml").read_text())
        triggers = ci.get("on", ci.get(True))
        self.assertIn("pull_request", triggers)
        self.assertIn("merge_group", triggers)
        self.assertNotIn("paths-ignore", triggers["pull_request"])
        called = {j.get("uses") for j in ci["jobs"].values()}
        for path in workflows.glob("*.yml"):
            if path.name == "ci.yml":
                continue
            workflow = yaml.safe_load(path.read_text())
            events = workflow.get("on", workflow.get(True, {}))
            self.assertNotIn("pull_request", events, path.name)
            if path.name in {"ci-linux.yml", "python-tests.yml"}:
                self.assertIn("workflow_call", events, path.name)
                self.assertIn(f"./.github/workflows/{path.name}", called)

    def test_maintenance_failures_also_block(self):
        self.assertEqual(
            blocking_jobs([job("Cache janitor", "failure")]),
            [BlockedJob("Cache janitor", "failure")],
        )


class SummaryRunnerTest(unittest.TestCase):
    """The required check runs for seconds; it must not queue for a Dell."""

    def setUp(self):
        wf = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"
        self.jobs = yaml.safe_load(wf.read_text())["jobs"]
        self.summary = self.jobs["ci-summary"]

    def test_runs_on_the_small_runners_with_the_same_guards_as_other_quick_jobs(self):
        # Fork guard and hosted fallback included, byte for byte.
        self.assertEqual(
            self.summary["runs-on"], self.jobs["cancel-superseded"]["runs-on"]
        )
        self.assertIn("vars.FORGE_QUICK_LABELS != ''", self.summary["runs-on"])
        self.assertIn(
            "head.repo.full_name == github.repository", self.summary["runs-on"]
        )
        self.assertNotIn("FORGE_POOL", self.summary["runs-on"])

    def test_stays_inside_the_small_runner_limits(self):
        # forge-ci/ci.yml RUN-004: <= 5 minutes and pre-seeded actions only.
        self.assertLessEqual(self.summary["timeout-minutes"], 5)
        uses = [step["uses"] for step in self.summary["steps"] if "uses" in step]
        self.assertEqual(uses, [self.jobs["cancel-superseded"]["steps"][0]["uses"]])


if __name__ == "__main__":
    unittest.main()

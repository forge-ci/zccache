import pathlib
import unittest
from unittest import mock

import yaml

from ci.main_red_notify import (
    MAIN_REF,
    SELF_PREFIX,
    Action,
    GateJob,
    classify,
    counts_as_main_run,
    decide,
    has_cancelled_gate,
    run,
)

GATED = [
    "ci-macos",
    "ci-windows",
    "integration",
    "wrapper-e2e",
    "fs-matrix",
    "coverage",
    "perf-guard",
    "broker-stress",
    "test-action",
    "bench-action",
]


SIMPLE_GATE = "${{ !cancelled() && github.ref == 'refs/heads/main' }}"
PLANNED_GATE = (
    "${{ always() && !cancelled() && "
    "fromJSON(needs.plan.outputs.plan || '{}').run_main_red_notify }}"
)


def job(name, conclusion):
    return {"name": name, "conclusion": conclusion}


class ClassifyTest(unittest.TestCase):
    def test_code_ops_and_self(self):
        jobs = [
            job("macos / Test", "failure"),
            job("Observe macOS runner queue", "failure"),
            job("Cache pre-prune", "timed_out"),
            job("x86", "cancelled"),
            job(SELF_PREFIX, None),
            job("x86", "success"),
            job("arm", "skipped"),
        ]
        failures = classify(jobs)
        code, ops = failures.code, failures.ops
        self.assertEqual(code, ["macos / Test (failure)"])
        self.assertEqual(len(ops), 2)


class DecideTest(unittest.TestCase):
    def test_matrix(self):
        self.assertEqual(decide(["a"], [], False), Action.OPEN)
        self.assertEqual(decide(["a"], [], True), Action.COMMENT)
        self.assertEqual(decide([], [], True), Action.CLOSE)
        self.assertEqual(decide([], [], False), Action.NONE)
        # ops-only failure neither opens nor closes a code-gate issue
        self.assertEqual(decide([], ["o"], True), Action.NONE)
        self.assertEqual(decide([], ["o"], False), Action.NONE)

    def test_non_main_and_dispatch_are_ignored(self):
        base = {"GITHUB_REPOSITORY": "o/r"}
        self.assertEqual(
            run({**base, "GITHUB_REF": "refs/heads/x", "GITHUB_EVENT_NAME": "push"}),
            Action.NONE,
        )
        self.assertEqual(
            run(
                {
                    **base,
                    "GITHUB_REF": "refs/heads/main",
                    "GITHUB_EVENT_NAME": "workflow_dispatch",
                }
            ),
            Action.NONE,
        )


class RunMatrixTest(unittest.TestCase):
    """Event, ref and result combinations through the real entry point."""

    def outcome(self, event, ref, conclusions, issue_open):
        """Return (reported action, mutating API calls) for one run."""
        jobs = [job(f"gate {i}", c) for i, c in enumerate(conclusions)]
        env = {
            "GITHUB_REPOSITORY": "o/r",
            "GITHUB_RUN_ID": "1",
            "GITHUB_REF": ref,
            "GITHUB_EVENT_NAME": event,
        }
        with (
            mock.patch("ci.main_red_notify.fetch_jobs", return_value=jobs),
            mock.patch(
                "ci.main_red_notify.find_open_issue",
                return_value=7 if issue_open else None,
            ),
            mock.patch("ci.main_red_notify._api") as api,
        ):
            return run(env), [call.args[0] for call in api.call_args_list]

    def test_only_push_and_schedule_on_main_count(self):
        events = {
            "push": True,
            "schedule": True,
            "workflow_dispatch": False,
            "pull_request": False,
            "pull_request_target": False,
            "merge_group": False,
            "workflow_run": False,
            "": False,
        }
        refs = {
            MAIN_REF: True,
            "refs/heads/feature": False,
            "refs/pull/7/merge": False,
            "refs/tags/v1": False,
            "": False,
        }
        for event, event_counts in events.items():
            for ref, ref_counts in refs.items():
                with self.subTest(event=event, ref=ref):
                    counts = event_counts and ref_counts
                    self.assertEqual(counts_as_main_run(event, ref), counts)
                    action, calls = self.outcome(event, ref, ["failure"], False)
                    self.assertEqual(calls, ["POST"] if counts else [])
                    self.assertEqual(action is Action.OPEN, counts)

    def test_results_on_main(self):
        cases = [
            (["failure", "success"], False, Action.OPEN, ["POST"]),
            (["timed_out"], True, Action.COMMENT, ["POST"]),
            (["success", "skipped"], True, Action.CLOSE, ["POST", "PATCH"]),
            (["success"], False, Action.NONE, []),
            (["cancelled", "success"], False, Action.NONE, []),
            # A half-cancelled run is no proof that main is green again.
            (["cancelled", "success"], True, Action.NONE, []),
            # Fail-fast cancels the siblings of a real failure.
            (["failure", "cancelled"], False, Action.OPEN, ["POST"]),
        ]
        for event in ("push", "schedule"):
            for conclusions, issue_open, action, calls in cases:
                with self.subTest(event=event, jobs=conclusions, open=issue_open):
                    self.assertEqual(
                        self.outcome(event, MAIN_REF, conclusions, issue_open),
                        (action, calls),
                    )

    def test_cancelled_ops_job_does_not_block_a_green_close(self):
        self.assertFalse(
            has_cancelled_gate(
                [GateJob(name="Cache pre-prune", conclusion="cancelled")]
            )
        )
        self.assertFalse(
            has_cancelled_gate([GateJob(name=SELF_PREFIX, conclusion="cancelled")])
        )
        self.assertTrue(
            has_cancelled_gate([GateJob(name="x86", conclusion="cancelled")])
        )


class WiringTest(unittest.TestCase):
    """Every push-only gate ends with the notifier, which waits for every job."""

    def test_each_gate_wires_notifier(self):
        root = pathlib.Path(__file__).resolve().parents[2] / ".github/workflows"
        for wf in GATED:
            jobs = yaml.safe_load((root / f"{wf}.yml").read_text())["jobs"]
            n = jobs.get("main-red-notify")
            self.assertIsNotNone(n, wf)
            self.assertEqual(n["name"], SELF_PREFIX, wf)
            self.assertEqual(set(n["needs"]), set(jobs) - {"main-red-notify"}, wf)
            self.assertIn(n["if"], (SIMPLE_GATE, PLANNED_GATE), wf)
            self.assertEqual(
                n["permissions"],
                {"actions": "read", "contents": "read", "issues": "write"},
                wf,
            )
            # The simple gate relies on the script for the event decision.
            commands = [step.get("run", "") for step in n["steps"]]
            self.assertTrue(any("ci.main_red_notify" in c for c in commands), wf)

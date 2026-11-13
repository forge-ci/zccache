"""Pure API-snapshot diagnosis for the read-only cache-write barrier (#1925).

The action owns polling/retries and the unchanged deadline. This module never
waits or writes caches. A terminal snapshot refuses permission immediately;
an operator can rerun pre-prune and then rerun producers to obtain permission.
"""

import json
import sys


PRODUCER_JOB = "Forecast cache transition and prune before producers"


def _current_runs(expected_sha: str, runs: list[dict]) -> list[dict]:
    """Ignore other SHAs/events/branches and superseded workflow runs."""
    current = {}
    for run in sorted(runs, key=lambda r: (
        r.get("created_at", ""), r.get("id", 0), r.get("run_attempt", 1),
    )):
        if (run.get("head_sha") == expected_sha and run.get("event") == "push"
                and run.get("head_branch") == "main"):
            key = run.get("workflow_id") or run.get("path") or run.get("name") or run["id"]
            current[key] = run
    return list(current.values())


def _decision(action: str, state: str, detail: str) -> dict[str, str]:
    return {"action": action, "state": state, "reason": f"PRE_PRUNE_{state.upper()}: {detail}"}


def classify(
    expected_sha: str, pre_prune_runs: list[dict], main_push_runs: list[dict],
    producer_workflow: dict | None = None,
) -> dict[str, str]:
    """Classify complete, exact-SHA GitHub workflow-run JSON observations.

    pre_prune_runs comes from the producer-specific endpoint; completed success
    runs include the jobs for that exact run attempt. main_push_runs is only
    diagnostic context: peers do not trigger this independently pushed producer.
    Absence alone is uncertain (dispatch/visibility can lag), so it waits.
    Refusal means restore-only, preserving the action's non-failing contract.
    """
    pre_prunes = _current_runs(expected_sha, pre_prune_runs)
    if pre_prunes:
        run = max(pre_prunes, key=lambda r: (r.get("created_at", ""), r["id"]))
        label = f"exact-SHA pre-prune run {run['id']}"
        if run.get("status") != "completed":
            return _decision("wait", "pre_prune_running", f"{label} is {run.get('status')}")
        conclusion = run.get("conclusion") or "unknown"
        if conclusion == "success":
            jobs = [job for job in run.get("jobs", []) if job.get("name") == PRODUCER_JOB]
            if not jobs:
                return _decision("refuse", "producer_evidence_missing", f"{label} completed without the expected job in its complete listing; pruning cannot be verified")
            if all(job.get("conclusion") == "skipped" for job in jobs):
                return _decision("refuse", "upstream_completed_without_pre_prune", f"{label} completed but its pre-prune job was skipped; no producer remains in this chain")
            if any(job.get("status") != "completed" for job in jobs):
                return _decision("wait", "pre_prune_running", f"{label} completed but its job metadata is still nonterminal")
            if all(job.get("conclusion") == "success" for job in jobs):
                return _decision("allow", "pre_prune_success", f"{label} and its pre-prune job succeeded")
            return _decision("refuse", "pre_prune_job_failed", f"{label} has non-success pre-prune jobs: {jobs}")
        return _decision("refuse", f"pre_prune_{conclusion}", f"{label} concluded {conclusion}")

    workflow_state = (producer_workflow or {}).get("state", "unknown")
    if workflow_state.startswith("disabled"):
        return _decision("refuse", "upstream_skipped", f"producer workflow is {workflow_state}; no exact-SHA pre-prune can be dispatched while disabled")
    peers = _current_runs(expected_sha, main_push_runs)
    detail = ", ".join(f"{r.get('name', r['id'])} ({r['id']}): {r.get('conclusion') or r.get('status')}" for r in peers)
    return _decision("wait", "no_run", f"no exact-SHA pre-prune run exists; producer workflow is {workflow_state}; dispatch may still become visible. Main-push peers (not upstream): {detail or 'none visible'}")


def main() -> None:
    """Read mocked/recorded API JSON on stdin; emit one decision as JSON."""
    snapshot = json.load(sys.stdin)
    print(json.dumps(classify(
        snapshot["expected_sha"], snapshot["pre_prune_runs"], snapshot["main_push_runs"],
        snapshot.get("producer_workflow"),
    )))


if __name__ == "__main__":
    main()

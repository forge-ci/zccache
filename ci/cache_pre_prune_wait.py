"""Pure API-snapshot diagnosis for the read-only cache-write barrier (#1925).

The action owns polling/retries and the unchanged deadline. This module never
waits or writes caches. A terminal snapshot refuses permission immediately;
an operator can rerun pre-prune and then rerun producers to obtain permission.
"""

import json
import sys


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


def classify(expected_sha: str, pre_prune_runs: list[dict], upstream_runs: list[dict]) -> dict[str, str]:
    """Classify complete, exact-SHA GitHub workflow-run JSON observations.

    upstream_runs is the main-push chain, excluding the calling workflow.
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
            return _decision("allow", "pre_prune_success", f"{label} succeeded")
        return _decision("refuse", f"pre_prune_{conclusion}", f"{label} concluded {conclusion}")

    chain = _current_runs(expected_sha, upstream_runs)
    active = [run for run in chain if run.get("status") != "completed"]
    if active:
        detail = ", ".join(f"{r.get('name', r['id'])} ({r['id']}): {r.get('status')}" for r in active)
        return _decision("wait", "upstream_running", f"no exact-SHA pre-prune visible; main-push chain still active: {detail}")
    if not chain:
        return _decision("wait", "no_run", "no exact-SHA pre-prune or main-push chain run exists yet; dispatch may still become visible")
    conclusions = {run.get("conclusion") for run in chain}
    state = "upstream_completed_without_pre_prune"
    for conclusion in ("failure", "timed_out", "cancelled", "skipped"):
        if conclusion in conclusions:
            state = f"upstream_{conclusion}"
            break
    detail = ", ".join(f"{r.get('name', r['id'])} ({r['id']}): {r.get('conclusion')}" for r in chain)
    return _decision("refuse", state, f"main-push chain settled without an exact-SHA pre-prune: {detail}; rerun pre-prune before producers")


def main() -> None:
    """Read mocked/recorded API JSON on stdin; emit one decision as JSON."""
    snapshot = json.load(sys.stdin)
    print(json.dumps(classify(snapshot["expected_sha"], snapshot["pre_prune_runs"], snapshot["upstream_runs"])))


if __name__ == "__main__":
    main()

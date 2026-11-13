"""#1925: stop waiting when the exact-SHA producer cannot arrive."""

import json
import os
import subprocess
from pathlib import Path

import pytest
import yaml

from ci.cache_pre_prune_wait import PRODUCER_JOB, classify


SHA = "a" * 40


def run(status="completed", conclusion="success", **extra):
    return {
        "id": 42, "event": "push", "head_branch": "main", "head_sha": SHA,
        "status": status, "conclusion": conclusion, "run_attempt": 1,
        "created_at": "2026-10-05T20:39:48Z",
        "jobs": [{"name": PRODUCER_JOB, "status": "completed", "conclusion": "success"}], **extra,
    }


def test_concluded_main_chain_without_pre_prune_fails_fast():
    result = classify(SHA, [run(jobs=[{"name": PRODUCER_JOB, "status": "completed", "conclusion": "skipped"}])], [])
    assert result["action"] == "refuse"
    assert result["state"] == "upstream_completed_without_pre_prune"


def test_still_running_producer_chain_keeps_waiting():
    result = classify(SHA, [run("in_progress", None)], [])
    assert result["action"] == "wait"
    assert result["state"] == "pre_prune_running"


def test_successful_pre_prune_passes():
    assert classify(SHA, [run()], [])["action"] == "allow"


@pytest.mark.parametrize("conclusion", ["failure", "cancelled", "skipped", "timed_out"])
def test_terminal_producer_and_chain_refuse_immediately(conclusion):
    assert classify(SHA, [run(conclusion=conclusion)], [])["state"] == f"pre_prune_{conclusion}"
    assert classify(SHA, [], [run(conclusion=conclusion)])["action"] == "wait"


def test_absence_is_not_proof_of_a_dead_chain():
    result = classify(SHA, [], [])
    assert result["action"] == "wait"
    assert result["state"] == "no_run"


@pytest.mark.parametrize("extra", [
    {"head_sha": "b" * 40}, {"event": "pull_request"}, {"head_branch": "other"},
])
def test_other_sha_event_or_branch_cannot_grant_permission_or_prove_failure(extra):
    assert classify(SHA, [run(**extra)], [run(**extra)])["state"] == "no_run"


def test_in_progress_rerun_overrides_previous_failure():
    stale = run(conclusion="failure", workflow_id=1)
    rerun = run("in_progress", None, workflow_id=1, run_attempt=2)
    assert classify(SHA, [stale, rerun], [])["action"] == "wait"
    assert classify(SHA, [], [stale, rerun])["state"] == "no_run"


def test_disabled_producer_is_terminal_only_when_no_run_exists():
    workflow = {"state": "disabled_manually"}
    assert classify(SHA, [], [], workflow)["state"] == "upstream_skipped"
    assert classify(SHA, [run("queued", None)], [], workflow)["action"] == "wait"


def test_simultaneous_peer_waiters_and_completed_peers_are_not_upstream():
    peers = [run("in_progress", None, id=10, name="CI"), run("queued", None, id=11, name="Linux")]
    assert classify(SHA, [], peers, {"state": "active"})["state"] == "no_run"
    assert classify(SHA, [], [run(name="CI")], {"state": "active"})["state"] == "no_run"


def test_missing_producer_job_refuses_without_claiming_it_was_skipped():
    assert classify(SHA, [run(jobs=[])], [])["state"] == "producer_evidence_missing"


def test_newer_run_beats_an_older_run_with_many_attempts():
    old = run(run_attempt=8, workflow_id=1)
    new = run("queued", None, id=43, workflow_id=1, created_at="2026-10-05T21:00:00Z")
    assert classify(SHA, [old, new], [])["action"] == "wait"


@pytest.mark.parametrize("producer,chain,expected", [
    ([run(jobs=[{"name": PRODUCER_JOB, "status": "completed", "conclusion": "skipped"}])], [], "false"),
    ([run()], [], "true"),
    ([run(conclusion="skipped")], [], "false"),
])
def test_action_uses_python_decision_without_sleeping_on_terminal_snapshots(producer, chain, expected):
    """Run the actual composite script and Python CLI with recorded API JSON."""
    root = Path(__file__).resolve().parents[2]
    action = yaml.safe_load((root / ".github/actions/wait-cache-pre-prune/action.yml").read_text())
    script = next(s["with"]["script"] for s in action["runs"]["steps"] if "script" in s.get("with", {}))
    harness = r"""
const {spawnSync} = require('node:child_process');
const fs = require('node:fs');
const input = JSON.parse(fs.readFileSync(0, 'utf8'));
const context = {sha: input.sha, repo: {owner: 'test', repo: 'repo'}, runId: 99};
const core = {info() {}, warning: console.log, exportVariable: (key, value) => console.log(`${key}=${value}`)};
const exec = {getExecOutput: async (cmd, args, options) => {
  const result = spawnSync(cmd, args, {input: options.input, encoding: 'utf8'});
  if (result.status !== 0) throw new Error(result.stderr);
  return {stdout: result.stdout};
}};
const github = {rest: {
  repos: {getBranch: async () => ({data: {commit: {sha: input.sha}}})},
  actions: {
    listWorkflowRuns: async () => ({data: {workflow_runs: input.producer}}),
    getWorkflow: async () => ({data: {state: 'active'}}),
    listWorkflowRunsForRepo() {}, listJobsForWorkflowRunAttempt() {},
  },
}, paginate: async (method, options) => {
  if (method === github.rest.actions.listJobsForWorkflowRunAttempt) {
    if (options.attempt_number !== 1) throw new Error('wrong attempt');
    return input.producer.find(run => run.id === options.run_id).jobs;
  }
  return input.chain;
}};
global.setTimeout = () => {throw new Error('unexpected sleep on terminal snapshot')};
const AsyncFunction = Object.getPrototypeOf(async function(){}).constructor;
new AsyncFunction('context', 'core', 'exec', 'github', input.script)(context, core, exec, github)
  .catch(error => {console.error(error); process.exitCode = 1});
"""
    result = subprocess.run(
        ["node", "-e", harness], input=json.dumps({"sha": SHA, "script": script, "producer": producer, "chain": chain}),
        env={**os.environ, "GITHUB_WORKSPACE": str(root)}, capture_output=True, text=True, check=True, timeout=60,
    )
    assert f"ZCCACHE_CACHE_WRITES={expected}" in result.stdout
    assert "unexpected sleep" not in result.stdout
    assert ("PRE_PRUNE_" in result.stdout) == (expected == "false")

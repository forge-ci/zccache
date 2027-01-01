"""#2457: waits on forge-quick must end inside the lane's 120 s budget."""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

import yaml

from ci import typed_env

ROOT = Path(__file__).resolve().parents[2]
SHA = "a" * 40
# Leaves 30 s of the 120 s lane budget for job start and teardown.
WORST_CASE_SECONDS = 90


def _job(workflow: str, job: str) -> dict:
    text = (ROOT / ".github/workflows" / workflow).read_text(encoding="utf-8")
    return yaml.safe_load(text)["jobs"][job]


def _stub(bin_dir: Path, name: str, body: str) -> None:
    path = bin_dir / name
    path.write_text(f"#!/usr/bin/env bash\n{body}\n", encoding="utf-8")
    path.chmod(0o755)


def _run(tmp_path: Path, step: dict, stubs: dict[str, str], env: dict[str, str]):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    for name, body in stubs.items():
        _stub(bin_dir, name, body)
    log, output = tmp_path / "log", tmp_path / "output"
    log.touch()
    output.touch()
    # Only PATH is inherited: a BASH_ENV or exported function could shadow a
    # stub and reach the real `gh`.
    path = typed_env.snapshot()["PATH"]
    step_env = {k: v for k, v in step.get("env", {}).items() if "${{" not in str(v)}
    result = subprocess.run(
        ["bash", "-eo", "pipefail", "-c", step["run"]],
        env=typed_env.child_env(
            base={
                "PATH": f"{bin_dir}{os.pathsep}{path}",
                "LOG": str(log),
                "GITHUB_OUTPUT": str(output),
                "REPO": "forge-ci/zccache",
                **step_env,
                **env,
            }
        ),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
    )
    outputs = dict(line.split("=", 1) for line in output.read_text().splitlines())
    return result, log.read_text().splitlines(), outputs


def _assert_hanging_api_is_bounded(tmp_path: Path, step: dict) -> None:
    """Every API call hangs until its `timeout` fires; add up the waiting."""
    stubs = {
        "gh": 'echo unbounded-gh >> "$LOG"; exit 1',
        "sleep": 'echo "wait $1" >> "$LOG"',
        # timeout -k <kill> <seconds> <command...>
        "timeout": '[ "$1" = -k ] || exit 2; echo "wait $(($2 + $3))" >> "$LOG"; exit 124',
    }
    result, log, _ = _run(tmp_path, step, stubs, {"SHA": SHA})
    assert result.returncode == 0, result.stderr
    assert "unbounded-gh" not in log
    total = sum(int(line.split()[1]) for line in log)
    assert 0 < total <= WORST_CASE_SECONDS, log


def test_pre_prune_hint_is_bounded_when_the_api_hangs(tmp_path: Path) -> None:
    job = _job("wait-cache-pre-prune.yml", "wait")
    _assert_hanging_api_is_bounded(tmp_path, job["steps"][0])


def _barrier_step() -> dict:
    steps = _job("cache-cleanup.yml", "wait-for-main-settled")["steps"]
    return next(step for step in steps if step.get("id") == "producer-barrier")


def test_cleanup_barrier_is_bounded_when_the_api_hangs(tmp_path: Path) -> None:
    _assert_hanging_api_is_bounded(tmp_path, _barrier_step())


def test_cleanup_barrier_is_bounded_when_every_call_is_slow(tmp_path: Path) -> None:
    """Each call succeeds just before its timeout and main never settles."""
    active = "p\\tCI\\tin_progress\\tnone\\t0"
    stubs = {
        "gh": f'case "$2" in */branches/main) echo {SHA};; *) printf "{active}\\n";; esac',
        "sleep": 'echo "wait $1" >> "$LOG"',
        "timeout": 'echo "wait $(($2 + $3))" >> "$LOG"; shift 3; exec "$@"',
    }
    result, log, outputs = _run(tmp_path, _barrier_step(), stubs, {})
    assert result.returncode == 0, result.stderr
    assert outputs == {"ready": "false"}
    assert sum(int(line.split()[1]) for line in log) <= WORST_CASE_SECONDS, log


def test_cleanup_barrier_starts_no_node_action_on_the_quick_runner() -> None:
    """A node step put the job over the lane's 256 MiB budget."""
    job = _job("cache-cleanup.yml", "wait-for-main-settled")
    assert not any("uses" in step for step in job["steps"])
    assert job["timeout-minutes"] <= 2


def _barrier(tmp_path: Path, rows: list[tuple[str, str, str, int]]):
    """Run the barrier against runs given as (path, name, status, age)."""
    table = "".join(f"{p}\t{n}\t{s}\tsuccess\t{age}\n" for p, n, s, age in rows)
    (tmp_path / "runs").write_text(table, encoding="utf-8")
    stubs = {
        "gh": (
            f'case "$2" in */branches/main) echo {SHA};; '
            f'*head_sha={SHA}*) cat "{tmp_path}/runs";; *) exit 1;; esac'
        ),
        "sleep": ":",
    }
    result, _, outputs = _run(tmp_path, _barrier_step(), stubs, {})
    assert result.returncode == 0, result.stderr
    return outputs


PRE_PRUNE = (
    ".github/workflows/cache-pre-prune.yml",
    "Cache Pre-Prune",
    "completed",
    600,
)
CI = (".github/workflows/ci.yml", "CI", "completed", 600)


def test_cleanup_barrier_releases_a_settled_main(tmp_path: Path) -> None:
    assert _barrier(tmp_path, [PRE_PRUNE, CI]) == {
        "ready": "true",
        "expected-main-sha": SHA,
    }


def test_cleanup_barrier_ignores_active_non_producers(tmp_path: Path) -> None:
    other = (".github/workflows/x.yml", "Unrelated", "in_progress", 0)
    assert _barrier(tmp_path, [PRE_PRUNE, CI, other])["ready"] == "true"


def test_cleanup_barrier_holds_for_an_active_producer(tmp_path: Path) -> None:
    active = (".github/workflows/auto-release.yml", "Auto-Release", "in_progress", 600)
    assert _barrier(tmp_path, [PRE_PRUNE, CI, active]) == {"ready": "false"}


def test_cleanup_barrier_holds_without_a_completed_pre_prune(tmp_path: Path) -> None:
    assert _barrier(tmp_path, [CI]) == {"ready": "false"}


def test_cleanup_barrier_holds_inside_the_quiet_window(tmp_path: Path) -> None:
    fresh = (".github/workflows/ci.yml", "CI", "completed", 5)
    assert _barrier(tmp_path, [PRE_PRUNE, fresh]) == {"ready": "false"}


def test_cleanup_barrier_producers_match_the_planner() -> None:
    script = (
        "process.stdout.write(require(process.argv[1])"
        ".MAIN_CACHE_WRITER_WORKFLOW_NAMES.join('\\n'))"
    )
    planner = subprocess.run(
        ["node", "-e", script, str(ROOT / "ci/cache_cleanup_plan.js")],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).stdout
    assert _barrier_step()["env"]["PRODUCERS"].split("\n") == [*planner.split("\n"), ""]

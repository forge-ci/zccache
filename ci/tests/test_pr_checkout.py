"""Exercise the quick runner checkout against real, disconnected Git histories."""

import os
import shutil
import subprocess
from pathlib import Path

import pytest
import yaml

from ci import typed_env

WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml"


def _checkout():
    job = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["ci-mode"]
    return next(s for s in job["steps"] if s.get("id") == "pr-history")


def test_optimized_checkout_is_public_and_same_repo_only():
    step = _checkout()
    assert step["if"].split(" && ") == [
        "github.event_name == 'pull_request'",
        "github.event.repository.private == false",
        "github.event.pull_request.head.repo.full_name == github.repository",
    ]
    assert step["env"]["HEAD_SHA"] == "${{ github.event.pull_request.head.sha }}"
    assert step["env"]["BASE_SHA"] == "${{ github.event.pull_request.base.sha }}"
    assert "github.token" not in str(step)
    mode = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["ci-mode"]
    actions = [
        s for s in mode["steps"] if s.get("uses", "").startswith("actions/checkout@")
    ]
    assert len(actions) == 2
    assert all(s["if"] == "steps.pr-history.outcome == 'skipped'" for s in actions)


@pytest.mark.skipif(
    os.name == "nt" or not shutil.which("bash"), reason="Linux quick job"
)
@pytest.mark.parametrize("diverged", [False, True])
def test_pr_history_retains_real_merge_base(tmp_path: Path, diverged: bool):
    source = tmp_path / "origin"
    source.mkdir()

    def git(*args: str, cwd: Path = source):
        subprocess.run(["git", *args], cwd=cwd, check=True, timeout=15)

    def tip(branch: str) -> str:
        return (source / ".git/refs/heads" / branch).read_text().strip()

    git("init", "-q")
    git("config", "user.name", "probe")
    git("config", "user.email", "probe@example.org")
    git("config", "uploadpack.allowFilter", "true")
    for folder in [
        ".github/scripts",
        ".github/workflows",
        "ci_lint",
        "ci_lint/tests",
        "crates",
    ]:
        path = source / folder
        path.mkdir(parents=True, exist_ok=True)
        (path / "probe").write_text("ok")
    git("add", ".")
    git("commit", "-qm", "root")
    # Build the history in one process, keeping the fixture cheap in CI.
    history = []
    for branch, first, count in [("common", 1, 14), ("head", 15, 1), ("base", 16, 15)]:
        parent = "HEAD^0" if first == 1 else ":14"
        for mark in range(first, first + count):
            history.append(
                (
                    f"commit refs/heads/{branch}\nmark :{mark}\n"
                    "committer probe <probe@example.org> 1000000000 +0000\n"
                    f"data 1\n{branch[0]}\nfrom {parent}\n\n"
                )
            )
            parent = f":{mark}"
    subprocess.run(
        ["git", "fast-import", "--quiet"],
        input="".join(history).encode(),
        cwd=source,
        timeout=10,
        check=True,
    )
    common = tip("common")
    head = tip("head")
    base = tip("base") if diverged else common

    root = tmp_path / "work"
    root.mkdir()
    env = typed_env.child_env()
    env.update(
        HEAD_SHA=head,
        BASE_SHA=base,
        REPO_URL=source.as_uri(),
        VERIFIER_URL=source.as_uri(),
        VERIFIER_SHA=common,
        RUNNER_TEMP=str(tmp_path),
    )
    subprocess.run(
        ["bash", "-euo", "pipefail", "-c", _checkout()["run"]],
        cwd=root,
        env=typed_env.child_env(env),
        timeout=30,
        check=True,
    )
    assert (root / ".git/HEAD").read_text().strip() == head
    assert (root / ".git/shallow").exists() == (not diverged)
    git("merge-base", "--is-ancestor", common, head, cwd=root)
    git("merge-base", "--is-ancestor", common, base, cwd=root)
    assert (root / ".github/scripts/probe").exists()
    assert not (root / "crates").exists()
    verifier = tmp_path / "ci-lint"
    assert (verifier / ".git/HEAD").read_text().strip() == common
    assert (verifier / "ci_lint/probe").exists()
    assert not (verifier / "ci_lint/tests").exists()
    if not diverged:
        # A successful head fetch must never hide a failed verifier fetch.
        bad = tmp_path / "missing-pin"
        bad.mkdir()
        env.update(RUNNER_TEMP=str(bad), VERIFIER_SHA="f" * 40)
        result = subprocess.run(
            ["bash", "-euo", "pipefail", "-c", _checkout()["run"]],
            cwd=bad,
            env=typed_env.child_env(env),
            timeout=30,
            check=False,
        )
        assert result.returncode != 0

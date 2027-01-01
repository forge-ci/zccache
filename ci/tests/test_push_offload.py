"""Unit and subprocess tests for `./push` Dell remote-gate offload (gh-runner#484)."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import os
import shutil
import stat
import subprocess
import sys
from pathlib import Path
from types import ModuleType

import pytest

from ci import typed_env as _env
from ci.env_keys import EnvKey

ROOT = Path(__file__).resolve().parents[2]
PUSH_SCRIPT = ROOT / "push"


def _load_push() -> ModuleType:
    loader = importlib.machinery.SourceFileLoader(
        "zccache_push_script", str(PUSH_SCRIPT)
    )
    spec = importlib.util.spec_from_loader("zccache_push_script", loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def _make_remote_gate(root: Path) -> Path:
    script = root / "scripts" / "remote-gate.py"
    script.parent.mkdir(parents=True, exist_ok=True)
    script.write_text("#!/usr/bin/env python3\n", encoding="utf-8")
    return script


def test_remote_offload_success_hands_off_to_prooft_push(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    def fake_run(cmd: list[str]) -> int:
        ran.append(cmd)
        return 0

    def fake_exec(cmd: list[str]) -> int:
        execed.append(cmd)
        return 0

    code = push.main(
        ["--no-pr", "--base", "main"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )

    assert code == 0
    assert ran == [
        [
            "uv",
            "run",
            "--no-project",
            "python",
            str(remote_gate),
            "auto",
            str(repo_root),
            "--prooft",
        ]
    ]
    assert execed == [
        ["uvx", "--from", push.PROOFT, "prooft", "--push", "--no-pr", "--base", "main"]
    ]
    assert capsys.readouterr().err == ""
    client = repo_root / ".cache" / "attest-client-ns"
    client.write_text("1", encoding="ascii")
    (client.parent / "attest-forge-ns").write_text("20", encoding="ascii")
    assert push.prefer_client(repo_root, {})
    assert not push.prefer_client(repo_root, {"SOLDR_REMOTE_GATE_HOST": "pinned"})
    client.write_text("21", encoding="ascii")
    assert not push.prefer_client(repo_root, {})
    client.write_text("unknown", encoding="ascii")
    assert not push.prefer_client(repo_root, {})


def test_remote_offload_exit_75_falls_back_to_local_prooft_push(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    def fake_run(cmd: list[str]) -> int:
        ran.append(cmd)
        return 75

    def fake_exec(cmd: list[str]) -> int:
        execed.append(cmd)
        return 0

    code = push.main(
        ["--remote", "upstream"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )

    assert code == 0
    assert len(ran) == 1
    assert execed == [
        ["uvx", "--from", push.PROOFT, "prooft", "--push", "--remote", "upstream"]
    ]
    assert (
        "Dells unavailable or draining; falling back to local ./push"
        in capsys.readouterr().err
    )


@pytest.mark.parametrize("remote_rc", [1, 2])
def test_remote_offload_failure_propagates_without_local_fallback(
    tmp_path: Path, capsys: pytest.CaptureFixture[str], remote_rc: int
) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    def fake_run(cmd: list[str]) -> int:
        ran.append(cmd)
        return remote_rc

    def fake_exec(cmd: list[str]) -> int:
        execed.append(cmd)
        return 0

    code = push.main(
        [],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=fake_run,
        exec_prooft=fake_exec,
    )

    assert code == remote_rc
    assert len(ran) == 1
    assert execed == []
    err = capsys.readouterr().err
    assert f"remote gate failed (exit {remote_rc}); nothing was pushed" in err
    assert "./push --local" in err


def test_local_flag_bypasses_remote_and_is_stripped(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        ["--local", "--no-pr", "--base", "main"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [
        ["uvx", "--from", push.PROOFT, "prooft", "--push", "--no-pr", "--base", "main"]
    ]


@pytest.mark.parametrize(
    "env",
    [
        {"SOLDR_PUSH_LOCAL": "1"},
        {"SOLDR_REMOTE_GATE": "1"},
    ],
)
def test_env_guards_bypass_remote_offload(tmp_path: Path, env: dict[str, str]) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        ["--no-pr"],
        env=_env.child_env(env),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [["uvx", "--from", push.PROOFT, "prooft", "--push", "--no-pr"]]


@pytest.mark.parametrize(
    "argv",
    [
        ["--dry-run"],
        ["--no-pr", "--dry-run"],
        ["-h"],
        ["--help"],
    ],
)
def test_help_and_dry_run_bypass_remote_offload(
    tmp_path: Path, argv: list[str]
) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        argv,
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [["uvx", "--from", push.PROOFT, "prooft", "--push", *argv]]


def test_missing_remote_gate_bypasses_remote_offload(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()

    ran: list[list[str]] = []
    execed: list[list[str]] = []

    code = push.main(
        ["--no-pr"],
        env=_env.child_env({}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda cmd: (execed.append(cmd), 0)[1],
    )

    assert code == 0
    assert ran == []
    assert execed == [["uvx", "--from", push.PROOFT, "prooft", "--push", "--no-pr"]]


def test_find_remote_gate_prefers_gh_runner_root_over_sibling(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    sibling_gate = _make_remote_gate(tmp_path / "gh-runner")
    custom_root = tmp_path / "custom-gh-runner"
    custom_gate = _make_remote_gate(custom_root)

    assert push.find_remote_gate(repo_root, {}) == sibling_gate
    assert (
        push.find_remote_gate(repo_root, {"GH_RUNNER_ROOT": str(custom_root)})
        == custom_gate
    )


def test_remote_gate_host_env_override(tmp_path: Path) -> None:
    push = _load_push()
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")

    ran: list[list[str]] = []
    code = push.main(
        [],
        env=_env.child_env({}, values={EnvKey.SOLDR_REMOTE_GATE_HOST: "dell-jw22zc3"}),
        repo_root=repo_root,
        run_cmd=lambda cmd: (ran.append(cmd), 0)[1],
        exec_prooft=lambda _cmd: 0,
    )

    assert code == 0
    assert ran == [
        [
            "uv",
            "run",
            "--no-project",
            "python",
            str(remote_gate),
            "dell-jw22zc3",
            str(repo_root),
            "--prooft",
        ]
    ]


def _write_fake_tool(path: Path, name: str) -> None:
    path.write_text(
        (
            f"#!{sys.executable}\n"
            "import json, os, sys\n"
            'with open(os.environ["FAKE_LOG"], "a", encoding="utf-8") as fh:\n'
            f'    fh.write(json.dumps({{"tool": {name!r}, "argv": sys.argv[1:]}}) + "\\n")\n'
            f'sys.exit(int(os.environ.get("FAKE_{name.upper()}_RC", "0")))\n'
        ),
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def test_subprocess_push_exec_contract(tmp_path: Path) -> None:
    repo_root = tmp_path / "zccache"
    repo_root.mkdir()
    push_copy = repo_root / "push"
    shutil.copy2(PUSH_SCRIPT, push_copy)
    remote_gate = _make_remote_gate(tmp_path / "gh-runner")

    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    _write_fake_tool(fake_bin / "uv", "uv")
    _write_fake_tool(fake_bin / "uvx", "uvx")

    def run_push(
        argv: list[str], extra_env: dict[str, str]
    ) -> tuple[subprocess.CompletedProcess[str], list[dict[str, object]]]:
        log_file = tmp_path / f"log-{len(list(tmp_path.glob('log-*')))}.jsonl"
        env = {
            "PATH": f"{fake_bin}{os.pathsep}{_env.get(EnvKey.PATH, '')}",
            "FAKE_LOG": str(log_file),
            **extra_env,
        }
        proc = subprocess.run(
            [sys.executable, str(push_copy), *argv],
            cwd=repo_root,
            env=_env.child_env(env),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        events = (
            [
                json.loads(line)
                for line in log_file.read_text(encoding="utf-8").splitlines()
            ]
            if log_file.is_file()
            else []
        )
        return proc, events

    # Exit 0 from remote-gate: runs remote-gate then hands off to prooft --push.
    proc, events = run_push(["--no-pr"], {"FAKE_UV_RC": "0"})
    assert proc.returncode == 0
    assert proc.stderr == ""
    assert [e["tool"] for e in events] == ["uv", "uvx"]
    assert events[0]["argv"] == [
        "run",
        "--no-project",
        "python",
        str(remote_gate),
        "auto",
        str(repo_root),
        "--prooft",
    ]
    argv1 = events[1]["argv"]
    assert isinstance(argv1, list)
    assert argv1[-3:] == ["prooft", "--push", "--no-pr"]

    # Exit 75: prints fallback notice and runs local prooft --push.
    proc, events = run_push(["--no-pr"], {"FAKE_UV_RC": "75"})
    assert proc.returncode == 0
    assert "Dells unavailable or draining; falling back to local ./push" in proc.stderr
    assert [e["tool"] for e in events] == ["uv", "uvx"]

    # Exit 1: propagates failure immediately without calling uvx/prooft.
    proc, events = run_push([], {"FAKE_UV_RC": "1", "SOLDR_REMOTE_GATE_HOST": "auto"})
    assert proc.returncode == 1
    assert [e["tool"] for e in events] == ["uv"]

    # --local strips flag and skips remote-gate.
    proc, events = run_push(["--local", "--no-pr"], {"FAKE_UV_RC": "1"})
    assert proc.returncode == 0
    assert [e["tool"] for e in events] == ["uvx"]
    argv0 = events[0]["argv"]
    assert isinstance(argv0, list)
    assert argv0[-3:] == ["prooft", "--push", "--no-pr"]

    # SOLDR_REMOTE_GATE=1 recursion guard skips remote-gate.
    proc, events = run_push([], {"SOLDR_REMOTE_GATE": "1", "FAKE_UV_RC": "1"})
    assert proc.returncode == 0
    assert [e["tool"] for e in events] == ["uvx"]


def test_soldr_is_paired_detects_registration_or_credential(tmp_path: Path) -> None:
    push = _load_push()
    soldr_home = tmp_path / "soldr-home"
    soldr_home.mkdir()
    assert not push.soldr_is_paired({"SOLDR_HOME": str(soldr_home)})

    reg = soldr_home / "forge-ci-registration"
    reg.write_text("{}", encoding="utf-8")
    assert push.soldr_is_paired({"SOLDR_HOME": str(soldr_home)})
    reg.unlink()

    cred = soldr_home / "forge-ci" / "credential.json"
    cred.parent.mkdir(parents=True)
    cred.write_text("{}", encoding="utf-8")
    assert push.soldr_is_paired({"SOLDR_HOME": str(soldr_home)})


def _git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(cwd), *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    ).stdout.strip()


def _gh_runner_with_parked_branch(tmp_path: Path) -> tuple[Path, str]:
    """A gh-runner clone parked on an old agent branch while `origin/main` carries
    a newer remote-gate.py (the 2026-12-18 stale storage-policy regression,
    forge-ci/soldr#5197). Returns the clone and the fresh `origin/main` SHA."""
    upstream = tmp_path / "upstream"
    upstream.mkdir()
    _git(upstream, "init", "-q", "-b", "main")
    _git(upstream, "config", "user.email", "t@example.com")
    _git(upstream, "config", "user.name", "t")
    _git(upstream, "config", "commit.gpgsign", "false")
    gate = upstream / "scripts" / "remote-gate.py"
    gate.parent.mkdir()
    gate.write_text("# stale policy\n", encoding="utf-8")
    _git(upstream, "add", "-A")
    _git(upstream, "commit", "-q", "-m", "stale")
    clone = tmp_path / "gh-runner"
    _git(tmp_path, "clone", "-q", str(upstream), str(clone))
    _git(clone, "checkout", "-q", "-b", "parked-agent-branch")
    gate.write_text("# fresh policy\n", encoding="utf-8")
    _git(upstream, "commit", "-q", "-am", "fresh")
    return clone, _git(upstream, "rev-parse", "HEAD")


def test_fresh_remote_gate_runs_origin_main_not_parked_worktree(
    tmp_path: Path,
) -> None:
    push = _load_push()
    clone, fresh_sha = _gh_runner_with_parked_branch(tmp_path)
    worktree_gate = clone / "scripts" / "remote-gate.py"
    env = {"XDG_CACHE_HOME": str(tmp_path / "cache")}

    gate = push.fresh_remote_gate(worktree_gate, env)

    cache = tmp_path / "cache" / "soldr-push" / "gh-runner"
    assert gate == cache / fresh_sha / "scripts" / "remote-gate.py"
    assert gate.read_text(encoding="utf-8") == "# fresh policy\n"
    assert worktree_gate.read_text(encoding="utf-8") == "# stale policy\n"
    assert push.fresh_remote_gate(worktree_gate, env) == gate


def test_fresh_remote_gate_worktree_opt_out_and_non_git_copy(tmp_path: Path) -> None:
    push = _load_push()
    clone, _ = _gh_runner_with_parked_branch(tmp_path)
    worktree_gate = clone / "scripts" / "remote-gate.py"
    cache = str(tmp_path / "cache")
    env = {"XDG_CACHE_HOME": cache, "SOLDR_REMOTE_GATE_REF": "worktree"}
    assert push.fresh_remote_gate(worktree_gate, env) == worktree_gate

    plain = _make_remote_gate(tmp_path / "plain-copy")
    assert push.fresh_remote_gate(plain, {"XDG_CACHE_HOME": cache}) == plain


def test_fresh_remote_gate_unresolvable_ref_warns_and_uses_worktree(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    push = _load_push()
    clone, _ = _gh_runner_with_parked_branch(tmp_path)
    worktree_gate = clone / "scripts" / "remote-gate.py"
    env = {
        "XDG_CACHE_HOME": str(tmp_path / "cache"),
        "SOLDR_REMOTE_GATE_REF": "no-such-ref",
    }

    assert push.fresh_remote_gate(worktree_gate, env) == worktree_gate
    assert "cannot resolve no-such-ref" in capsys.readouterr().err


def test_attested_head_uses_local_prooft_verification(tmp_path: Path) -> None:
    push = _load_push()
    _git(tmp_path, "init", "-q")
    _git(tmp_path, "config", "user.name", "Test")
    _git(tmp_path, "config", "user.email", "test@example.com")
    _git(tmp_path, "commit", "--allow-empty", "-qm", "test\n\nCi-Attestation: {}")
    # Presence is only a routing hint. Prooft still verifies every gate.
    assert push.prefer_client(tmp_path, {})
    assert not push.prefer_client(tmp_path, {"SOLDR_REMOTE_GATE_HOST": "explicit"})
    _git(tmp_path, "commit", "--allow-empty", "-qm", "new change")
    assert not push.prefer_client(tmp_path, {})

"""./push delegates to the prooft runner and attests via `soldr lint` + `py-static`
(ci.yml GATE-014/017/019/020, forge-ci/soldr#4531, forge-ci/ci.yml#594/#622)."""

from __future__ import annotations

import importlib.util
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[2]


def _push_gate():
    spec = importlib.util.spec_from_file_location(
        "zccache_push_gate", ROOT / "ci" / "push_gate.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    sys.path.insert(0, str(ROOT / "ci"))
    spec.loader.exec_module(module)
    return module


def test_push_execs_prooft_from_one_pin() -> None:
    assert os.access(ROOT / "push", os.X_OK)
    text = (ROOT / "push").read_text(encoding="utf-8")
    pins = re.findall(r"git\+https://github\.com/forge-ci/prooft@[0-9a-f]{40}", text)
    assert len(pins) == 1
    assert '"prooft", "--push", *forwarded' in text


def test_push_runs_no_tests_and_no_bypass() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    for flag in ("--test", "--no-lint", "--no-proof", "--no-attest"):
        assert flag not in text, flag


def test_lint_lane_runs_only_soldr_lint_not_ci_lint_local_gate() -> None:
    gate = _push_gate()
    assert gate.lint_argv() == [
        "soldr",
        "lint",
        "rust",
        "--check",
        "--lib",
        "--bins",
        "--cross-dylint",
    ]
    source = (ROOT / "ci" / "push_gate.py").read_text(encoding="utf-8")
    assert "local-gate" not in source or "Local-Gate:" in source
    assert "ci-lint" not in source or "ci-lint local-gate" in source.split('"""', 2)[1]
    text = (ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    assert "ci/push_gate.py]" in text
    assert "  lint:\n    stage: lint" in text
    policy = yaml.safe_load(text)
    assert list(policy["lanes"]) == ["lint", "py-static"]
    assert {spec["lane"] for spec in policy["gates"].values()} == {"lint", "py-static"}


def test_lint_env_strips_soldr_porcelain_for_paired_routing() -> None:
    gate = _push_gate()
    env = gate.LintEnv.from_environ(
        {"SOLDR_PORCELAIN": "1", "SOLDR_REMOTE_BUILD": "1", "PATH": "/bin"}
    ).as_dict()
    assert "SOLDR_PORCELAIN" not in env
    assert env["SOLDR_REMOTE_BUILD"] == "1"
    assert env["PATH"] == "/bin"


def test_strip_ci_attestations_drops_stale_records_and_keeps_body() -> None:
    gate = _push_gate()
    stale = 'Ci-Attestation: {"gate":"rust/all/fmt","lane":"lint"}'
    message = f"subject\n\nLocal-Gate: v1 tree=abc\n{stale}\n"
    trimmed = gate.strip_ci_attestations(message)
    assert stale not in trimmed
    assert "Local-Gate: v1 tree=abc" in trimmed
    assert trimmed.startswith("subject\n")


def test_push_gate_stamps_tree_bound_local_gate_trailer_in_temp_repo(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    gate = _push_gate()
    repo = tmp_path / "repo"
    repo.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
    subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=repo, check=True)
    (repo / "README.md").write_text("hello\n", encoding="utf-8")
    subprocess.run(["git", "add", "README.md"], cwd=repo, check=True)
    subprocess.run(
        [
            "git",
            "commit",
            "-q",
            "-m",
            'initial\n\nCi-Attestation: {"gate":"rust/all/fmt","lane":"lint"}',
        ],
        cwd=repo,
        check=True,
    )
    tree = subprocess.check_output(
        ["git", "rev-parse", "HEAD^{tree}"], cwd=repo, text=True
    ).strip()

    ran: list[tuple[list[str], dict[str, str]]] = []
    real_run = subprocess.run

    def fake_run(argv, *args, **kwargs):
        if argv and argv[0] == "soldr":
            ran.append((list(argv), dict(kwargs.get("env") or {})))
            return subprocess.CompletedProcess(argv, 0)
        return real_run(argv, *args, **kwargs)

    monkeypatch.setenv("SOLDR_PORCELAIN", "1")
    monkeypatch.setattr(gate.subprocess, "run", fake_run)
    assert gate.main(cwd=repo) == 0
    assert len(ran) == 1
    assert ran[0][0] == gate.lint_argv()
    assert "SOLDR_PORCELAIN" not in ran[0][1]

    msg = subprocess.check_output(["git", "log", "-1", "--format=%B"], cwd=repo, text=True)
    assert "Ci-Attestation:" not in msg
    trailer = subprocess.check_output(
        ["git", "show", "-s", "--format=%(trailers:key=Local-Gate,valueonly)", "HEAD"],
        cwd=repo,
        text=True,
    ).strip()
    assert trailer.startswith(f"v1 tree={tree} ")
    assert "lanes=lint:run" in trailer


def test_no_test_lane_is_attested() -> None:
    text = (ROOT / "local-gate.toml").read_text(encoding="utf-8")
    assert "py-tests" not in text
    assert "python/all/test" not in (ROOT / "ci-attestations.yml").read_text(
        encoding="utf-8"
    )

"""./push delegates to the prooft runner and attests via `soldr lint` + `py-static`
(ci.yml GATE-014/017/019/020, forge-ci/soldr#4531, forge-ci/ci.yml#594/#622)."""

from __future__ import annotations

import os
import re
import subprocess
import tomllib
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[2]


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


def test_all_attestation_entrypoints_use_soldr_directly() -> None:
    policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text(encoding="utf-8"))
    gate = tomllib.loads((ROOT / "local-gate.toml").read_text(encoding="utf-8"))["gate"]
    assert gate["run"] == ["soldr", "lint", "--check"]
    for lane, config in policy["lanes"].items():
        if lane == "lint":
            assert config["run"] == ["bash", "./lint", "--attest"]
            wrapper = (ROOT / "lint").read_text(encoding="utf-8").split("fi", 1)[1]
            assert "soldr lint --check" in wrapper
            assert "python" not in wrapper
        else:
            assert config["run"] == ["env", *gate["lanes"][lane]["run"], "--check"]
            assert config["run"][:2] != ["soldr", "lint"]  # Prooft partial report


def test_no_test_lane_is_attested() -> None:
    text = (ROOT / "local-gate.toml").read_text(encoding="utf-8")
    assert "py-tests" not in text
    assert "python/all/test" not in (ROOT / "ci-attestations.yml").read_text(
        encoding="utf-8"
    )


@pytest.mark.skipif(os.name == "nt", reason="Forge uses Linux workers")
def test_push_gate_stamps_tree_bound_local_gate_trailer_in_temp_repo(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = tmp_path / "repo"
    repo.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=repo, check=True)
    subprocess.run(
        ["git", "config", "user.email", "test@example.com"], cwd=repo, check=True
    )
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
        ["git", "rev-parse", "HEAD^{tree}"],
        cwd=repo,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).strip()

    tool = tmp_path / "soldr"
    tool.write_text(
        '#!/bin/sh\n[ "$*" = "lint --check" ] && [ -z "$ZCCACHE_LINT_SKIP_EXTRA" ]\n',
        encoding="utf-8",
    )
    tool.chmod(0o755)
    monkeypatch.setenv("PATH", str(tmp_path), prepend=os.pathsep)
    monkeypatch.setenv("SOLDR_REMOTE_GATE", "1")
    monkeypatch.setenv("ZCCACHE_LINT_SKIP_EXTRA", "1")
    subprocess.run(["bash", str(ROOT / "lint"), "--attest"], cwd=repo, check=True)
    msg = subprocess.check_output(
        ["git", "log", "-1", "--format=%B"],
        cwd=repo,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert "Ci-Attestation:" not in msg
    trailer = subprocess.check_output(
        ["git", "show", "-s", "--format=%(trailers:key=Local-Gate,valueonly)", "HEAD"],
        cwd=repo,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).strip()
    assert trailer.startswith(f"v1 tree={tree} ")
    assert "lanes=lint:run" in trailer

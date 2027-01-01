"""GEN-035 wiring (#2565): undeclared `ZCCACHE_*` keys fail `soldr lint`.

The planted-key tests run the exact command `soldr lint --check` runs, so they
need `uvx` and the pinned forge-ci/ci.yml revision.
"""

from __future__ import annotations

import shutil
import subprocess
import tomllib
from dataclasses import dataclass
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = """on: push
jobs:
  build:
    runs-on: ubuntu-24.04
    env:
      {key}: "1"
    steps:
      - run: 'true'
"""


def _command() -> list[str]:
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    extras = manifest["workspace"]["metadata"]["soldr"]["lint"]["extra"]
    commands = [extra for extra in extras if "env-registry" in extra]
    assert len(commands) == 1, commands
    return commands[0]


def test_soldr_lint_runs_the_env_registry_at_the_pinned_linter() -> None:
    contract = tomllib.loads((ROOT / "ci.toml").read_text(encoding="utf-8"))
    pin = contract["linter"].rpartition("@")[2]
    command = _command()
    assert f"git+https://github.com/forge-ci/ci.yml@{pin}" in command
    # No mode or repository override: ci.toml decides both.
    assert command[-2:] == ["ci-lint", "env-registry"]
    env = contract["env"]
    assert env["mode"] == "enforce"
    assert env["prefixes"] == ["ZCCACHE_"]
    for path in (env["registry"], *env["rust-registry"]):
        assert (ROOT / path).is_file(), path


@dataclass(frozen=True)
class LintRun:
    returncode: int
    output: str


def _run_on_workflow(tmp_path: Path, key: str) -> LintRun:
    """Run the lint command on a repository whose only code is one workflow."""
    for name in ("ci.toml", "docs/env.json"):
        target = tmp_path / name
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / name, target)
    workflow = tmp_path / ".github/workflows/planted.yml"
    workflow.parent.mkdir(parents=True)
    workflow.write_text(WORKFLOW.format(key=key), encoding="utf-8")
    log = tmp_path / "lint.log"
    with log.open("wb") as out:
        proc = subprocess.run(
            _command(),
            cwd=tmp_path,
            stdin=subprocess.DEVNULL,
            stdout=out,
            stderr=subprocess.STDOUT,
            timeout=300,
            check=False,
        )
    return LintRun(proc.returncode, log.read_text(encoding="utf-8", errors="replace"))


@pytest.mark.skipif(shutil.which("uvx") is None, reason="needs uvx")
@pytest.mark.parametrize(
    ("key", "declared"),
    [("ZCCACHE_CACHE_DIR", True), ("ZCCACHE_CACHE_DRI", False)],
)
def test_an_undeclared_workflow_key_fails(
    tmp_path: Path, key: str, declared: bool
) -> None:
    result = _run_on_workflow(tmp_path, key)
    output = result.output
    assert "ci-lint env-registry (enforce):" in output, output
    assert result.returncode == (0 if declared else 1), output
    planted = f"env key `{key}` has an owned prefix but is not declared"
    assert (planted in output) is not declared, output

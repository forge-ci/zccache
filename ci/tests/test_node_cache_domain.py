"""Lint jobs use the current forge node-cache path (soldr#4649 port).

``ci/node_cache_domain.py`` is a documented copy of soldr's
``.github/scripts/node_cache_domain.py``; these tests exercise the copy and
the ci.yml wiring that zccache's Lint and Dylint jobs rely on.
"""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location(
    "node_cache_domain", ROOT / "ci" / "node_cache_domain.py"
)
assert _spec is not None and _spec.loader is not None
ncd = importlib.util.module_from_spec(_spec)
sys.modules["node_cache_domain"] = ncd
_spec.loader.exec_module(ncd)

TARGET = "x86_64-unknown-linux-gnu"


def _slot_env(tmp_path: Path) -> dict[str, str]:
    env = {"FORGE_NODE_CACHE": "1", "GITHUB_ENV": str(tmp_path / "github_env")}
    for name in ncd.RUNNER_CACHE_DIRS:
        path = tmp_path / "mounts" / name
        path.mkdir(parents=True)
        env[name] = str(path)
    return env


def test_copy_names_its_source() -> None:
    head = (ROOT / "ci" / "node_cache_domain.py").read_text(encoding="utf-8")[:400]
    assert (
        "DOCUMENTED COPY of forge-ci/soldr .github/scripts/node_cache_domain.py" in head
    )


def test_acquire_select_release_uses_persistent_slot(tmp_path: Path) -> None:
    env = _slot_env(tmp_path)
    temp = tmp_path / "runner-temp"
    workspace = tmp_path / "ws"
    workspace.mkdir()
    slot = ncd.acquire(env, TARGET, temp, workspace)
    assert (
        slot
        == (tmp_path / "mounts" / "ZCCACHE_CACHE_DIR").resolve()
        / "soldr-host-ci"
        / TARGET
    )
    ncd.select(env, TARGET, temp)
    written = Path(env["GITHUB_ENV"]).read_text(encoding="utf-8")
    assert "FORGE_NODE_CACHE_HELD=1" in written
    assert f"SOLDR_CACHE_DIR={slot / 'host-ci'}" in written
    assert ncd.attach_dylint(temp, workspace)
    assert (workspace / "target" / "dylint" / "libraries").is_symlink()
    ncd.release(temp, success=True)
    assert (slot / ncd.WARM).is_file()
    assert not (temp / ncd.STATE_FILE).exists()


def test_without_node_cache_falls_back_to_actions_cache(tmp_path: Path) -> None:
    env = {"GITHUB_ENV": str(tmp_path / "github_env")}
    assert ncd.acquire(env, TARGET, tmp_path / "t", tmp_path) is None


def _steps(job: str) -> list[dict]:
    wf = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    return wf["jobs"][job]["steps"]


def _index(steps: list[dict], needle: str) -> int:
    for i, step in enumerate(steps):
        if needle in str(step.get("run", "")) or needle in str(step.get("uses", "")):
            return i
    raise AssertionError(f"no step with {needle!r}")


def test_lint_jobs_wire_node_cache_around_setup_soldr() -> None:
    for job in ("lint", "dylint-libraries"):
        steps = _steps(job)
        acquire = _index(steps, "node_cache_domain.py acquire")
        setup = _index(steps, "forge-ci/setup-soldr")
        select = _index(steps, "node_cache_domain.py select")
        attach = _index(steps, "node_cache_domain.py attach-dylint")
        release = _index(steps, "node_cache_domain.py release")
        assert acquire < setup < select < attach < release, job
        assert release == len(steps) - 1, job
        assert steps[release]["if"] == "always()", job
        assert steps[setup]["with"]["cache"] is True, job

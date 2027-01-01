"""The wrapper smoke test must be able to clean its own target directory (#2442)."""

from __future__ import annotations

import os
import shutil
import stat
import subprocess
from pathlib import Path

import pytest
import yaml

from ci import typed_env as _env
from ci.env_keys import EnvKey

ROOT = Path(__file__).resolve().parents[2]
TAG = "Signature: 8a477f597d28d172789f06886806bc55"

# Cargo refuses `clean --target-dir` on a directory it cannot recognise as its
# own. Stand in for exactly that refusal.
FAKE_SOLDR = """#!/bin/sh
if [ -d target ] && ! head -n1 target/CACHEDIR.TAG 2>/dev/null | grep -q '^{tag}'; then
  echo 'error: cannot clean target: missing or invalid CACHEDIR.TAG file' >&2
  exit 101
fi
"""


@pytest.mark.skipif(os.name == "nt", reason="runs the step with a POSIX fake soldr")
@pytest.mark.parametrize("target_exists", [True, False])
def test_clean_step_accepts_a_restored_target_without_a_cache_tag(
    tmp_path: Path, target_exists: bool
) -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github/workflows/wrapper-e2e.yml").read_text(encoding="utf-8")
    )
    step = next(
        step
        for step in workflow["jobs"]["wrapper-e2e"]["steps"]
        if step.get("name") == "clean zccache release package"
    )
    # The script is POSIX, and Windows runners default to PowerShell.
    assert step.get("shell") == "bash"

    fake = tmp_path / "bin" / "soldr"
    fake.parent.mkdir()
    fake.write_text(FAKE_SOLDR.format(tag=TAG), encoding="utf-8")
    fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
    if target_exists:
        # What a restored cache leaves behind: build output, no CACHEDIR.TAG.
        (tmp_path / "target" / "release").mkdir(parents=True)
    path = f"{fake.parent}{os.pathsep}{_env.require(EnvKey.PATH)}"
    bash = shutil.which("bash")
    assert bash is not None

    result = subprocess.run(
        [bash, "-eo", "pipefail", "-c", step["run"]],
        cwd=tmp_path,
        env=_env.child_env(values={EnvKey.PATH: path}),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
    )

    assert result.returncode == 0, result.stderr
    assert (tmp_path / "target").exists() == target_exists

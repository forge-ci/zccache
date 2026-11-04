"""Execute the real release preflight against a controlled GitHub API boundary."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github/workflows/auto-release.yml"
BASH = shutil.which("bash") if os.name != "nt" else None
pytestmark = pytest.mark.skipif(BASH is None, reason="preflight runs on Linux bash")


def _script() -> str:
    lines = WORKFLOW.read_text().splitlines()
    step = next(
        i
        for i, s in enumerate(lines)
        if s.strip() == "- name: Resolve release version and existing release"
    )
    start = next(i for i in range(step, len(lines)) if lines[i].strip() == "run: |")
    body: list[str] = []
    for line in lines[start + 1 :]:
        if line.strip() and not line.startswith("          "):
            break
        body.append(line)
    return (
        textwrap.dedent("\n".join(body))
        .replace("${{ github.ref_type }}", "branch")
        .replace("${{ github.event_name }}", "workflow_dispatch")
    )


def _run(
    tmp_path: Path, mode: str, *, cli: bool = False
) -> tuple[subprocess.CompletedProcess[str], str, list[dict]]:
    stub = tmp_path / "bin"
    stub.mkdir()
    (stub / "python").symlink_to(sys.executable)
    gh = stub / "gh"
    gh.write_text(
        "#!"
        + sys.executable
        + "\n"
        + r"""
import json, os, sys
from pathlib import Path
with Path(os.environ["CALLS"]).open("a") as f:
    f.write(json.dumps({"args":sys.argv[1:], "color":os.getenv("FORCE_COLOR"), "tty":os.getenv("GH_FORCE_TTY")})+"\n")
mode = os.environ["API_MODE"]
if mode in {"malformed", "malformed-success"}:
    print("not an HTTP response")
    sys.exit(0 if mode == "malformed-success" else 1)
if mode == "transport":
    print("network unavailable", file=sys.stderr)
    sys.exit(1)
status = 404
published = ""
if mode == "draft" or (mode == "published-v" and "/tags/v" in " ".join(sys.argv)):
    status = 200
    published = "2026-11-04T00:00:00Z" if mode == "published-v" else ""
elif mode.startswith("error-"):
    status = int(mode.split("-")[1])
if "--include" in sys.argv:
    print(f"HTTP/2.0 {status} Result\nContent-Type: application/json\n")
body = published if "--jq" in sys.argv and status == 200 else json.dumps({"published_at":published, "status":str(status)})
if os.getenv("FORCE_COLOR") == "1":
    body = "\x1b[1;37m" + body + "\x1b[0m"
print(body)
sys.exit(0 if status == 200 else 1)
"""
    )
    gh.chmod(0o755)
    output = tmp_path / "outputs"
    calls = tmp_path / "calls"
    env = dict(os.environ)
    env.pop("BASH_ENV", None)
    env.pop("ENV", None)
    env.update(
        PATH=str(stub) + os.pathsep + env["PATH"],
        PYTHONPATH=str(ROOT),
        GITHUB_REPOSITORY="forge-ci/zccache",
        GITHUB_SHA="a" * 40,
        GITHUB_OUTPUT=str(output),
        RAW_TAG="",
        API_MODE=mode,
        CALLS=str(calls),
        FORCE_COLOR="1",
        CLICOLOR_FORCE="1",
        GH_FORCE_TTY="80",
    )
    command = (
        [
            sys.executable,
            "-m",
            "ci.release_workflow",
            "github-release-published-at",
            "--repo",
            "forge-ci/zccache",
            "--tag",
            "v1.15.15",
        ]
        if cli
        else [BASH, "-e", "-o", "pipefail", "-c", _script()]
    )
    result = subprocess.run(
        command, cwd=ROOT, env=env, capture_output=True, text=True, timeout=20
    )
    return (
        result,
        output.read_text() if output.exists() else "",
        [json.loads(s) for s in calls.read_text().splitlines()],
    )


def test_missing_release_under_forced_color(tmp_path: Path) -> None:
    result, output, calls = _run(tmp_path, "absent")
    assert result.returncode == 0, result.stderr
    assert "github_release_exists=false" in output
    assert "checkout_ref=" + "a" * 40 in output
    assert len(calls) == 2
    assert all(c["color"] == "0" and c["tty"] is None for c in calls)


@pytest.mark.parametrize("mode,exists", [("draft", False), ("published-v", True)])
def test_existing_release_state(tmp_path: Path, mode: str, exists: bool) -> None:
    result, output, _ = _run(tmp_path, mode)
    assert result.returncode == 0, result.stderr
    assert f"github_release_exists={str(exists).lower()}" in output


@pytest.mark.parametrize(
    "mode",
    [
        "error-401",
        "error-403",
        "error-429",
        "error-500",
        "error-503",
        "transport",
        "malformed",
        "malformed-success",
    ],
)
def test_lookup_failure_does_not_become_absent(tmp_path: Path, mode: str) -> None:
    result, output, _ = _run(tmp_path, mode)
    assert result.returncode != 0
    assert "github_release_exists=" not in output


@pytest.mark.parametrize(
    "mode,expected",
    [("absent", ""), ("draft", ""), ("published-v", "2026-11-04T00:00:00Z")],
)
def test_machine_command_emits_only_timestamp(
    tmp_path: Path, mode: str, expected: str
) -> None:
    result, _, _ = _run(tmp_path, mode, cli=True)
    assert result.returncode == 0, result.stderr
    assert result.stdout == expected


def test_machine_lookup_is_bounded_and_keeps_parent_color(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from ci import release_workflow

    monkeypatch.setenv("FORCE_COLOR", "1")
    monkeypatch.setenv("CLICOLOR_FORCE", "1")
    monkeypatch.setenv("GH_FORCE_TTY", "80")

    def timeout(command: list[str], **kwargs: object) -> None:
        assert kwargs["timeout"] == 30
        env = kwargs["env"]
        assert isinstance(env, dict)
        assert env["FORCE_COLOR"] == "0"
        assert env["CLICOLOR_FORCE"] == "0"
        assert env["NO_COLOR"] == "1"
        assert "GH_FORCE_TTY" not in env
        raise subprocess.TimeoutExpired(command, 30)

    monkeypatch.setattr(release_workflow.subprocess, "run", timeout)
    with pytest.raises(subprocess.TimeoutExpired):
        release_workflow.github_release_published_at("forge-ci/zccache", "1.15.15")
    assert os.environ["FORCE_COLOR"] == "1"
    assert os.environ["CLICOLOR_FORCE"] == "1"
    assert os.environ["GH_FORCE_TTY"] == "80"

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

import pytest

from ci import sccache_owned_server_probe as probe


def test_stop_child_tolerates_exit_between_poll_and_terminate() -> None:
    class ExitedChild:
        def poll(self):
            return None

        def terminate(self):
            raise ProcessLookupError()

        def wait(self, *, timeout):
            assert timeout == 10
            return 0

    assert probe.stop_child(ExitedChild())


def test_cleanup_attempts_every_owned_child_after_a_failure(monkeypatch) -> None:
    children = [type("Child", (), {"pid": pid})() for pid in (1, 2, 3)]
    called = []

    def stop(child):
        called.append(child.pid)
        if child.pid == 3:
            raise OSError("failed")
        return child.pid != 2

    monkeypatch.setattr(probe, "stop_child", stop)
    assert probe.stop_children(children) == [3, 2]
    assert called == [3, 2, 1]


def test_version_probe_bounds_noisy_output_and_reaps_child(
    monkeypatch, tmp_path: Path
) -> None:
    real_popen = subprocess.Popen
    children = []

    def noisy(_command, **kwargs):
        child = real_popen(
            [sys.executable, "-c", "import sys; sys.stdout.write('x' * 1000000)"],
            **kwargs,
        )
        children.append(child)
        return child

    monkeypatch.setattr(probe.subprocess, "Popen", noisy)
    with pytest.raises(RuntimeError, match="exceeds limit"):
        probe.check_version(tmp_path)
    assert (tmp_path / "version.log").stat().st_size <= 129
    assert children[0].poll() is not None


def test_sigterm_during_version_probe_reaps_owned_child(tmp_path: Path) -> None:
    program = f"""
import os, signal, subprocess, sys, threading
from pathlib import Path
from ci import sccache_owned_server_probe as probe
probe.EVIDENCE_BASE = Path({str(tmp_path)!r})
real_popen = subprocess.Popen
children = []
def slow(_command, **kwargs):
    child = real_popen([sys.executable, "-c", "import time; time.sleep(30)"], **kwargs)
    children.append(child)
    threading.Timer(0.1, lambda: os.kill(os.getpid(), signal.SIGTERM)).start()
    return child
probe.subprocess.Popen = slow
try:
    probe.main()
except SystemExit:
    print("owned child reaped:", len(children) == 1 and children[0].poll() is not None)
"""
    result = subprocess.run(
        [sys.executable, "-c", program],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert result.returncode == 0
    assert "owned child reaped: True" in result.stdout

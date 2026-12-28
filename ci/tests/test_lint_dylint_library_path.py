"""zccache#2471: never hand cargo-dylint a library path read before soldr's lock.

`target/dylint/libraries` is a link that soldr repoints while it holds the
library store's lock. The fake `soldr` below does that repoint between
whatever lint.py read and cargo-dylint's validation of what it was given.
"""

import os
import subprocess
import threading
from pathlib import Path

import pytest

from ci import lint

pytestmark = pytest.mark.skipif(os.name == "nt", reason="needs directory symlinks")


def _store_with_built_library(root: Path, name: str) -> Path:
    release = root / f"{name}-0123456789abcdef" / "release"
    release.mkdir(parents=True)
    toolchain = f"{lint.DYLINT_TOOLCHAIN}-x86_64-unknown-linux-gnu"
    (release / f"lib{name}@{toolchain}.so").write_bytes(b"lint")
    return root


@pytest.fixture
def soldr_repoints_the_store(monkeypatch, tmp_path):
    before = _store_with_built_library(tmp_path / "before", "ban_std_pathbuf")
    after = tmp_path / "after"
    after.mkdir()
    link = tmp_path / "target" / "dylint" / "libraries"
    link.parent.mkdir(parents=True)
    link.symlink_to(before, target_is_directory=True)
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path / "target"))
    commands: list[list[str]] = []
    store_lock = threading.Lock()

    def fake_soldr(command, **kwargs):
        with store_lock:
            commands.append(command)
            staged = link.with_name("libraries.staged")
            staged.unlink(missing_ok=True)
            staged.symlink_to(after, target_is_directory=True)
            staged.replace(link)
        for entry in filter(
            None, kwargs["env"].get("DYLINT_LIBRARY_PATH", "").split(os.pathsep)
        ):
            if not Path(entry).is_dir():
                error = (
                    f"DYLINT_LIBRARY_PATH contains `{entry}`, which is not a directory"
                )
                return subprocess.CompletedProcess(command, 1, stdout=error)
        if "violate" in command:
            return subprocess.CompletedProcess(
                command, 101, stdout=lint.DYLINT_FIXTURE_FINDING
            )
        return subprocess.CompletedProcess(command, 0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_soldr)
    return commands


def _assert_loads_every_declared_library_itself(commands: list[list[str]]) -> None:
    assert commands
    for command in commands:
        head = command[: command.index("--")]
        # soldr resolves and builds the libraries named by workspace metadata
        # under its own lock; a missing one fails the run.
        assert "--all" in head
        assert "--fail-on-no-libraries" in head
        assert "--no-metadata" not in head


def test_product_pass_survives_a_store_repoint(
    soldr_repoints_the_store, monkeypatch, tmp_path
):
    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    env = {"CARGO_TARGET_DIR": str(tmp_path / "target")}
    assert lint.dylint_product_pass(env, [None, "x86_64-pc-windows-msvc"]) == 0
    _assert_loads_every_declared_library_itself(soldr_repoints_the_store)


def test_fixture_survives_a_store_repoint(soldr_repoints_the_store):
    assert lint.lint_dylint_fixture() == 0
    _assert_loads_every_declared_library_itself(soldr_repoints_the_store)

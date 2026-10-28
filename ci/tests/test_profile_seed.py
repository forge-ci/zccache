"""Profile toolchain seeds never overwrite or select incomplete volumes."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess

HELPER = Path(__file__).resolve().parents[1] / "docker/profile/seed_bosn_toolchain.sh"


def _environment(tmp_path: Path) -> dict[str, str]:
    seed = tmp_path / "image-seed"
    cargo = seed / ".soldr/cargo/bin"
    rustup = seed / ".soldr/rustup/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin"
    cargo.mkdir(parents=True)
    rustup.mkdir(parents=True)
    toolchain_rustc = rustup / "rustc"
    toolchain_rustc.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    toolchain_rustc.chmod(0o755)
    for name in ("cargo", "rustc"):
        path = cargo / name
        path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        path.chmod(0o755)
    (seed / ".standalone-toolchain-0.9.41-1.95.0").touch()
    return {
        **os.environ,
        "SOLDR_VERSION": "0.9.41",
        "RUST_VERSION": "1.95.0",
        "ZCCACHE_PROFILE_SEED_ROOT": str(seed),
        "ZCCACHE_PROFILE_CARGO_ROOT": str(tmp_path / "cargo-volume"),
        "ZCCACHE_PROFILE_RUSTUP_ROOT": str(tmp_path / "rustup-volume"),
    }


def _start(env: dict[str, str]) -> subprocess.Popen[str]:
    return subprocess.Popen(
        ["bash", "-c", 'set -euo pipefail; source "$1"; seed_soldr_home; printf "%s\\n%s\\n" "$CARGO_HOME" "$RUSTUP_HOME"', "seed-test", str(HELPER)],
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )


def test_concurrent_first_use_publishes_one_complete_pair(tmp_path: Path) -> None:
    env = _environment(tmp_path)
    processes = [_start(env), _start(env)]
    outputs = [process.communicate(timeout=30) for process in processes]
    assert all(process.returncode == 0 for process in processes), outputs
    assert outputs[0][0] == outputs[1][0]
    cargo, rustup = (Path(line) for line in outputs[0][0].splitlines())
    assert (cargo / "bin/cargo").is_file()
    assert (rustup / "toolchains/1.95.0-x86_64-unknown-linux-gnu/bin/rustc").is_file()


def test_interrupted_attempt_and_unrelated_volume_content_are_retained(tmp_path: Path) -> None:
    env = _environment(tmp_path)
    cargo_root = Path(env["ZCCACHE_PROFILE_CARGO_ROOT"])
    abandoned = cargo_root / "seeds/abandoned"
    abandoned.mkdir(parents=True)
    (abandoned / "partial").write_text("retain", encoding="utf-8")
    (cargo_root / "unrelated").write_text("user data", encoding="utf-8")
    process = _start(env)
    stdout, stderr = process.communicate(timeout=30)
    assert process.returncode == 0, stderr
    assert Path(stdout.splitlines()[0]) != abandoned
    assert (abandoned / "partial").read_text(encoding="utf-8") == "retain"
    assert (cargo_root / "unrelated").read_text(encoding="utf-8") == "user data"


def test_invalid_marker_fails_closed(tmp_path: Path) -> None:
    env = _environment(tmp_path)
    cargo_root = Path(env["ZCCACHE_PROFILE_CARGO_ROOT"])
    cargo_root.mkdir()
    marker = cargo_root / ".seed-0.9.41-1.95.0.marker"
    marker.write_text("../../outside\n", encoding="utf-8")
    process = _start(env)
    _, stderr = process.communicate(timeout=30)
    assert process.returncode != 0
    assert "invalid" in stderr.lower()
    assert marker.read_text(encoding="utf-8") == "../../outside\n"


def test_failed_copy_retains_attempt_and_never_publishes_marker(tmp_path: Path) -> None:
    env = _environment(tmp_path)
    fake_bin = tmp_path / "fake-bin"
    fake_bin.mkdir()
    fake_copy = fake_bin / "cp"
    fake_copy.write_text("#!/bin/sh\nexit 23\n", encoding="utf-8")
    fake_copy.chmod(0o755)
    failed_env = {**env, "PATH": str(fake_bin) + os.pathsep + env["PATH"]}
    process = _start(failed_env)
    _, stderr = process.communicate(timeout=30)
    assert process.returncode != 0
    assert "could not stage" in stderr
    cargo_root = Path(env["ZCCACHE_PROFILE_CARGO_ROOT"])
    assert not (cargo_root / ".seed-0.9.41-1.95.0.marker").exists()
    attempts = list((cargo_root / "seeds").iterdir())
    assert len(attempts) == 1
    retry = _start(env)
    _, stderr = retry.communicate(timeout=30)
    assert retry.returncode == 0, stderr
    assert attempts[0].is_dir()


def test_seed_namespace_symlink_is_not_followed(tmp_path: Path) -> None:
    env = _environment(tmp_path)
    cargo_root = Path(env["ZCCACHE_PROFILE_CARGO_ROOT"])
    cargo_root.mkdir()
    other = tmp_path / "user-data"
    other.mkdir()
    (cargo_root / "seeds").symlink_to(other, target_is_directory=True)
    process = _start(env)
    _, stderr = process.communicate(timeout=30)
    assert process.returncode != 0
    assert "could not stage" in stderr
    assert list(other.iterdir()) == []

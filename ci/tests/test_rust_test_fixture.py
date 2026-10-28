"""The prepared fixtures must share the same explicit Rust toolchain."""

from pathlib import Path
from subprocess import CompletedProcess

import pytest

from ci import rust_test_fixture


def test_prepare_exports_native_shims_with_one_toolchain(tmp_path, monkeypatch):
    seen = []

    def run(args, *, env, **_kwargs):
        seen.append((args, dict(env)))
        if args[1:3] == ["toolchain", "link"]:
            directory = Path(args[args.index("--shim-dir") + 1])
            suffix = ".exe" if rust_test_fixture.os.name == "nt" else ""
            (directory / f"rustc{suffix}").touch()
            (directory / f"cargo{suffix}").touch()
            return CompletedProcess(args, 0, "{}", "")
        return CompletedProcess(args, 0, "rustc 1.95.0\nhost: fixture\n", "")

    monkeypatch.setattr(rust_test_fixture.subprocess, "run", run)
    env = {"RUSTUP_TOOLCHAIN": "1.95.0"}
    directory = rust_test_fixture.prepare(env, str(tmp_path))
    assert Path(env["ZCCACHE_TEST_RUSTC"]).parent == directory
    assert Path(env["ZCCACHE_TEST_CARGO"]).parent == directory
    assert len(seen) == 3
    assert all(call_env["RUSTUP_TOOLCHAIN"] == "1.95.0" for _, call_env in seen)
    assert seen[0][0][:3] == ["soldr", "toolchain", "link"]


def test_prepare_rejects_a_compiler_mismatch(tmp_path, monkeypatch):
    def run(args, *, env, **_kwargs):
        if args[1:3] == ["toolchain", "link"]:
            directory = Path(args[args.index("--shim-dir") + 1])
            suffix = ".exe" if rust_test_fixture.os.name == "nt" else ""
            (directory / f"rustc{suffix}").touch()
            (directory / f"cargo{suffix}").touch()
            return CompletedProcess(args, 0, "{}", "")
        return CompletedProcess(args, 0, args[0], "")

    monkeypatch.setattr(rust_test_fixture.subprocess, "run", run)
    with pytest.raises(RuntimeError, match="different compiler"):
        rust_test_fixture.prepare({"RUSTUP_TOOLCHAIN": "1.95.0"}, str(tmp_path))


def test_exec_cargo_passes_prepared_fixture_and_explicit_toolchain(monkeypatch):
    observed = {}

    def prepare(env, _temp_root):
        observed["channel"] = env["RUSTUP_TOOLCHAIN"]
        env["ZCCACHE_TEST_RUSTC"] = "/fixtures/rustc"
        env["ZCCACHE_TEST_CARGO"] = "/fixtures/cargo"
        return Path("/fixtures")

    def execute(command, args, env):
        observed.update(command=command, args=args, env=env)
        raise SystemExit(0)

    monkeypatch.setattr(rust_test_fixture, "prepare", prepare)
    monkeypatch.setattr(rust_test_fixture.os, "execvpe", execute)
    with pytest.raises(SystemExit, match="0"):
        rust_test_fixture.main(["--exec-cargo", "+nightly", "test", "--lib"])
    assert observed["channel"] == "nightly"
    assert observed["command"] == "soldr"
    assert observed["args"] == ["soldr", "cargo", "+nightly", "test", "--lib"]
    assert observed["env"]["ZCCACHE_TEST_RUSTC"] == "/fixtures/rustc"
    assert observed["env"]["ZCCACHE_TEST_CARGO"] == "/fixtures/cargo"


def test_exec_cargo_rejects_global_change_directory_before_preparation(monkeypatch, capsys):
    monkeypatch.setattr(rust_test_fixture, "prepare", lambda *_: pytest.fail("must not prepare"))
    assert rust_test_fixture.main(["--exec-cargo", "+nightly", "-C", "subdir", "test"]) == 2
    assert "Cargo -C is not supported" in capsys.readouterr().err
    assert not rust_test_fixture._has_global_change_directory(["--config", "-Cfake", "test"])

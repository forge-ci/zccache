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

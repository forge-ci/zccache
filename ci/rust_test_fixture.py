"""Prepare Soldr multicall shims shared by Rust fixture daemons and clients."""

from __future__ import annotations

import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

REPO_ROOT = Path(__file__).resolve().parent.parent


def _run(args: list[str], env: dict[str, str]) -> str:
    result = subprocess.run(args, env=env, capture_output=True, text=True, check=False)
    if result.returncode:
        diagnostic = (result.stderr or result.stdout)[-8192:]
        raise RuntimeError(f"{args[0]} failed ({result.returncode}): {diagnostic}")
    return result.stdout


def prepare(env: dict[str, str], temp_root: str | None = None) -> Path:
    """Set fixture paths and a single toolchain in env; return the shim directory."""
    if not env.get("RUSTUP_TOOLCHAIN", "").strip():
        manifest = (REPO_ROOT / "rust-toolchain.toml").read_text(encoding="utf-8")
        match = re.search(r'^channel\s*=\s*"([^"]+)"', manifest, re.MULTILINE)
        if not match:
            raise RuntimeError("cannot read the pinned Rust toolchain")
        env["RUSTUP_TOOLCHAIN"] = match.group(1)
    directory = Path(tempfile.mkdtemp(prefix="zccache-test-rust-shims-", dir=temp_root))
    _run(["soldr", "toolchain", "link", "--shim-dir", str(directory), "--json"], env)
    suffix = ".exe" if os.name == "nt" else ""
    rustc, cargo = directory / f"rustc{suffix}", directory / f"cargo{suffix}"
    if not rustc.is_file() or not cargo.is_file():
        raise RuntimeError("Soldr did not prepare native rustc and cargo fixtures")
    direct_version = _run(["soldr", "rustc", "-vV"], env)
    fixture_version = _run([str(rustc), "-vV"], env)
    if direct_version != fixture_version:
        raise RuntimeError(
            "the Soldr rustc fixture selected a different compiler: "
            f"direct={direct_version[:1024]!r}; fixture={fixture_version[:1024]!r}"
        )
    env["ZCCACHE_TEST_RUSTC"] = str(rustc)
    env["ZCCACHE_TEST_CARGO"] = str(cargo)
    return directory


def _has_global_change_directory(args: list[str]) -> bool:
    """Reject Cargo -C until fixture setup can follow its effective workspace."""
    index = 1 if args and args[0].startswith("+") else 0
    while index < len(args):
        arg = args[index]
        if arg == "-C" or arg.startswith("-C"):
            return True
        if arg in {"--config", "--color", "-Z"}:
            index += 2
        elif arg.startswith("-") and arg != "--":
            index += 1
        else:
            break
    return False


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    execute = bool(args) and args[0] == "--exec-cargo"
    if args and not execute:
        print("usage: rust_test_fixture.py [--exec-cargo CARGO_ARGS...]", file=sys.stderr)
        return 2
    cargo_args = args[1:] if execute else []
    if execute and not cargo_args:
        print("--exec-cargo requires Cargo arguments", file=sys.stderr)
        return 2
    if execute and _has_global_change_directory(cargo_args):
        print("Cargo -C is not supported by the Rust fixture launcher", file=sys.stderr)
        return 2
    env = os.environ.copy()
    if cargo_args and cargo_args[0].startswith("+"):
        channel = cargo_args[0][1:]
        if not channel:
            print("the Cargo +toolchain must not be empty", file=sys.stderr)
            return 2
        env["RUSTUP_TOOLCHAIN"] = channel
    try:
        directory = prepare(env, env.get("RUNNER_TEMP"))
    except (OSError, RuntimeError) as error:
        print(f"Rust fixture preparation failed: {error}", file=sys.stderr)
        return 1
    if execute:
        try:
            os.execvpe("soldr", ["soldr", "cargo", *cargo_args], env)
        except OSError as error:
            print(f"cannot execute Soldr Cargo: {error}", file=sys.stderr)
            return 1
    print(directory)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

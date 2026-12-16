"""zccache's local gate (zackees/ci.yml#166, GATE-001..010).

One command that is a superset of the remote Linux quick gate, so a PR passes
CI on its first push and an attested head can skip the remote jobs it already
ran (local-gate.toml [gate.trust], ci-attestations.yml):

    uv run --no-project --python 3.13 python ci/local_gate.py             # every lane
    uv run --no-project --python 3.13 python ci/local_gate.py --lane lint # = the remote Formatting job
    uv run --no-project --python 3.13 python ci/local_gate.py --list

Use `./push` to run the lanes on a clean tree and stamp HEAD with a
tree-bound `Local-Gate:` trailer and one `Ci-Attestation:` per proven gate.

Lanes (GATE-007: each is cached on its own input set):

- `lint`: every check the remote `Formatting` job (ci.yml `fmt`) runs. That
  job runs exactly `ci/local_gate.py --lane lint` and nothing else
  (GATE-001), so this list is the single source of truth for it.
- `docs`: rustdoc with warnings denied (ci.yml `docs`).
- `rust-lint`: `soldr lint rust --check` on the host -- fmt, Clippy, Dylint
  and the Cargo.toml `[workspace.metadata.soldr.lint]` extras. It covers
  ci.yml's `dylint` and `dylint-product` jobs and clippy.yml's `clippy` job.
  Lint never runs under bosn.
- `dylint-libraries`: build the standalone lint libraries and their tests.
- `test-compile`: compile hosted Rust test selections without executing tests.
- `linux-check`: check workspace compilation with default features on the
  host and on both Linux musl targets exercised by CI.
GitHub Actions still runs the product test suites (GATE-019).

Build output: off CI, every lane builds into a per-checkout target root
(`$SOLDR_HOME/cargo-target/zccache-<path hash>/<lane>`, see
`shared_target_dir`); clones that shared one root raced on its build products
(forge-ci/soldr#4400). Each lane keeps its own subdirectory because the lanes
build with different RUSTFLAGS and run concurrently.

Checks in a lane run in parallel; each one's output is shown only when it
fails, then a timing table. Exit 1 when any check fails.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import re
import shutil
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path

import tomllib

import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env

ROOT = Path(__file__).resolve().parent.parent
# Workflow checkouts use the same pin (guarded by ci/tests/test_local_gate.py).
CI_LINT_REF = tomllib.loads((ROOT / "ci.toml").read_text(encoding="utf-8"))[
    "linter"
].split("@", 1)[1]
LANES = ("py-static", "lint", "docs", "rust-lint", "dylint-libraries", "linux-check", "test-compile")
PY = ("uv", "run", "--no-project", "--python", "3.13")
# ci.yml's and integration.yml's workflow-level env: warnings are errors. It
# also replaces .cargo/config.toml's build.rustflags, exactly as on CI.
RUST_ENV = (("RUSTFLAGS", "-D warnings"),)
REPO_TARGET_NAME = "zccache"
# integration.yml's ZCCACHE_INTEGRATION_FEATURES, guarded by test_local_gate.py.
INTEGRATION_FEATURES = (
    "zccache/zccache-bin,zccache/daemon-bin,zccache/download-bin,"
    "zccache/download-daemon-bin,zccache/fingerprint-bin,zccache/stamp-bin,"
    "zccache/ci-bin,zccache/crash-tools,zccache/tokio-console,"
    "zccache/test-support,zccache/heap-profile"
)
UNIT_CROSS_TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "aarch64-apple-darwin",
)

LINUX_CHECK_TARGETS = (
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
)


def compile_checks() -> list[Check]:
    cargo = ("soldr", "cargo")
    test_profile = (*cargo, "check", "--profile", "test")
    commands = [
        ("Integration test targets", (*test_profile, "--workspace", "--all-targets",
                                     "--target", "x86_64-unknown-linux-gnu",
                                     "--features", INTEGRATION_FEATURES)),
        ("Integration CI binary", (*cargo, "check", "-p", "zccache",
                                   "--features", "ci-bin", "--bin", "zccache-ci")),
        *(
            (f"Unit and coverage test targets ({target})",
             (*test_profile, "--workspace", "--lib", "--bins", "--target", target))
            for target in UNIT_CROSS_TARGETS
        ),
        *(
            (f"Linux cache_rust tests ({features or 'default'})",
             (*test_profile, "-p", "zccache", "--test", "cache_rust",
              *(("--features", features) if features else ())))
            for features in ("", "zccache-bin", "test-support")
        ),
        ("Linux fetch-lock tests", (*test_profile, "-p", "zccache-cli-core",
                                    "--lib", "--features", "download-client")),
        ("Windows named-pipe tests", (*test_profile, "-p", "zccache-cli-core",
                                      "--lib", "--features", "cli",
                                      "--target", "x86_64-pc-windows-msvc")),
        ("Windows native cache tests", (*test_profile, "-p", "zccache",
                                        "--test", "cache_native", "--features", "test-support",
                                        "--target", "x86_64-pc-windows-msvc")),
        ("Windows cache_rust tests", (*test_profile, "-p", "zccache",
                                     "--test", "cache_rust", "--features", "zccache-bin",
                                     "--target", "x86_64-pc-windows-msvc")),
        ("Legacy path tests", (*test_profile, "-p", "zccache-daemon-core",
                               "--test", "legacy_path_validation")),
        ("Daemon materialization tests", (*test_profile, "-p", "zccache-daemon-core",
                                           "--lib", "--features", "test-support")),
        *(
            (f"Materialization tests ({package})", (*test_profile, "-p", package, "--lib"))
            for package in ("zccache-core", "zccache-artifact")
        ),
        ("Python test CLI", (*cargo, "check", "--release", "-p", "zccache",
                             "--features", "zccache-bin", "--bin", "zccache")),
        ("Python CLI extension", (*cargo, "check", "--release", "-p", "zccache-cli",
                                   "--features", "python", "--lib")),
        *(
            (f"Python extension ({package})",
             (*cargo, "check", "--release", "-p", package, "--lib"))
            for package in ("zccache-watcher-py", "zccache-fingerprint-py")
        ),
    ]
    return [
        Check(name, command, "test-compile", RUST_ENV, exclusive=True)
        for name, command in commands
    ]


def shared_target_dir(
    lane: str, environ: dict[str, str] | None = None, checkout: Path = ROOT
) -> str | None:
    """The per-checkout, per-lane target dir under the soldr root.

    Keyed by a short hash of the checkout's absolute path: clones that shared
    one dir raced on its build products (forge-ci/soldr#4400). None on CI
    (runners keep their own cached target) or when the caller already chose
    CARGO_TARGET_DIR.
    """
    environ = _env.snapshot() if environ is None else environ
    if environ.get("CI") or environ.get("CARGO_TARGET_DIR"):
        return None
    home = environ.get("SOLDR_HOME") or str(Path.home() / ".soldr")
    digest = hashlib.sha256(str(checkout.resolve()).encode()).hexdigest()[:12]
    return str(Path(home) / "cargo-target" / f"{REPO_TARGET_NAME}-{digest}" / lane)


@dataclass(frozen=True)
class Check:
    name: str
    argv: tuple[str, ...]
    lane: str
    env: tuple[tuple[str, str], ...] = ()
    # Run after every parallel check, alone: it saturates every core.
    exclusive: bool = False


def checks() -> list[Check]:
    py_static = [
        Check(
            "Strict benchmark metric type check (basedpyright)",
            ("uvx", "--from", "basedpyright", "basedpyright"),
            "py-static",
        ),
        Check(
            "Python import sorting (ruff check -I)",
            ("uvx", "ruff", "check", "--select", "I", "ci/benchmark_metrics.py"),
            "py-static",
        ),
        Check(
            "Python formatting (ruff format --check)",
            ("uvx", "ruff", "format", "--check", "ci/benchmark_metrics.py"),
            "py-static",
        ),
    ]
    lint = [
        Check(
            "rustfmt",
            ("soldr", "cargo", "fmt", "--all", "--", "--check"),
            "lint",
            RUST_ENV,
        ),
        # A workspace build unifies features, which hides a module gated on the
        # wrong feature; only a build of this feature alone can catch it (#2107).
        Check(
            "zccache-cli-core builds with only download-client",
            (
                "soldr",
                "cargo",
                "check",
                "-p",
                "zccache-cli-core",
                "--no-default-features",
                "--features",
                "download-client",
            ),
            "lint",
            RUST_ENV,
        ),
        Check(
            "setup-soldr cache footprint",
            (
                "uv",
                "run",
                "--no-project",
                "--with",
                "pyyaml",
                "python",
                "ci/check_cache_footprint.py",
            ),
            "lint",
        ),
        # forge-ci/ci.yml#647 (ENV-002 candidate, zccache#2401): raw env access
        # may only shrink per file against the merge base.
        Check(
            "Raw env-access ratchet",
            ("uv", "run", "--no-project", "python", "ci/env_access_ratchet.py"),
            "lint",
        ),
        Check(
            "kernal-api migration inventory",
            ("uv", "run", "--no-project", "python", "ci/check_kernal_api_baseline.py"),
            "lint",
        ),
        Check(
            "Local gate wiring (GATE-001..020)",
            (
                "uvx",
                "--from",
                f"git+https://github.com/forge-ci/ci.yml@{CI_LINT_REF}",
                "--with",
                "pyyaml",
                "ci-lint",
                "local-gate",
                "lint",
                "--repo",
                ".",
            ),
            "lint",
        ),
    ]
    rust = [
        Check(
            "rustdoc",
            ("soldr", "cargo", "doc", "--workspace", "--no-deps"),
            "docs",
            (*RUST_ENV, ("RUSTDOCFLAGS", "-D warnings")),
            exclusive=True,
        ),
    ]
    # Lint never runs under bosn. `soldr lint` runs fmt, Clippy and the host
    # Dylint pass, then the Cargo.toml extras: clippy.yml's hosted features
    # and spawn ownership, the cross-OS and
    # product-feature Dylint passes and the per-OS selection proof. `--lib
    # --bins` is the Dylint scope ci.lint has always used (#1740); Clippy
    # keeps `--all-targets`.
    rust_lint = [
        Check(
            "soldr lint (fmt, Clippy, Dylint and repo extras)",
            ("soldr", "lint", "rust", "--check", "--lib", "--bins", "--cross-dylint"),
            "rust-lint",
            exclusive=True,
        ),
    ]
    dylint_libraries = Check(
        "Build every Dylint library and its test binaries",
        (*PY, "python", "-m", "ci.lint", "--dylint-libraries-compile"),
        "dylint-libraries",
        RUST_ENV,
    )
    workspace_check = ("soldr", "cargo", "check", "--workspace")
    native_check = workspace_check
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        native_check += ("--target", "x86_64-unknown-linux-gnu")
    linux_checks = [
        Check("Workspace check", native_check, "linux-check", RUST_ENV, exclusive=True),
        *(
            Check(
                f"Workspace check ({target})",
                (*workspace_check, "--target", target),
                "linux-check",
                RUST_ENV,
                exclusive=True,
            )
            for target in LINUX_CHECK_TARGETS
        ),
    ]
    static = [
        Check("Format Dylint libraries",
              (*PY, "python", "-m", "ci.lint", "--dylint-libraries-format"), "lint"),
        Check("Wire stability", (*PY, "python", "ci/check_wire_stability.py"), "lint"),
        Check("Feature matrix",
              (*PY, "--with", "pyyaml", "python", "ci/render_feature_matrix.py", "--check"),
              "lint"),
    ]
    return py_static + lint + static + rust + rust_lint + [dylint_libraries] + linux_checks + compile_checks()


@dataclass(frozen=True)
class Result:
    check: Check
    code: int
    seconds: float
    output: str


@dataclass(frozen=True)
class Captured:
    returncode: int
    output: str


def run_captured(argv: list[str], env: dict[str, str] | None = None) -> Captured:
    """Run `argv` from the repository root with stdout and stderr captured
    through one temporary file, never a pipe (zackees/ci.yml PY-003): a full
    pipe blocks the child, and a daemon that inherits a pipe keeps the caller
    waiting for an EOF that never comes."""
    with tempfile.TemporaryFile() as out:
        proc = subprocess.run(
            argv,
            cwd=ROOT,
            env=_env.child_env(env),
            stdin=subprocess.DEVNULL,
            stdout=out,
            stderr=subprocess.STDOUT,
            check=False,
        )
        out.seek(0)
        return Captured(proc.returncode, out.read().decode("utf-8", errors="replace"))


def _run(check: Check) -> Result:
    start = time.monotonic()
    tool = shutil.which(check.argv[0])
    if tool is None:
        return Result(check, 127, 0.0, f"{check.argv[0]}: not found on PATH")
    target = shared_target_dir(check.lane)
    extra = {**dict(check.env), **({"CARGO_TARGET_DIR": target} if target else {})}
    env = {**_env.snapshot(), **extra} if extra else None
    proc = run_captured(list(check.argv), env)
    return Result(check, proc.returncode, time.monotonic() - start, proc.output)


def _save_log(result: Result) -> Path:
    logs = ROOT / "target" / "local-gate-logs"
    logs.mkdir(parents=True, exist_ok=True)
    path = logs / (
        re.sub(r"[^A-Za-z0-9_.-]+", "-", result.check.name).strip("-") + ".log"
    )
    path.write_text(result.output, encoding="utf-8")
    return path


def _report(result: Result) -> None:
    status = "ok  " if result.code == 0 else "FAIL"
    print(f"{status} {result.seconds:6.1f}s  {result.check.name}", flush=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument(
        "--lane",
        action="append",
        choices=("all", *LANES),
        help="one or more GATE-007 lanes (default: all)",
    )
    parser.add_argument("--list", action="store_true", help="print the checks and exit")
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 2))
    args = parser.parse_args(argv)

    requested_lanes = args.lane or ["all"]
    lane_label = "+".join(requested_lanes)
    selected = [
        c for c in checks() if "all" in requested_lanes or c.lane in requested_lanes
    ]
    if args.list:
        for check in selected:
            env = " ".join(f"{k}={v!r}" for k, v in check.env)
            print(
                f"[{check.lane}] {check.name}: {env + ' ' if env else ''}{' '.join(check.argv)}"
            )
        return 0

    start = time.monotonic()
    results: list[Result] = []
    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futures = [pool.submit(_run, c) for c in selected if not c.exclusive]
        for future in as_completed(futures):
            result = future.result()
            results.append(result)
            _report(result)
    for check in (c for c in selected if c.exclusive):
        result = _run(check)
        results.append(result)
        _report(result)

    failed = [r for r in results if r.code != 0]
    for result in failed:
        print(f"\n===== FAIL: {result.check.name} (exit {result.code}) =====")
        print(f"$ {' '.join(result.check.argv)}")
        print(result.output.rstrip()[-20000:])
        # The tail can miss the cause (nextest prints a failing test's output
        # where it fails, not at the end), so keep the whole log.
        print(f"full output: {_save_log(result)}")
    total = time.monotonic() - start
    print(
        f"\nlocal gate ({lane_label}): {len(results) - len(failed)}/{len(results)} passed in {total:.0f}s"
    )
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())

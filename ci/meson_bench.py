#!/usr/bin/env python3
"""Meson+Ninja full-project benchmark: bare clang vs sccache vs zccache.

Builds FastLED10 (a large C++ library) with meson+ninja, measuring both
meson setup time (compiler probes) and ninja build time (actual compilation).

Usage:
    uv run python ci/meson_bench.py ~/dev/fastled10
    uv run python ci/meson_bench.py ~/dev/fastled10 --scenarios bare,zccache-cold,zccache-warm
    uv run python ci/meson_bench.py ~/dev/fastled10 --jobs 8
"""

from __future__ import annotations

import argparse
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass, fields
from enum import Enum
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env
from ci.env_keys import EnvKey

# ── Tool path resolution ─────────────────────────────────────────────

HOME = Path.home()
REPO_ROOT = Path(__file__).resolve().parent.parent


class Scenario(Enum):
    BARE = "bare"
    SCCACHE_COLD = "sccache-cold"
    SCCACHE_WARM = "sccache-warm"
    ZCCACHE_COLD = "zccache-cold"
    ZCCACHE_WARM = "zccache-warm"


@dataclass(frozen=True, slots=True)
class ToolPaths:
    # Compilers — ctc-clang launchers in the project's .cached dir
    c: str
    cpp: str
    # Archiver
    ar: str
    # sccache — in the project's venv
    sccache: str
    # zccache — from this repo's release build
    zccache: str
    # meson + ninja — from the project's venv
    meson: str
    ninja: str


@dataclass(frozen=True, slots=True)
class ScenarioConfig:
    """A cold/warm pair shares `build_dir_name`."""

    native_file: Path
    clear: Callable[[ToolPaths], None]
    build_dir_name: str


@dataclass(frozen=True, slots=True)
class ScenarioTiming:
    setup_s: float
    build_s: float

    @property
    def total_s(self) -> float:
        return self.setup_s + self.build_s


def log(msg: str) -> None:
    print(msg, file=sys.stderr, flush=True)


def resolve_msys2_path(p: Path) -> Path:
    r"""Convert MSYS2/Cygwin-style paths (e.g. /c/Users/...) to native Windows paths.

    When running under MSYS2/Git Bash, the shell expands ~ to /c/Users/...
    but Python's pathlib on Windows doesn't understand that mount format.
    On Windows, Path('/c/Users/...') becomes '\\c\\Users\\...' so we check
    both separators.
    """
    s = str(p)
    for sep in ("/", "\\"):
        if len(s) >= 3 and s[0] == sep and s[1].isalpha() and s[2] == sep:
            return Path(f"{s[1].upper()}:{s[2:]}")
    return p


def resolve_tools(project_dir: Path) -> ToolPaths:
    """Discover tool paths from the project directory and system."""
    clang_dir = project_dir / ".cached" / "clang-native"
    return ToolPaths(
        c=str(clang_dir / "ctc-clang.exe"),
        cpp=str(clang_dir / "ctc-clang++.exe"),
        ar=str(HOME / ".clang-tool-chain/clang/win/x86_64/bin/llvm-ar.exe"),
        sccache=str(project_dir / ".venv/Scripts/sccache.EXE"),
        zccache=str(REPO_ROOT / "target/release/zccache.exe"),
        meson=str(project_dir / ".venv/Scripts/meson.exe"),
        ninja=str(project_dir / ".venv/Scripts/ninja.exe"),
    )


def validate_tools(tools: ToolPaths) -> None:
    """Check that all required tools exist."""
    missing = []
    for tool in fields(tools):
        path = getattr(tools, tool.name)
        if not Path(path).exists():
            missing.append(f"  {tool.name}: {path}")
    if missing:
        log("ERROR: Missing tools:")
        for m in missing:
            log(m)
        sys.exit(1)


# ── Native file generation ───────────────────────────────────────────


def write_native_file(
    path: Path,
    c_compiler: str,
    cpp_compiler: str,
    ar: str,
    wrapper: str | None = None,
) -> None:
    """Write a meson native file.

    If wrapper is set, compilers are invoked as [wrapper, compiler].
    """
    if wrapper:
        c_entry = f"['{wrapper}', '{c_compiler}']"
        cpp_entry = f"['{wrapper}', '{cpp_compiler}']"
    else:
        c_entry = f"['{c_compiler}']"
        cpp_entry = f"['{cpp_compiler}']"

    content = f"""\
[binaries]
c = {c_entry}
cpp = {cpp_entry}
ar = ['{ar}']

[host_machine]
system = 'windows'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
"""
    path.write_text(content, encoding="utf-8")


# ── Cache management ─────────────────────────────────────────────────


def clear_sccache(tools: ToolPaths) -> None:
    """Stop sccache server, wipe its local cache, and restart."""
    sccache = tools.sccache
    subprocess.run([sccache, "--stop-server"], capture_output=True)
    time.sleep(1)
    cache_dir = Path(_env.get(EnvKey.LOCALAPPDATA, "")) / "Mozilla" / "sccache"
    if cache_dir.exists():
        shutil.rmtree(cache_dir, ignore_errors=True)
    subprocess.run([sccache, "--start-server"], capture_output=True)
    time.sleep(1)
    # Verify server is ready
    subprocess.run([sccache, "--show-stats"], capture_output=True)


def clear_zccache(tools: ToolPaths) -> None:
    """Stop zccache daemon, wipe its cache, and pre-start daemon."""
    zccache = tools.zccache
    subprocess.run([zccache, "stop"], capture_output=True)
    time.sleep(0.5)
    cache_dir = Path.home() / ".zccache"
    if cache_dir.exists():
        shutil.rmtree(cache_dir, ignore_errors=True)
    # Pre-start daemon so meson probes don't race on auto-start
    subprocess.run([zccache, "start"], capture_output=True)
    time.sleep(1)


def ensure_zccache_daemon(tools: ToolPaths) -> None:
    """Ensure zccache daemon is running (for warm scenarios)."""
    zccache = tools.zccache
    result = subprocess.run(
        [zccache, "status"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if result.returncode != 0:
        subprocess.run([zccache, "start"], capture_output=True)
        time.sleep(1)


def noop_clear(tools: ToolPaths) -> None:  # noqa: ARG001
    """No cache to clear."""
    del tools


# ── Scenario execution ───────────────────────────────────────────────


def time_command(
    cmd: list[str],
    cwd: str,
    label: str,
    env: dict[str, str] | None = None,
) -> float:
    """Run a command, return wall-clock seconds. Raises on failure."""
    run_env = {**_env.snapshot(), **(env or {})}
    log(f"  [{label}] {shlex.join(cmd[:6])}{'...' if len(cmd) > 6 else ''}")

    start = time.perf_counter()
    result = subprocess.run(
        cmd,
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=_env.child_env(run_env),
    )
    elapsed = time.perf_counter() - start

    if result.returncode != 0:
        log(f"  FAILED ({label}):")
        log(f"  stdout: {result.stdout[-1000:]}")
        log(f"  stderr: {result.stderr[-1000:]}")
        raise RuntimeError(f"{label} failed with exit code {result.returncode}")

    return elapsed


def run_scenario(
    name: str,
    project_dir: Path,
    tools: ToolPaths,
    config: ScenarioConfig,
    ninja_jobs: int | None = None,
) -> ScenarioTiming:
    """Run a single benchmark scenario."""
    # Use a stable build dir name so cold/warm pairs share the same include
    # paths.  Meson generates relative -I flags resolved against the build dir;
    # different dir names produce different absolute paths and cause spurious
    # cache misses in tools that key on include paths (like zccache).
    build_dir = project_dir / ".build" / config.build_dir_name
    log(f"\n{'=' * 60}")
    log(f"  Scenario: {name}")
    log(f"  Build dir: {build_dir}")
    log(f"{'=' * 60}")

    # 1. Clean build directory
    if build_dir.exists():
        shutil.rmtree(build_dir)

    # 2. Clear cache
    config.clear(tools)

    # Put the project venv on PATH so meson can find ninja
    venv_scripts = str(project_dir / ".venv" / "Scripts")
    path_env = {"PATH": venv_scripts + os.pathsep + _env.get(EnvKey.PATH, "")}

    # 3. meson setup
    setup_cmd = [
        tools.meson,
        "setup",
        "--native-file",
        str(config.native_file),
        str(build_dir),
        "-Dbuild_mode=quick",
        "-Denable_examples=false",
        "-Denable_unit_tests=false",
    ]
    setup_s = time_command(
        setup_cmd, str(project_dir), f"{name} meson setup", env=_env.child_env(path_env)
    )
    log(f"  meson setup: {setup_s:.2f}s")

    # 4. ninja build
    ninja_cmd = [tools.ninja, "-C", str(build_dir)]
    if ninja_jobs is not None:
        ninja_cmd.extend(["-j", str(ninja_jobs)])
    build_s = time_command(
        ninja_cmd, str(project_dir), f"{name} ninja build", env=_env.child_env(path_env)
    )
    log(f"  ninja build: {build_s:.2f}s")

    timing = ScenarioTiming(setup_s, build_s)
    log(f"  total: {timing.total_s:.2f}s")
    return timing


# ── Main ──────────────────────────────────────────────────────────────


def main() -> None:
    names = [scenario.value for scenario in Scenario]
    parser = argparse.ArgumentParser(
        description="Benchmark meson+ninja builds: bare vs sccache vs zccache"
    )
    parser.add_argument(
        "project_dir",
        type=Path,
        help="Path to the FastLED10 project (e.g. ~/dev/fastled10)",
    )
    parser.add_argument(
        "--scenarios",
        type=str,
        default=",".join(names),
        help=f"Comma-separated scenarios to run (default: all). Options: {','.join(names)}",
    )
    parser.add_argument(
        "--jobs",
        "-j",
        type=int,
        default=None,
        help="Number of ninja parallel jobs (default: ninja's default)",
    )
    args = parser.parse_args()

    project_dir = resolve_msys2_path(args.project_dir.expanduser()).resolve()
    if not (project_dir / "meson.build").exists():
        log(f"ERROR: {project_dir} does not contain meson.build")
        sys.exit(1)

    scenarios: list[Scenario] = []
    for raw in args.scenarios.split(","):
        s = raw.strip()
        try:
            scenarios.append(Scenario(s))
        except ValueError:
            log(f"ERROR: Unknown scenario '{s}'. Options: {', '.join(names)}")
            sys.exit(1)

    # Resolve and validate tools
    tools = resolve_tools(project_dir)
    validate_tools(tools)
    log("Tools validated:")
    for tool in fields(tools):
        log(f"  {tool.name}: {getattr(tools, tool.name)}")

    # Generate native files in a temp directory
    tmpdir = Path(tempfile.mkdtemp(prefix="zccache_meson_bench_"))
    log(f"\nNative files dir: {tmpdir}")

    # Normalize paths for meson (forward slashes)
    c = tools.c.replace("\\", "/")
    cpp = tools.cpp.replace("\\", "/")
    ar = tools.ar.replace("\\", "/")
    sccache = tools.sccache.replace("\\", "/")
    zccache = tools.zccache.replace("\\", "/")

    native_bare = tmpdir / "native_bare.ini"
    write_native_file(native_bare, c, cpp, ar)

    native_sccache = tmpdir / "native_sccache.ini"
    write_native_file(native_sccache, c, cpp, ar, wrapper=sccache)

    native_zccache = tmpdir / "native_zccache.ini"
    write_native_file(native_zccache, c, cpp, ar, wrapper=zccache)

    # Cold/warm pairs share a build dir so meson's relative -I flags resolve
    # to the same absolute paths, giving the cache tool a fair shot.
    scenario_config = {
        Scenario.BARE: ScenarioConfig(native_bare, noop_clear, "bench-bare"),
        Scenario.SCCACHE_COLD: ScenarioConfig(
            native_sccache, clear_sccache, "bench-sccache"
        ),
        Scenario.SCCACHE_WARM: ScenarioConfig(
            native_sccache, noop_clear, "bench-sccache"
        ),
        Scenario.ZCCACHE_COLD: ScenarioConfig(
            native_zccache, clear_zccache, "bench-zccache"
        ),
        Scenario.ZCCACHE_WARM: ScenarioConfig(
            native_zccache, ensure_zccache_daemon, "bench-zccache"
        ),
    }

    # Run scenarios in order
    results: dict[Scenario, ScenarioTiming] = {}
    for scenario in scenarios:
        results[scenario] = run_scenario(
            scenario.value,
            project_dir,
            tools,
            scenario_config[scenario],
            ninja_jobs=args.jobs,
        )

    # Cleanup temp dir
    shutil.rmtree(tmpdir, ignore_errors=True)

    # Cleanup cache servers
    subprocess.run([tools.sccache, "--stop-server"], capture_output=True)
    subprocess.run([tools.zccache, "stop"], capture_output=True)

    # ── Results table ─────────────────────────────────────────────────
    bare = results.get(Scenario.BARE)
    baseline = bare.total_s if bare is not None else 0

    print("\n## Meson+Ninja Benchmark Results\n")
    print("**Project**: FastLED10 (large C++ library)")
    print("**Build mode**: quick (-O0 -g1), examples and tests disabled")
    print("**Platform**: Windows x86_64")
    print()
    print("| Scenario       | meson setup | ninja build | Total   | vs bare  |")
    print("|----------------|-------------|-------------|---------|----------|")

    for scenario in scenarios:
        timing = results[scenario]
        if baseline > 0:
            ratio = timing.total_s / baseline
            vs_bare = f"{ratio:.2f}x"
        else:
            vs_bare = "—"
        print(
            f"| {scenario.value:<14} | {timing.setup_s:>9.1f}s | {timing.build_s:>9.1f}s | {timing.total_s:>5.1f}s | {vs_bare:>8} |"
        )

    print()

    # Cleanup build dirs
    log("\nCleaning up benchmark build dirs...")
    cleaned = set()
    for scenario in scenarios:
        dir_name = scenario_config[scenario].build_dir_name
        if dir_name not in cleaned:
            build_dir = project_dir / ".build" / dir_name
            if build_dir.exists():
                shutil.rmtree(build_dir, ignore_errors=True)
            cleaned.add(dir_name)
    log("Done.")


if __name__ == "__main__":
    main()

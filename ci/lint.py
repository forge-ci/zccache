"""Run workspace linting: rustfmt check + clippy.

Usage:
    ./lint                  # fmt, clippy, Dylint for every OS, docs
    ./lint --fix            # auto-fix formatting + clippy (no Dylint)
    ./lint <file.rs>        # single-file rustfmt + per-crate clippy (no Dylint)
    ./lint --dylint-only    # Dylint for the host and every other OS target
    ./lint --dylint-only --pass default  # CI default-feature shard
    ./lint --dylint-only --pass product  # CI shipped-feature shard
    ./lint --clippy-only    # default and shipped-product clippy passes

`soldr lint` (Cargo.toml [workspace.metadata.soldr.lint]) runs fmt, Clippy
and the host Dylint pass itself, then these repo extras on the host. Lint
never runs under bosn:
    ./lint --clippy-hosted          # clippy.yml's feature set + spawn ownership
    ./lint --dylint-libraries       # format and test every dylints/* library
    ./lint --dylint-only --pass cross    # Dylint for every non-host OS
    ./lint --dylint-fixture         # prove custom-lint selection for every OS
"""

import argparse
import filecmp
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from shutil import which

import tomllib

from ci import check_kernal_api_baseline
from ci import typed_env as _env
from ci.env_keys import EnvKey
from ci.env import clean_env
from ci.release_checks import ReleaseCheckError, validate_release_metadata
from ci.soldr import cargo_command, rust_tool_command, self_build_env

SCRIPT_DIR = Path(__file__).parent.parent.resolve()
DYLINT_TOOLCHAIN = "nightly-2026-11-13"
DYLINT_COMPONENTS = ["llvm-tools-preview", "rust-src", "rustc-dev"]
# Dylint's late lints only see cfg-selected code, so a host-only pass misses
# the other operating systems' modules (#1740). One triple per OS is enough:
# ci/check_dylint_wiring.py rejects first-party cfg gates on anything but
# unix/windows/target_os, so every published triple of an OS selects the
# same source.
DYLINT_OS_TARGETS = {
    "linux": "x86_64-unknown-linux-gnu",
    "windows": "x86_64-pc-windows-msvc",
    "macos": "aarch64-apple-darwin",
}


def release_targets() -> list[str]:
    config = tomllib.loads((SCRIPT_DIR / "ci.toml").read_text(encoding="utf-8"))
    return [platform["target"] for platform in config["platforms"].values()]

# Late lints only see cfg-selected code too, so the default-feature pass misses
# every feature-gated product surface (#1967). This pass selects them all;
# ci/check_dylint_wiring.py rejects a workspace feature in neither list.
DYLINT_PRODUCT_FEATURES = [
    "zccache/zccache-bin",
    "zccache/daemon-bin",
    "zccache/download-bin",
    "zccache/download-daemon-bin",
    "zccache/fingerprint-bin",
    "zccache/stamp-bin",
    "zccache/ci-bin",
    "zccache/crash-tools",
    "zccache/mimalloc-allocator",
    "zccache/heap-profile",
    "zccache-cli/python",
]
DYLINT_EXCLUDED_FEATURES = {
    "zccache/test-support": "dev-only helpers, never shipped",
    "zccache-daemon-core/test-support": "dev-only helpers, never shipped",
    "zccache-artifact/test-support": "dev-only helpers, never shipped",
    "zccache/tokio-console": "diagnostic build; requires --cfg tokio_unstable",
    "zccache-daemon-core/tokio-console": "diagnostic build; requires --cfg tokio_unstable",
}
DYLINT_FEATURE_BASELINE = SCRIPT_DIR / "ci" / "dylint_feature_baseline.txt"
# clippy.yml's ZCCACHE_CLIPPY_FEATURES (guarded by ci/tests/test_lint.py):
# the selection that makes `--all-targets` compile the feature-gated tests.
CLIPPY_HOSTED_FEATURES = [
    "zccache/zccache-bin",
    "zccache/daemon-bin",
    "zccache/download-bin",
    "zccache/download-daemon-bin",
    "zccache/fingerprint-bin",
    "zccache/stamp-bin",
    "zccache/ci-bin",
    "zccache/crash-tools",
    "zccache/tokio-console",
    "zccache/test-support",
    "zccache/heap-profile",
    # The shipped product selection (#1967) not already above: one Clippy run
    # over the union replaces a separate product-feature pass.
    "zccache/mimalloc-allocator",
    "zccache-cli/python",
]
DYLINT_FIXTURE = SCRIPT_DIR / "ci" / "dylint-target-fixture"
DYLINT_FIXTURE_FINDING = "use zccache_core::path::NormalizedPath instead of std::path::PathBuf"
_DIAGNOSTIC = re.compile(r"(?:^|\s)warning: (.+)$")
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_LOCATION = re.compile(r"--> (\S+?):\d+:\d+")


def parse_feature_findings(output: str) -> Counter[tuple[str, str]]:
    """Count capped lint diagnostics by (source file, message)."""
    findings: Counter[tuple[str, str]] = Counter()
    message = None
    for line in _ANSI.sub("", output).splitlines():
        location = _LOCATION.search(line)
        if location and message is not None:
            findings[(location.group(1).replace("\\", "/"), message)] += 1
            message = None
            continue
        diagnostic = _DIAGNOSTIC.search(line)
        message = diagnostic.group(1).strip() if diagnostic else None
    return findings


def load_feature_baseline(path: Path) -> Counter[tuple[str, str]]:
    baseline: Counter[tuple[str, str]] = Counter()
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.strip() and not line.startswith("#"):
            count, file_path, message = line.split("\t", 2)
            baseline[(file_path, message)] = int(count)
    return baseline


def compare_feature_findings(
    findings: Counter[tuple[str, str]], baseline: Counter[tuple[str, str]]
) -> list[str]:
    """Ratchet: new findings fail, and fixed ones must leave the baseline."""
    errors = []
    for key in sorted(set(findings) | set(baseline)):
        found, allowed = findings[key], baseline[key]
        if found > allowed:
            errors.append(f"new ({found} > {allowed}): {key[0]}: {key[1]}")
        elif found < allowed:
            errors.append(f"fixed, shrink baseline ({found} < {allowed}): {key[0]}: {key[1]}")
    return errors


# Timeout policy is deny-level even while unrelated feature findings are
# ratcheted: a finding of these ban_unbounded_sync lints fails the product
# pass outright and never enters the baseline.
STRICT_PRODUCT_LINTS = frozenset({
    "ban_unbounded_sync",
    "ban_guard_across_await",
    "ban_sweep_under_exclusion",
})


def parse_json_findings(output: str) -> tuple[Counter[tuple[str, str]], list[str], bool]:
    """Read `--message-format=json` lines: (baseline findings, strict
    findings, whether any compiler message was seen). Prints each rendered
    diagnostic so the log reads like a human-format run."""
    findings: Counter[tuple[str, str]] = Counter()
    strict: list[str] = []
    seen = False
    # rustc's human emitter drops an exact repeat (same span and message);
    # the JSON stream does not, so dedupe the same way.
    emitted: set[tuple[object, ...]] = set()
    for line in output.splitlines():
        if not line.startswith("{"):
            if line.strip():
                print(line)
            continue
        try:
            record = json.loads(line)
        except ValueError:
            print(line)
            continue
        if record.get("reason") != "compiler-message":
            continue
        seen = True
        message = record.get("message") or {}
        if message.get("level") != "warning":
            if message.get("rendered"):
                print(message["rendered"], end="")
            continue
        spans = [s for s in message.get("spans") or () if s.get("is_primary")]
        if not spans:
            continue
        path = str(spans[0]["file_name"]).replace("\\", "/")
        code = (message.get("code") or {}).get("code")
        identity = (path, spans[0].get("line_start"), spans[0].get("column_start"),
                    code, message.get("message"))
        if identity in emitted:
            continue
        emitted.add(identity)
        if message.get("rendered"):
            print(message["rendered"], end="")
        if code in STRICT_PRODUCT_LINTS:
            strict.append(f"{path}: {message.get('message')} ({code})")
        else:
            findings[(path, str(message.get("message", "")).strip())] += 1
    return findings, strict, seen


def _prebuilt_library_dirs(libraries_root: Path, expected: set[str]) -> list[Path] | None:
    """Locate prebuilt Dylint release dirs for `expected` across both Dylint layouts.

    Supports both the legacy shared `<nightly-triple>/release` layout (Dylint
    6.2) and the per-library `<name>-<hash>/release` layout (Dylint 6.6 /
    soldr 0.9.68). When multiple hashed dirs exist for a library, chooses the
    most recently modified artifact.
    """
    if not libraries_root.is_dir():
        return None
    ensure_dylint_aliases()
    for toolchain_dir in sorted(libraries_root.iterdir()):
        if not toolchain_dir.is_dir() or not toolchain_dir.name.startswith(f"{DYLINT_TOOLCHAIN}-"):
            continue
        release_dir = toolchain_dir / "release"
        if not release_dir.is_dir():
            continue
        suffix = f"@{toolchain_dir.name}"
        built = {
            p.stem.removesuffix(suffix).removeprefix("lib")
            for p in release_dir.iterdir()
            if p.is_file()
            and p.suffix in {".dll", ".dylib", ".so"}
            and p.stem.endswith(suffix)
        }
        # The store entry is shared (soldr#4030) and may hold libraries some
        # other checkout built there; only the declared names count.
        if expected <= built:
            return [release_dir]

    marker = f"@{DYLINT_TOOLCHAIN}-"
    newest_by_name: dict[str, tuple[int, Path]] = {}
    for entry in sorted(libraries_root.iterdir()):
        if not entry.is_dir() or entry.name.startswith("."):
            continue
        release_dir = entry / "release"
        if not release_dir.is_dir():
            continue
        for artifact in release_dir.iterdir():
            if not artifact.is_file() or artifact.suffix not in {".dll", ".dylib", ".so"}:
                continue
            if marker not in artifact.stem:
                continue
            lib_name = artifact.stem.split("@", 1)[0].removeprefix("lib")
            if lib_name not in expected:
                continue
            mtime_ns = artifact.stat().st_mtime_ns
            previous = newest_by_name.get(lib_name)
            if previous is None or mtime_ns > previous[0]:
                newest_by_name[lib_name] = (mtime_ns, release_dir)
    if expected <= set(newest_by_name):
        return sorted({release_dir for _, release_dir in newest_by_name.values()})
    return None


def _prebuilt_workspace_dylint_dir(env: dict[str, str]) -> Path | str | None:
    """Return the prebuilt Dylint library path when every workspace library is ready."""
    configured = Path(env.get("CARGO_TARGET_DIR") or _env.get(EnvKey.CARGO_TARGET_DIR) or "target")
    base_target = configured if configured.is_absolute() else SCRIPT_DIR / configured
    dirs = _prebuilt_library_dirs(base_target / "dylint" / "libraries", set(dylint_library_names()))
    if not dirs:
        return None
    return dirs[0] if len(dirs) == 1 else os.pathsep.join(str(d) for d in dirs)


def resolve_lint_parallelism(check_count: int) -> int:
    """Compute bounded concurrency for parallel lint waves (mirrors soldr#4519)."""
    if check_count <= 1:
        return max(check_count, 1)
    raw = _env.get(EnvKey.SOLDR_LINT_PARALLELISM, "").strip()
    if raw.isdigit() and int(raw) > 0:
        return min(int(raw), check_count)
    cpus = os.cpu_count() or 4
    if cpus < 4:
        return 1
    return min(check_count, max(2, min(6, (cpus + 1) // 3)))


def _base_target_dir(env: dict[str, str]) -> Path:
    configured = env.get("CARGO_TARGET_DIR") or _env.get(EnvKey.CARGO_TARGET_DIR) or "target"
    path = Path(configured)
    return path if path.is_absolute() else SCRIPT_DIR / path


def _budgeted_env(base_env: dict[str, str], workers: int) -> dict[str, str]:
    """Copy `base_env` with bounded CARGO_BUILD_JOBS when running workers concurrently."""
    updated = dict(base_env)
    if (
        workers > 1
        and not base_env.get("CARGO_BUILD_JOBS", "").strip()
        and not base_env.get("SOLDR_JOBS", "").strip()
    ):
        cpus = os.cpu_count() or 4
        updated["CARGO_BUILD_JOBS"] = str(max(2, min(cpus, (cpus * 3 // 2) // workers)))
    return updated


def _isolated_target_env(
    base_env: dict[str, str],
    subdir: str,
    workers: int,
    *,
    base_root: Path | None = None,
) -> dict[str, str]:
    """Assign a disjoint CARGO_TARGET_DIR and bounded CARGO_BUILD_JOBS per worker."""
    target_root = base_root if base_root is not None else _base_target_dir(base_env)
    updated = _budgeted_env(base_env, workers)
    updated["CARGO_TARGET_DIR"] = str(target_root / "lint-targets" / subdir)
    return updated


def _run_to_output(
    command: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
) -> tuple[int, str]:
    """Run `command` capturing combined output via a temp file (PY-003).

    Falls back to reading `result.stdout` when unit tests monkeypatch
    `subprocess.run` and return a `CompletedProcess` with an in-memory string.
    """
    with tempfile.TemporaryFile() as out:
        result = subprocess.run(
            command,
            cwd=str(cwd),
            env=_env.child_env(env),
            stdin=subprocess.DEVNULL,
            stdout=out,
            stderr=subprocess.STDOUT,
        )
        if isinstance(result.stdout, str):
            return result.returncode, result.stdout
        out.seek(0)
        return result.returncode, out.read().decode("utf-8", errors="replace")


def _dylint_product_prefix(
    env: dict[str, str],
    prebuilt_dir: Path | str | None,
) -> tuple[dict[str, str], list[str]]:
    if prebuilt_dir is not None:
        capped = {
            **env,
            "DYLINT_RUSTFLAGS": "--cap-lints=warn",
            "DYLINT_LIBRARY_PATH": str(prebuilt_dir),
        }
        # Name the declared libraries: `--all` would load every library in
        # the shared store dir, including stale foreign ones (soldr#4030).
        libs = [arg for name in dylint_library_names() for arg in ("--lib", name)]
        prefix = [
            "soldr", "dylint", *libs, "--no-metadata", "--fail-on-no-libraries", "--",
        ]
        return capped, prefix
    return {**env, "DYLINT_RUSTFLAGS": "--cap-lints=warn"}, ["soldr", "dylint", "--all", "--"]


def _run_dylint_product_target(
    target: str | None,
    prefix: list[str],
    capped_env: dict[str, str],
) -> tuple[int, Counter[tuple[str, str]], list[str], str]:
    command = [
        *prefix,
        "--workspace", "--lib", "--bins",
        "--features", ",".join(DYLINT_PRODUCT_FEATURES),
        *(["--target", target] if target else []),
        "--message-format=json",
    ]
    run_env = capped_env
    output = ""
    found: Counter[tuple[str, str]] = Counter()
    strict: list[str] = []
    for _attempt in range(2):
        rc, output = _run_to_output(command, cwd=SCRIPT_DIR, env=_env.child_env(run_env))
        if rc != 0:
            return rc, Counter(), [], output
        found, strict, seen = parse_json_findings(output)
        if seen or run_env.get("SOLDR_VERDICTS") == "off":
            break
        # A soldr verdict hit prints no diagnostics, which would read as
        # every finding fixed. Cargo replays its cached diagnostics, so a
        # verdict-off rerun on the same target dir is cheap.
        run_env = {**capped_env, "SOLDR_VERDICTS": "off"}
    return 0, found, strict, output


def dylint_product_pass(env: dict[str, str], targets: list[str | None]) -> int:
    """Lint product features per OS against the shrinking baseline.

    One capped run per OS: capping lints to warnings on workspace crates
    keeps one crate's findings from hiding its dependents, and the JSON lint
    codes separate the deny-level timeout lints (STRICT_PRODUCT_LINTS) from
    the ratcheted ones, so no second strict build is needed. A key's count is
    its maximum across OSes.

    When prebuilt Dylint libraries are ready, runs all OS targets in parallel
    with disjoint `CARGO_TARGET_DIR`s (soldr#4519). Otherwise warms the
    libraries on the first target once, then fans out the remaining targets in
    parallel with `DYLINT_LIBRARY_PATH` so libraries are never rebuilt per OS.
    """
    if not targets:
        return 0
    prebuilt_dir = _prebuilt_workspace_dylint_dir(env)
    findings: Counter[tuple[str, str]] = Counter()
    remaining = list(targets)

    if prebuilt_dir is None:
        first = remaining.pop(0)
        capped, prefix = _dylint_product_prefix(env, None)
        rc, found, strict, output = _run_dylint_product_target(first, prefix, capped)
        if rc != 0:
            print(output)
            return rc
        if strict:
            for line in strict:
                print(f"dylint product features: deny-level finding: {line}", file=sys.stderr)
            return 1
        findings |= found
        if remaining:
            prebuilt_dir = _prebuilt_workspace_dylint_dir(env)

    if remaining:
        capped, prefix = _dylint_product_prefix(env, prebuilt_dir)
        workers = resolve_lint_parallelism(len(remaining))
        if workers <= 1 or len(remaining) == 1:
            for target in remaining:
                target_env = (
                    _isolated_target_env(capped, f"dylint-product-{target}", 1)
                    if (prebuilt_dir is not None and target is not None)
                    else capped
                )
                rc, found, strict, output = _run_dylint_product_target(target, prefix, target_env)
                if rc != 0:
                    print(output)
                    return rc
                if strict:
                    for line in strict:
                        print(f"dylint product features: deny-level finding: {line}", file=sys.stderr)
                    return 1
                findings |= found
        else:
            results_by_idx: dict[int, tuple[int, Counter[tuple[str, str]], list[str], str]] = {}
            with ThreadPoolExecutor(max_workers=workers) as pool:
                future_to_idx = {}
                for idx, target in enumerate(remaining):
                    # Keep the host OS pass on the warm default target dir
                    # (target/dylint/target/<nightly>/, disjoint from Clippy's
                    # target/debug/) and isolate only cross-OS targets (#4519).
                    target_env = (
                        _budgeted_env(capped, workers)
                        if target is None
                        else _isolated_target_env(
                            capped, f"dylint-product-{target}", workers
                        )
                    )
                    future = pool.submit(_run_dylint_product_target, target, prefix, target_env)
                    future_to_idx[future] = idx
                for future in as_completed(future_to_idx):
                    results_by_idx[future_to_idx[future]] = future.result()
            for idx in range(len(remaining)):
                rc, found, strict, output = results_by_idx[idx]
                if rc != 0:
                    print(output)
                    return rc
                if strict:
                    for line in strict:
                        print(f"dylint product features: deny-level finding: {line}", file=sys.stderr)
                    return 1
                findings |= found

    errors = compare_feature_findings(
        findings, load_feature_baseline(DYLINT_FEATURE_BASELINE)
    )
    for error in errors:
        print(f"dylint product features: {error}", file=sys.stderr)
    return 1 if errors else 0


def dylint_manifests() -> list[str]:
    """Return every standalone Dylint library manifest in stable order."""
    return [
        path.relative_to(SCRIPT_DIR).as_posix()
        for path in sorted((SCRIPT_DIR / "dylints").glob("*/Cargo.toml"))
    ]


def dylint_library_names() -> list[str]:
    """Return the package name of every declared Dylint library, sorted."""
    names = []
    for manifest in dylint_manifests():
        with open(SCRIPT_DIR / manifest, "rb") as handle:
            names.append(tomllib.load(handle)["package"]["name"])
    return sorted(names)


def is_soldr_cargo_command(cmd):
    return (
        len(cmd) >= 2
        and Path(cmd[0]).name.startswith("soldr")
        and cmd[1] == "cargo"
    )


def run_cmd(cmd, *, env_overrides=None):
    """Run a command rooted at the project directory."""
    env = self_build_env() if is_soldr_cargo_command(cmd) else clean_env()
    return subprocess.run(
        cmd,
        text=True,
        encoding="utf-8",
        errors="replace",
        cwd=str(SCRIPT_DIR),
        env=_env.child_env(env, values=env_overrides),
    )


def run_cmd_capture(cmd):
    """Run a command rooted at the project directory and capture output."""
    env = self_build_env() if is_soldr_cargo_command(cmd) else clean_env()
    return subprocess.run(
        cmd,
        text=True,
        encoding="utf-8",
        errors="replace",
        cwd=str(SCRIPT_DIR),
        env=_env.child_env(env),
        capture_output=True,
    )


def dylint_env():
    """Run cargo-dylint through rustup's shim with the pinned nightly selected.

    Dylint deliberately removes ``RUSTUP_TOOLCHAIN`` before building its
    temporary driver crate. The child ``cargo`` must therefore be rustup's
    shim, which rehydrates the variable from that crate's ``rust-toolchain``
    file. A direct toolchain ``cargo`` binary cannot do that, and the Soldr
    front-door shim would route the nested build back through the host wrapper.
    """
    env = self_build_env()
    env["RUSTUP_TOOLCHAIN"] = DYLINT_TOOLCHAIN
    rustup = which("rustup")
    if rustup is None:
        raise FileNotFoundError("rustup is required for workspace dylint")
    rustup_shim_dir = str(Path(rustup).parent)
    env["PATH"] = os.pathsep.join([rustup_shim_dir, env.get("PATH", "")])
    return env


def dylint_command() -> list[str]:
    """Run the Dylint executable while preserving its Cargo subcommand argv."""
    executable = which("cargo-dylint")
    if executable is None:
        raise FileNotFoundError("cargo-dylint is required for workspace linting")
    # The standalone executable parses the same argv shape as the Cargo plugin.
    # Keep the subcommand: without it, Clap delegates `--all` to Cargo itself.
    return [executable, "dylint", "--all", "--workspace"]


def ensure_dylint_aliases():
    """Create cargo-dylint's expected `name@toolchain` aliases when missing."""
    configured_target = Path(_env.get(EnvKey.CARGO_TARGET_DIR, "target"))
    target_dir = (
        configured_target
        if configured_target.is_absolute()
        else SCRIPT_DIR / configured_target
    )
    libraries_root = target_dir / "dylint" / "libraries"
    if not libraries_root.is_dir():
        return False

    created = False
    for toolchain_dir in libraries_root.iterdir():
        if not toolchain_dir.is_dir():
            continue
        # Only legacy `<nightly-triple>/release` directories name the toolchain
        # on the parent dir; Dylint 6.6's `<lib>-<hash>/release` directories
        # already contain `@<nightly-triple>` artifacts from `dylint-link`.
        if not toolchain_dir.name.startswith("nightly-"):
            continue
        release_dir = toolchain_dir / "release"
        if not release_dir.is_dir():
            continue
        for library in release_dir.iterdir():
            if not library.is_file():
                continue
            if library.suffix not in {".dll", ".dylib", ".so"}:
                continue
            if "@" in library.stem:
                continue
            alias = library.with_name(
                f"{library.stem}@{toolchain_dir.name}{library.suffix}"
            )
            if alias.exists() and filecmp.cmp(library, alias, shallow=False):
                continue
            shutil.copy2(library, alias)
            created = True
    return created


def ensure_dylint_components():
    """Install the Rust components required to build the workspace dylint."""
    if which("rustup") is None:
        print(
            "rustup is required for workspace dylint setup.",
            file=sys.stderr,
        )
        return 1

    result = run_cmd_capture([
        "rustup", "component", "list",
        "--toolchain", DYLINT_TOOLCHAIN,
        "--installed",
    ])
    if result.returncode != 0:
        sys.stdout.write(result.stdout)
        sys.stderr.write(result.stderr)
        return result.returncode

    installed = result.stdout.splitlines()
    missing = []
    for component in DYLINT_COMPONENTS:
        installed_name = component.removesuffix("-preview")
        if not any(
            line == installed_name or line.startswith(f"{installed_name}-")
            for line in installed
        ):
            missing.append(component)
    if not missing:
        return 0

    print(
        "Installing missing Rust components for dylint: "
        + ", ".join(missing),
        file=sys.stderr,
    )
    result = run_cmd([
        "rustup", "component", "add",
        "--toolchain", DYLINT_TOOLCHAIN,
        *missing,
    ])
    return result.returncode


def skip_dylint_on_windows():
    # Retained as a routing seam for callers and tests; every native host now
    # runs the custom late lint, including Windows.
    return False


def dylint_cross_targets() -> list[str]:
    """Return the OS target triples the native host pass does not select."""
    host = {"win32": "windows", "darwin": "macos"}.get(sys.platform, "linux")
    return [
        target for os_name, target in DYLINT_OS_TARGETS.items() if os_name != host
    ]


def lint_dylint_only(pass_name: str = "all", *, all_platforms: bool = False):
    """Run the pinned, published Dylint toolchain for every supported OS.

    The native host pass runs first, then one cross-target check per other
    OS. Cross checks never link target code; only build scripts and proc
    macros link, for the host. CI can run default and product selections
    concurrently; the ordinary local entry point still runs both (#2202).
    """
    if which("soldr") is None:
        print("soldr is required for Dylint; install it globally", file=sys.stderr)
        return 1
    env = self_build_env()
    env.pop("RUSTFLAGS", None)  # Preserve each lint crate's dylint-link config.
    env.pop("RUSTUP_TOOLCHAIN", None)  # setup-soldr exports stable for CI.
    if env.get("SOLDR_DYLINT_CONFIGURED_TOOLCHAIN"):
        # setup-soldr (dylint: true) already configured the pinned toolchain.
        # SOLDR_DYLINT_TOOLCHAIN is soldr's *nested-scope* marker: setting it
        # here made every `soldr dylint` look recursive, so soldr never wrote
        # the success marker and setup-soldr skipped both Dylint cache saves.
        env.pop("SOLDR_DYLINT_TOOLCHAIN", None)
    else:
        env["SOLDR_DYLINT_TOOLCHAIN"] = DYLINT_TOOLCHAIN
    env["SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS"] = "1"
    workspace = ["soldr", "dylint", "--all", "--", "--workspace", "--lib", "--bins"]
    cross_targets = dylint_cross_targets()
    if all_platforms:
        cross_targets = release_targets()
    commands = [["soldr", "dylint", "prepare"]]
    # `cross`: `soldr lint`'s built-in Dylint step already ran the host pass.
    if pass_name not in ("product", "cross"):
        commands.append(workspace)
    commands.append([
        "soldr", "rustup", "target", "add",
        "--toolchain", DYLINT_TOOLCHAIN, *cross_targets,
    ])
    if pass_name == "product":
        # zccache#2433: `soldr lint` no longer runs a duplicate default-feature
        # Linux Dylint pass ahead of `--ci-extras`. Warm/rebuild all declared
        # `.so` libraries once via `soldr dylint list --all` (0.15s warm) so
        # `dylint_product_pass` can fan out Linux, Windows, and macOS in
        # parallel without running a redundant Linux lint pass.
        commands.append(["soldr", "dylint", "list", "--all"])
    if pass_name != "product":
        commands.extend([*workspace, "--target", target] for target in cross_targets)
    for command in commands:
        result = subprocess.run(
            command,
            text=True,
            encoding="utf-8",
            errors="replace",
            cwd=str(SCRIPT_DIR),
            env=_env.child_env(env),
        )
        if result.returncode != 0:
            return result.returncode
    if pass_name in ("default", "cross"):
        return 0
    if cross_targets:
        # Pre-install cross targets on the workspace's active toolchain once
        # serially before `dylint_product_pass` fans out across OS targets in
        # parallel: `cargo-dylint` re-enters soldr's cargo front door, which
        # ensures targets against `rust-toolchain.toml`, and concurrent
        # `rustup target add` runs race `multirust-config.toml` writes and
        # leave orphaned `rust-std` rlibs that fail `Dylint (fixture)`.
        active_targets = subprocess.run(
            ["soldr", "rustup", "target", "add", *cross_targets],
            text=True,
            encoding="utf-8",
            errors="replace",
            cwd=str(SCRIPT_DIR),
            env=_env.child_env(env),
        )
        if active_targets.returncode != 0:
            return active_targets.returncode
    return dylint_product_pass(env, [None, *cross_targets])


def dylint_tool_env() -> dict[str, str]:
    """The environment `lint_dylint_only` gives `soldr dylint`."""
    env = self_build_env()
    env.pop("RUSTFLAGS", None)
    env.pop("RUSTUP_TOOLCHAIN", None)
    if env.get("SOLDR_DYLINT_CONFIGURED_TOOLCHAIN"):
        env.pop("SOLDR_DYLINT_TOOLCHAIN", None)
    else:
        env["SOLDR_DYLINT_TOOLCHAIN"] = DYLINT_TOOLCHAIN
    env["SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS"] = "1"
    return env


def _prebuilt_fixture_library_dir(env: dict[str, str]) -> Path | None:
    """Return the prebuilt Dylint library dir when `ban_std_pathbuf` is already built.

    Reusing the library built by `soldr dylint list --all` / product Dylint
    avoids recompiling 230+ dependencies into the fixture's separate workspace
    target directory (~4-5 min saved per cold CI run).
    """
    configured = Path(env.get("CARGO_TARGET_DIR") or _env.get(EnvKey.CARGO_TARGET_DIR) or "target")
    base_target = configured if configured.is_absolute() else SCRIPT_DIR / configured
    dirs = _prebuilt_library_dirs(base_target / "dylint" / "libraries", {"ban_std_pathbuf"})
    return dirs[0] if dirs else None


def _run_dylint_fixture_target(
    base: list[str],
    target: str,
    env: dict[str, str],
) -> tuple[str, int, str]:
    rc, negative_out = _run_to_output(
        [*base, "--features", "violate", "--target", target],
        cwd=DYLINT_FIXTURE,
        env=_env.child_env(env),
    )
    if rc == 0 or DYLINT_FIXTURE_FINDING not in negative_out:
        return (
            target,
            1,
            f"{negative_out}\ndylint fixture: {target}: violating build did not report the finding",
        )
    pos_rc, pos_out = _run_to_output(
        [*base, "--target", target],
        cwd=DYLINT_FIXTURE,
        env=_env.child_env(env),
    )
    return target, pos_rc, f"{negative_out}\n{pos_out}" if pos_out else negative_out


def lint_dylint_fixture() -> int:
    """Prove custom-lint selection for every OS (ci.yml `dylint` job).

    A violating fixture build must fail with the lint's finding for each OS
    triple and a clean one must pass, so a Dylint run that silently loads no
    library can never read as green.
    """
    env = dylint_tool_env()
    prebuilt_dir = _prebuilt_fixture_library_dir(env)
    if prebuilt_dir is not None:
        env = {**env, "DYLINT_LIBRARY_PATH": str(prebuilt_dir)}
        base = [
            "soldr", "dylint", "--lib", "ban_std_pathbuf",
            "--no-metadata", "--fail-on-no-libraries", "--",
        ]
    else:
        base = ["soldr", "dylint", "--all", "--"]
    # Keep the tiny 6-check fixture proof serial (~5s total): running cross-OS
    # `soldr dylint` calls concurrently in the fixture can race `rustup target
    # add` on the nightly toolchain's rust-std component.
    for target in DYLINT_OS_TARGETS.values():
        _, rc, output = _run_dylint_fixture_target(base, target, env)
        if output:
            print(output)
        if rc != 0:
            return rc
    return 0


def _dylint_cargo_shim(env: dict[str, str]) -> Path:
    """A `cargo` that re-enters soldr on the pinned nightly (ci.yml shim).

    Dylint's UI tests build their driver crate through whatever `cargo` is on
    PATH; this one pins the nightly and routes the build through soldr.
    """
    shim_dir = SCRIPT_DIR / "target" / "dylint-cargo-shim"
    shim_dir.mkdir(parents=True, exist_ok=True)
    shim = shim_dir / "cargo"
    shim.write_text(
        "#!/usr/bin/env bash\n"
        "unset IN_SOLDR_PID\n"
        f"export RUSTUP_TOOLCHAIN={DYLINT_TOOLCHAIN}\n"
        f'exec soldr rustup run {DYLINT_TOOLCHAIN} cargo "$@"\n',
        encoding="utf-8",
    )
    shim.chmod(0o755)
    env["PATH"] = os.pathsep.join([str(shim_dir), env.get("PATH", "")])
    return shim_dir


def _dylint_source_files_by_edition() -> dict[str, list[str]]:
    """Collect Rust sources for every standalone Dylint crate, grouped by edition."""
    by_edition: dict[str, list[str]] = {}
    for manifest in dylint_manifests():
        manifest_path = SCRIPT_DIR / manifest
        data = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        edition = str((data.get("package") or {}).get("edition") or "2021")
        crate_dir = manifest_path.parent
        files = by_edition.setdefault(edition, [])
        for subdir in ("src", "tests", "benches"):
            root = crate_dir / subdir
            if root.is_dir():
                files.extend(
                    p.relative_to(SCRIPT_DIR).as_posix()
                    for p in sorted(root.rglob("*.rs"))
                )
        build_rs = crate_dir / "build.rs"
        if build_rs.is_file():
            files.append(build_rs.relative_to(SCRIPT_DIR).as_posix())
    return by_edition


def _resolve_rustfmt_command() -> list[str]:
    """Return a direct rustfmt command that does not re-enter `soldr` under strict guard.

    `format_dylint_libraries` runs inside `soldr lint`'s `extra` commands where
    `IN_SOLDR_PID` is set and `soldr rustfmt` is rejected by
    `SOLDR_REENTRANCY_GUARD=strict`. Resolving the toolchain's `rustfmt` binary
    via `rustup which rustfmt` bypasses `soldr` re-entrancy while using the exact
    pinned toolchain formatter.
    """
    rustup = which("rustup")
    if rustup is not None:
        probe = subprocess.run(
            [rustup, "which", "rustfmt"],
            text=True,
            encoding="utf-8",
            errors="replace",
            capture_output=True,
            cwd=str(SCRIPT_DIR),
            env=_env.child_env(self_build_env()),
        )
        candidate = probe.stdout.strip()
        if probe.returncode == 0 and candidate and Path(candidate).is_file():
            return [candidate]
    return rust_tool_command("rustfmt")


def format_dylint_libraries() -> int:
    """Check formatting of every standalone Dylint library in one rustfmt call per edition.

    Replaces 17 serial `soldr cargo fmt --manifest-path` invocations (~317s on
    CI) with a single `rustfmt --edition <ed> --check` invocation (<1s).
    """
    by_edition = _dylint_source_files_by_edition()
    rustfmt_cmd = _resolve_rustfmt_command()
    for edition, files in sorted(by_edition.items()):
        if not files:
            continue
        result = run_cmd(
            [*rustfmt_cmd, "--edition", edition, "--check", *files],
            env_overrides={EnvKey.SOLDR_VERDICTS: "off"},
        )
        if result.returncode != 0:
            print(
                f"Dylint library formatting issues found (edition {edition}).",
                file=sys.stderr,
            )
            return result.returncode
    return 0


def lint_dylint_libraries(*, compile_only: bool = False) -> int:
    """Build or run the test binaries for each standalone lint library."""
    if sys.platform == "win32":
        print("dylint library tests need a POSIX shell for the Cargo shim", file=sys.stderr)
        return 1
    env = dylint_tool_env()
    env.pop("SOLDR_DYLINT_TOOLCHAIN", None)
    # dylint_testing looks the driver up by the bare nightly name under
    # DYLINT_DRIVER_PATH and otherwise builds dylint_driver from a git
    # checkout. `soldr dylint prepare` fills this lane-owned root.
    drivers = SCRIPT_DIR / "target" / "dylint-drivers"
    drivers.mkdir(parents=True, exist_ok=True)
    env["DYLINT_DRIVER_PATH"] = str(drivers)
    prepare = subprocess.run(
        ["soldr", "dylint", "prepare"],
        text=True,
        encoding="utf-8",
        errors="replace",
        cwd=str(SCRIPT_DIR),
        env=_env.child_env(env, values={EnvKey.SOLDR_DYLINT_TOOLCHAIN: DYLINT_TOOLCHAIN}),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    if prepare.returncode != 0:
        print(prepare.stdout)
        return prepare.returncode
    marker = "soldr: dylint prepare: tool bin dir "
    tool_dirs = [
        line.split(marker, 1)[1].strip()
        for line in prepare.stdout.splitlines()
        if marker in line
    ]
    env["PATH"] = os.pathsep.join([*tool_dirs, env.get("PATH", "")])
    _dylint_cargo_shim(env)
    rustc = run_cmd_capture(
        ["soldr", "rustup", "which", "--toolchain", DYLINT_TOOLCHAIN, "rustc"]
    )
    if rustc.returncode != 0:
        sys.stderr.write(rustc.stderr)
        return rustc.returncode
    env["RUSTC"] = rustc.stdout.strip()
    env["RUSTUP_TOOLCHAIN"] = DYLINT_TOOLCHAIN
    env["CARGO_TARGET_DIR"] = str(SCRIPT_DIR / "target" / "dylint-library-tests")
    command = ["soldr", "rustup", "run", DYLINT_TOOLCHAIN, "cargo", "test"]
    if compile_only:
        command.append("--no-run")
    for manifest in dylint_manifests():
        result = subprocess.run(
            command,
            cwd=str(SCRIPT_DIR / Path(manifest).parent),
            env=_env.child_env(env),
        )
        if result.returncode != 0:
            print(f"Dylint library tests failed: {manifest}", file=sys.stderr)
            return result.returncode
    return 0


def detect_crate(file_path):
    """Extract crate name from a file path under crates/."""
    normalized = file_path.replace("\\", "/")
    if "crates/" in normalized:
        parts = normalized.split("crates/")
        if len(parts) > 1:
            crate_dir = parts[1].split("/")[0]
            if crate_dir:
                return crate_dir
    return None


def lint_single_file(file_path):
    """Lint a single .rs file: rustfmt + per-crate clippy."""
    file_path = os.path.abspath(file_path)

    if not file_path.endswith(".rs"):
        print(f"Skipping non-Rust file: {file_path}", file=sys.stderr)
        return 0

    if not os.path.isfile(file_path):
        print(f"File not found: {file_path}", file=sys.stderr)
        return 1

    result = run_cmd(rust_tool_command("rustfmt", file_path))
    if result.returncode != 0:
        return result.returncode

    crate = detect_crate(file_path)
    cmd = cargo_command("clippy")
    if crate:
        cmd += ["-p", crate]
    else:
        cmd += ["--workspace"]
    cmd += ["--all-targets", "--", "-D", "warnings"]

    result = run_cmd(cmd)
    return result.returncode


def lint_clippy_only() -> int:
    """Check both default and shipped feature selections through one owner."""
    for features in ([], ["--features", ",".join(CLIPPY_HOSTED_FEATURES)]):
        result = run_cmd(cargo_command(
            "clippy", "--workspace", "--all-targets", *features,
            "--", "-D", "warnings",
        ))
        if result.returncode != 0:
            return result.returncode
    return 0


def lint_clippy_hosted(*, all_platforms: bool = False) -> int:
    """clippy.yml's Clippy job: hosted features, then spawn ownership.

    Runs independent passes concurrently with disjoint `CARGO_TARGET_DIR`s
    (soldr#4519) so the `--features test-support` spawn-ownership pass never
    thrashes the workspace hosted-feature Cargo fingerprint.
    """
    targets = [("--target", target) for target in release_targets()] if all_platforms else [()]
    passes = [
        (
            "workspace",
            ["--workspace", "--all-targets", "--features", ",".join(CLIPPY_HOSTED_FEATURES),
             "--", "-D", "warnings"],
        ),
        # #2027: crates/zccache-daemon-core/clippy.toml bans
        # kernal_api::SpawnSpec::new outside daemon::server::compiler_spawn.
        (
            "spawn-ownership",
            ["-p", "zccache-daemon-core", "--all-targets", "--features", "test-support",
             "--", "-A", "clippy::all", "-D", "clippy::disallowed_methods"],
        ),
    ]
    jobs: list[tuple[str, list[str]]] = []
    for pass_name, args in passes:
        for target_args in targets:
            suffix = f"{pass_name}-{target_args[1]}" if target_args else pass_name
            jobs.append((suffix, cargo_command("clippy", *target_args, *args)))

    workers = resolve_lint_parallelism(len(jobs))
    if workers <= 1:
        for _, cmd in jobs:
            result = run_cmd(cmd)
            if result.returncode != 0:
                return result.returncode
        return 0

    base_env = self_build_env()

    def _run_one(item: tuple[str, list[str]]) -> tuple[str, int, str]:
        suffix, cmd = item
        # Keep the host workspace Clippy pass on the warm default target dir
        # (reusing host artifacts from `soldr lint`), and isolate the
        # `--features test-support` spawn-ownership pass and cross targets.
        env = (
            _budgeted_env(base_env, workers)
            if suffix == "workspace"
            else _isolated_target_env(base_env, f"clippy-hosted-{suffix}", workers)
        )
        rc, output = _run_to_output(cmd, cwd=SCRIPT_DIR, env=_env.child_env(env))
        return suffix, rc, output

    results: dict[str, tuple[int, str]] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        future_to_suffix = {pool.submit(_run_one, job): job[0] for job in jobs}
        for future in as_completed(future_to_suffix):
            suffix, rc, output = future.result()
            results[suffix] = (rc, output)
    for suffix, _ in jobs:
        rc, output = results[suffix]
        if rc != 0:
            if output:
                print(output)
            return rc
    return 0


CI_EXTRAS: tuple[tuple[str, tuple[str, ...]], ...] = (
    (
        "Static checks (py-static + lint)",
        ("uv", "run", "--no-project", "--python", "3.13", "python", "-m", "ci.lint", "--static-checks"),
    ),
    (
        "Docs (rustdoc)",
        ("uv", "run", "--no-project", "--python", "3.13", "python", "-m", "ci.lint", "--docs"),
    ),
    (
        "Clippy (hosted + spawn ownership)",
        ("uv", "run", "--no-project", "python", "-m", "ci.lint", "--clippy-hosted"),
    ),
    (
        "Dylint (product)",
        ("uv", "run", "--no-project", "python", "-m", "ci.lint", "--dylint-only", "--pass", "product"),
    ),
    (
        "Dylint (fixture)",
        ("uv", "run", "--no-project", "python", "-m", "ci.lint", "--dylint-fixture"),
    ),
)


def lint_ci_extras() -> int:
    """Run all `[workspace.metadata.soldr.lint]` repo extras concurrently (soldr#4519).

    Independent tracks (static checks, rustdoc, hosted Clippy, and product
    Dylint -> fixture) run in parallel with disjoint `CARGO_TARGET_DIR`s so a
    13-CPU runner overlaps them instead of idling at ~1 CPU across a 40-minute
    serial chain.
    """
    base_env = _env.snapshot()
    base_root = _base_target_dir(base_env)
    waves: list[tuple[str, list[tuple[str, list[str], dict[str, str]]]]] = [
        (
            "Static checks",
            [(
                "Static checks",
                list(CI_EXTRAS[0][1]),
                _isolated_target_env(base_env, "static-checks", 4, base_root=base_root),
            )],
        ),
        (
            "Docs (rustdoc)",
            [(
                "Docs (rustdoc)",
                list(CI_EXTRAS[1][1]),
                _isolated_target_env(base_env, "docs", 4, base_root=base_root),
            )],
        ),
        (
            "Clippy (hosted)",
            [(
                "Clippy (hosted)",
                list(CI_EXTRAS[2][1]),
                {
                    **base_env,
                    # Bound inner fan-out so Clippy + Dylint don't oversubscribe RAM.
                    "SOLDR_LINT_PARALLELISM": _env.get(EnvKey.SOLDR_LINT_PARALLELISM) or "2",
                },
            )],
        ),
        (
            "Dylint (product + fixture)",
            [
                (
                    "Dylint (product)",
                    list(CI_EXTRAS[3][1]),
                    {
                        **base_env,
                        "SOLDR_LINT_PARALLELISM": _env.get(EnvKey.SOLDR_LINT_PARALLELISM) or "3",
                    },
                ),
                ("Dylint (fixture)", list(CI_EXTRAS[4][1]), base_env),
            ],
        ),
    ]

    workers = resolve_lint_parallelism(len(waves))

    def _run_wave(
        name: str,
        steps: list[tuple[str, list[str], dict[str, str]]],
    ) -> tuple[str, int, float, str]:
        start = time.monotonic()
        combined: list[str] = []
        for step_name, cmd, env in steps:
            rc, out = _run_to_output(cmd, cwd=SCRIPT_DIR, env=_env.child_env(env))
            if out:
                combined.append(out)
            if rc != 0:
                return f"{name} / {step_name}", rc, time.monotonic() - start, "\n".join(combined)
        return name, 0, time.monotonic() - start, "\n".join(combined)

    start_all = time.monotonic()
    outcomes: dict[int, tuple[str, int, float, str]] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        future_to_idx = {
            pool.submit(_run_wave, name, steps): idx
            for idx, (name, steps) in enumerate(waves)
        }
        for future in as_completed(future_to_idx):
            idx = future_to_idx[future]
            label, rc, secs, output = future.result()
            outcomes[idx] = (label, rc, secs, output)
            status = "ok  " if rc == 0 else "FAIL"
            print(f"{status} {secs:6.1f}s  {label}", flush=True)

    failed = [outcomes[i] for i in range(len(waves)) if outcomes[i][1] != 0]
    for label, rc, _, output in failed:
        print(f"\n===== FAIL: {label} (exit {rc}) =====", flush=True)
        if output:
            print(output.rstrip()[-20000:], flush=True)
    total = time.monotonic() - start_all
    print(
        f"ci.lint --ci-extras: {len(waves) - len(failed)}/{len(waves)} waves passed in {total:.0f}s",
        flush=True,
    )
    return 1 if failed else 0


def lint_workspace():
    """Full workspace lint: fmt check, clippy, Dylint, and doc check."""
    result = run_cmd(cargo_command("fmt", "--all", "--check"))
    if result.returncode != 0:
        print("Formatting issues found. Run './lint --fix' to auto-fix.", file=sys.stderr)
        return result.returncode

    skip_dylint = skip_dylint_on_windows()
    if not skip_dylint:
        for dylint_manifest in (
            "dylints/ban_std_pathbuf/Cargo.toml",
            "dylints/ban_unrooted_tempdir/Cargo.toml",
            "dylints/ban_tmp_literal/Cargo.toml",
            "dylints/ban_raw_subprocess_in_daemon/Cargo.toml",
            "dylints/ban_legacy_artifact_path/Cargo.toml",
            "dylints/ban_normalized_path_deref_containment/Cargo.toml",
            "dylints/ban_dashmap_guard_across_blocking/Cargo.toml",
            "dylints/ban_discarded_write_result/Cargo.toml",
            "dylints/ban_client_refusal_in_scan/Cargo.toml",
            "dylints/enforce_platform_boundary/Cargo.toml",
            "dylints/ban_registered_env_read/Cargo.toml",
            "dylints/ban_unbounded_sync/Cargo.toml",
            "dylints/ban_swallowed_child_stdio/Cargo.toml",
            "dylints/ban_raw_env_flag/Cargo.toml",
            "dylints/ban_raw_network_access/Cargo.toml",
            "dylints/ban_resident_artifact_publication/Cargo.toml",
            "dylints/ban_sweep_under_exclusion/Cargo.toml",
            "dylints/ban_db_open_in_loop/Cargo.toml",
        ):
            result = run_cmd(cargo_command(
                "fmt",
                "--manifest-path", dylint_manifest,
                "--all", "--check",
            ))
            if result.returncode != 0:
                print(
                    f"Dylint library formatting issues found in {dylint_manifest}.",
                    file=sys.stderr,
                )
                return result.returncode

    clippy_result = lint_clippy_only()
    if clippy_result != 0:
        return clippy_result

    if not skip_dylint:
        result = lint_dylint_only()
        if result != 0:
            return result

    env = self_build_env()
    env["RUSTDOCFLAGS"] = "-D warnings"
    result = subprocess.run(
        cargo_command("doc", "--workspace", "--no-deps"),
        text=True,
        encoding="utf-8",
        errors="replace",
        cwd=str(SCRIPT_DIR),
        env=_env.child_env(env),
    )
    return result.returncode


def main():
    try:
        validate_release_metadata()
    except ReleaseCheckError as e:
        print(str(e), file=sys.stderr)
        return 1

    # The kernal-api inventory guard (CI's "Check kernal-api migration
    # inventory" step) only parses TOML, so run it here too: a direct
    # running-process dependency (#1518) then fails `./lint` and the Stop
    # hook's `ci.lint --fix` before it ever reaches CI.
    inventory_errors = check_kernal_api_baseline.check()
    if inventory_errors:
        print("kernal-api migration inventory errors:", file=sys.stderr)
        print("\n".join(f"- {error}" for error in inventory_errors), file=sys.stderr)
        return 1

    args = sys.argv[1:]

    if (
        _env.get(EnvKey.ZCCACHE_LINT_SKIP_EXTRA) == "1"
        and args
        and args[0]
        in {
            "--ci-extras",
            "--clippy-hosted",
            "--dylint-only",
            "--dylint-fixture",
            "--static-checks",
            "--docs",
        }
    ):
        return 0

    if "--fix" in args:
        args.remove("--fix")
        result = run_cmd(cargo_command("fmt", "--all"))
        if result.returncode != 0:
            return result.returncode
        if not args:
            # Stop-hook case: --fix with no positional args.
            # Run only the declared clippy passes — do NOT fall through to
            # lint_workspace() below (which also runs clippy + dylint + doc)
            # otherwise clippy would run twice. See #139 fix 5.
            return lint_clippy_only()

    if args and args[0].endswith(".rs"):
        return lint_single_file(args[0])

    if args and args[0] == "--dylint-only":
        parser = argparse.ArgumentParser(description="Dylint for every OS")
        parser.add_argument("--dylint-only", action="store_true")
        parser.add_argument(
            "--pass", dest="pass_name",
            choices=("all", "default", "product", "cross"), default="all",
        )
        parser.add_argument("--all-platforms", action="store_true")
        options = parser.parse_args(args)
        if options.all_platforms:
            return lint_dylint_only(options.pass_name, all_platforms=True)
        return lint_dylint_only(options.pass_name)

    if args == ["--ci-extras"]:
        return lint_ci_extras()
    if args == ["--clippy-only"]:
        return lint_clippy_only()
    if args == ["--clippy-hosted"]:
        return lint_clippy_hosted()
    if args == ["--clippy-hosted", "--all-platforms"]:
        return lint_clippy_hosted(all_platforms=True)
    if args == ["--dylint-libraries"]:
        return format_dylint_libraries() or lint_dylint_libraries()
    if args == ["--dylint-libraries-format"]:
        return format_dylint_libraries()
    if args == ["--dylint-libraries-compile"]:
        return lint_dylint_libraries(compile_only=True)
    if args == ["--dylint-libraries-run"]:
        return lint_dylint_libraries()
    if args == ["--dylint-fixture"]:
        return lint_dylint_fixture()
    if args == ["--static-checks"]:
        from ci import local_gate

        return local_gate.main(["--lane", "py-static", "--lane", "lint"])
    if args == ["--docs"]:
        from ci import local_gate

        return local_gate.main(["--lane", "docs"])

    return lint_workspace()


if __name__ == "__main__":
    sys.exit(main())

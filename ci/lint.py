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
import tomllib
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from shutil import which

from ci import check_kernal_api_baseline
from ci.env import clean_env
from ci.release_checks import ReleaseCheckError, validate_release_metadata
from ci.soldr import cargo_command, rust_tool_command, self_build_env

SCRIPT_DIR = Path(__file__).parent.parent.resolve()
DYLINT_TOOLCHAIN = "nightly-2026-08-15"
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
STRICT_PRODUCT_LINTS = frozenset({"ban_unbounded_sync", "ban_guard_across_await"})


def parse_json_findings(
    output: str, *, emit: bool = True
) -> tuple[Counter[tuple[str, str]], list[str], bool]:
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
            if emit and line.strip():
                print(line)
            continue
        try:
            record = json.loads(line)
        except ValueError:
            if emit:
                print(line)
            continue
        if record.get("reason") != "compiler-message":
            continue
        seen = True
        message = record.get("message") or {}
        if message.get("level") != "warning":
            if emit and message.get("rendered"):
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
        if emit and message.get("rendered"):
            print(message["rendered"], end="")
        if code in STRICT_PRODUCT_LINTS:
            strict.append(f"{path}: {message.get('message')} ({code})")
        else:
            findings[(path, str(message.get("message", "")).strip())] += 1
    return findings, strict, seen


def _base_target_dir(env: dict[str, str]) -> Path:
    configured = Path(env.get("CARGO_TARGET_DIR") or os.environ.get("CARGO_TARGET_DIR") or "target")
    return configured if configured.is_absolute() else SCRIPT_DIR / configured


def _prebuilt_dylint_library_dir(env: dict[str, str]) -> Path | None:
    """Return the prebuilt Dylint library dir when every workspace library is ready.

    `soldr lint`'s built-in host Dylint step builds all libraries into
    `target/dylint/libraries/<toolchain>/release/`. Reusing that directory via
    `DYLINT_LIBRARY_PATH` + `--no-metadata --fail-on-no-libraries` lets cross
    and product OS passes run concurrently in separate target dirs without
    Cargo build-dir lock contention or redundant library builds.
    """
    base_target = _base_target_dir(env)
    libraries_root = base_target / "dylint" / "libraries"
    if not libraries_root.is_dir():
        return None
    ensure_dylint_aliases(base_target)
    expected = len(dylint_manifests())
    for toolchain_dir in sorted(libraries_root.iterdir()):
        if not toolchain_dir.is_dir() or not toolchain_dir.name.startswith(f"{DYLINT_TOOLCHAIN}-"):
            continue
        release_dir = toolchain_dir / "release"
        if not release_dir.is_dir():
            continue
        libs = [
            p
            for p in release_dir.iterdir()
            if p.is_file()
            and p.suffix in {".dll", ".dylib", ".so"}
            and f"@{toolchain_dir.name}" in p.stem
        ]
        if len(libs) >= expected:
            return release_dir
    return None


def _run_dylint_product_target(
    base_env: dict[str, str],
    target: str | None,
    prebuilt_dir: Path | None,
    base_target: Path,
) -> tuple[int, str, Counter[tuple[str, str]], list[str]]:
    if prebuilt_dir is not None:
        label = target or "host"
        capped = {
            **base_env,
            "DYLINT_RUSTFLAGS": "--cap-lints=warn",
            "DYLINT_LIBRARY_PATH": str(prebuilt_dir),
            "CARGO_TARGET_DIR": str(base_target / "dylint-par" / "product" / label),
        }
        prefix = ["soldr", "dylint", "--all", "--no-metadata", "--fail-on-no-libraries", "--"]
    else:
        capped = {**base_env, "DYLINT_RUSTFLAGS": "--cap-lints=warn"}
        prefix = ["soldr", "dylint", "--all", "--"]
    command = [
        *prefix,
        "--workspace", "--lib", "--bins",
        "--features", ",".join(DYLINT_PRODUCT_FEATURES),
        *(["--target", target] if target else []),
        "--message-format=json",
    ]
    run_env = capped
    for _attempt in range(2):
        result = subprocess.run(
            command,
            text=True,
            encoding="utf-8",
            errors="replace",
            cwd=str(SCRIPT_DIR),
            env=run_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        if result.returncode != 0:
            return result.returncode, result.stdout, Counter(), []
        # Defer stdout printing to the caller so parallel targets never interleave.
        found, strict, seen = parse_json_findings(result.stdout, emit=False)
        if seen or run_env.get("SOLDR_VERDICTS") == "off":
            return 0, result.stdout, found, strict
        # A soldr verdict hit prints no diagnostics, which would read as
        # every finding fixed. Cargo replays its cached diagnostics, so a
        # verdict-off rerun on the same target dir is cheap.
        run_env = {**capped, "SOLDR_VERDICTS": "off"}
    return 0, "", Counter(), []


def dylint_product_pass(env: dict[str, str], targets: list[str | None]) -> int:
    """Lint product features per OS against the shrinking baseline.

    One capped run per OS: capping lints to warnings on workspace crates
    keeps one crate's findings from hiding its dependents, and the JSON lint
    codes separate the deny-level timeout lints (STRICT_PRODUCT_LINTS) from
    the ratcheted ones, so no second strict build is needed. A key's count is
    its maximum across OSes.
    """
    prebuilt_dir = _prebuilt_dylint_library_dir(env) if len(targets) > 1 else None
    base_target = _base_target_dir(env)
    findings: Counter[tuple[str, str]] = Counter()
    if prebuilt_dir is not None and len(targets) > 1:
        with ThreadPoolExecutor(max_workers=len(targets)) as pool:
            futures = [
                pool.submit(_run_dylint_product_target, env, target, prebuilt_dir, base_target)
                for target in targets
            ]
            results = [future.result() for future in futures]
        for returncode, stdout, _found, _strict in results:
            if returncode != 0:
                print(stdout)
                return returncode
            found, strict, _seen = parse_json_findings(stdout)
            if strict:
                for line in strict:
                    print(f"dylint product features: deny-level finding: {line}", file=sys.stderr)
                return 1
            findings |= found
    else:
        for target in targets:
            returncode, stdout, _found, _strict = _run_dylint_product_target(
                env, target, None, base_target
            )
            if returncode != 0:
                print(stdout)
                return returncode
            found, strict, _seen = parse_json_findings(stdout)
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
        env={**env, **env_overrides} if env_overrides else env,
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
        env=env,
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


def ensure_dylint_aliases(target_dir: Path | None = None):
    """Create cargo-dylint's expected `name@toolchain` aliases when missing."""
    if target_dir is None:
        configured_target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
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
    if pass_name != "product":
        prebuilt_dir = _prebuilt_dylint_library_dir(env) if len(cross_targets) > 1 else None
        if prebuilt_dir is not None and len(cross_targets) > 1:
            base_target = _base_target_dir(env)

            def _run_cross_target(target: str) -> tuple[int, str]:
                worker_env = {
                    **env,
                    "DYLINT_LIBRARY_PATH": str(prebuilt_dir),
                    "CARGO_TARGET_DIR": str(base_target / "dylint-par" / "cross" / target),
                }
                cmd = [
                    "soldr", "dylint", "--all", "--no-metadata", "--fail-on-no-libraries",
                    "--", "--workspace", "--lib", "--bins", "--target", target,
                ]
                proc = subprocess.run(
                    cmd,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    cwd=str(SCRIPT_DIR),
                    env=worker_env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                )
                return proc.returncode, proc.stdout

            for command in commands:
                result = subprocess.run(
                    command,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    cwd=str(SCRIPT_DIR),
                    env=env,
                )
                if result.returncode != 0:
                    return result.returncode
            with ThreadPoolExecutor(max_workers=len(cross_targets)) as pool:
                futures = [pool.submit(_run_cross_target, target) for target in cross_targets]
                cross_results = [future.result() for future in futures]
            for returncode, stdout in cross_results:
                if stdout:
                    print(stdout, end="" if stdout.endswith("\n") else "\n")
                if returncode != 0:
                    return returncode
            commands = []
        else:
            commands.extend([*workspace, "--target", target] for target in cross_targets)
    for command in commands:
        result = subprocess.run(
            command,
            text=True,
            encoding="utf-8",
            errors="replace",
            cwd=str(SCRIPT_DIR),
            env=env,
        )
        if result.returncode != 0:
            return result.returncode
    if pass_name in ("default", "cross"):
        return 0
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


def lint_dylint_fixture() -> int:
    """Prove custom-lint selection for every OS (ci.yml `dylint` job).

    A violating fixture build must fail with the lint's finding for each OS
    triple and a clean one must pass, so a Dylint run that silently loads no
    library can never read as green.
    """
    env = dylint_tool_env()
    base = ["soldr", "dylint", "--all", "--"]
    for target in DYLINT_OS_TARGETS.values():
        negative = subprocess.run(
            [*base, "--features", "violate", "--target", target],
            text=True,
            encoding="utf-8",
            errors="replace",
            cwd=str(DYLINT_FIXTURE),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        print(negative.stdout)
        if negative.returncode == 0 or DYLINT_FIXTURE_FINDING not in negative.stdout:
            print(
                f"dylint fixture: {target}: violating build did not report the finding",
                file=sys.stderr,
            )
            return 1
        positive = subprocess.run(
            [*base, "--target", target], cwd=str(DYLINT_FIXTURE), env=env
        )
        if positive.returncode != 0:
            return positive.returncode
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


def format_dylint_libraries() -> int:
    for manifest in dylint_manifests():
        # These manifests are independent workspaces. Changed-member
        # selection can inject the root workspace's package names.
        result = run_cmd(
            cargo_command("fmt", "--manifest-path", manifest, "--all", "--check"),
            env_overrides={"SOLDR_VERDICTS": "off"},
        )
        if result.returncode != 0:
            print(f"Dylint library formatting issues found in {manifest}.", file=sys.stderr)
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
        env={**env, "SOLDR_DYLINT_TOOLCHAIN": DYLINT_TOOLCHAIN},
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
            env=env,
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
    """clippy.yml's Clippy job: hosted features, then spawn ownership."""
    targets = [("--target", target) for target in release_targets()] if all_platforms else [()]
    for args in (
        ["--workspace", "--all-targets", "--features", ",".join(CLIPPY_HOSTED_FEATURES),
         "--", "-D", "warnings"],
        # #2027: crates/zccache-daemon-core/clippy.toml bans
        # kernal_api::SpawnSpec::new outside daemon::server::compiler_spawn.
        ["-p", "zccache-daemon-core", "--all-targets", "--features", "test-support",
         "--", "-A", "clippy::all", "-D", "clippy::disallowed_methods"],
    ):
        for target_args in targets:
            result = run_cmd(cargo_command("clippy", *target_args, *args))
            if result.returncode != 0:
                return result.returncode
    return 0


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
        env=env,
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
        os.environ.get("ZCCACHE_LINT_SKIP_EXTRA") == "1"
        and args
        and args[0]
        in {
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

        return local_gate.main(["--lane", "py-static"]) or local_gate.main(
            ["--lane", "lint"]
        )
    if args == ["--docs"]:
        from ci import local_gate

        return local_gate.main(["--lane", "docs"])

    return lint_workspace()


if __name__ == "__main__":
    sys.exit(main())

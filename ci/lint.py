"""Run workspace linting exclusively through `soldr lint` with `zccache fp` caching.

Usage:
    ./lint                  # `soldr lint --check` with client-side `zccache fp` caching
    ./lint --no-cache       # bypass `zccache fp` cache (or set SOLDR_LINT_NO_CACHE=1)
    ./lint --fix            # auto-fix Rust + Python formatting via `soldr lint --fix`
    ./lint <file.rs>        # single-file rustfmt + per-crate clippy (no Dylint)
    ./lint --dylint-only    # Dylint for the host and every other OS target
    ./lint --dylint-only --pass default  # CI default-feature shard
    ./lint --dylint-only --pass product  # CI shipped-feature shard
    ./lint --dylint-only --pass combined  # Clippy + Dylint, one run per OS (CI)
    ./lint --clippy-only    # default and shipped-product clippy passes

`soldr lint` (Cargo.toml [workspace.metadata.soldr.lint]) is the sole lint
engine for BOTH Rust and Python (forge-ci/ci.yml#775). Warm lint target is
< 120s (~12s target); unchanged local runs hit `.cache/soldr-lint-fp.json`
via `zccache fp` in < 1s. Lint never runs under bosn.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import tomllib
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from shutil import which

from ci import check_kernal_api_baseline
from ci import typed_env as _env
from ci.env import clean_env
from ci.env_keys import EnvKey
from ci.lint_records import (
    CommandOutput,
    DylintPass,
    DylintTargetOutcome,
    EditionSources,
    FindingKey,
    LintCommand,
    LintStep,
    LintWave,
    ProductFindings,
    WaveOutcome,
    plan_dylint_pass,
)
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
DYLINT_FIXTURE_FINDING = (
    "use zccache_core::path::NormalizedPath instead of std::path::PathBuf"
)
_DIAGNOSTIC = re.compile(r"(?:^|\s)warning: (.+)$")
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_LOCATION = re.compile(r"--> (\S+?):\d+:\d+")


def parse_feature_findings(output: str) -> Counter[FindingKey]:
    """Count capped lint diagnostics by (source file, message)."""
    findings: Counter[FindingKey] = Counter()
    message = None
    for line in _ANSI.sub("", output).splitlines():
        location = _LOCATION.search(line)
        if location and message is not None:
            findings[FindingKey(location.group(1).replace("\\", "/"), message)] += 1
            message = None
            continue
        diagnostic = _DIAGNOSTIC.search(line)
        message = diagnostic.group(1).strip() if diagnostic else None
    return findings


def load_feature_baseline(path: Path) -> Counter[FindingKey]:
    baseline: Counter[FindingKey] = Counter()
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.strip() and not line.startswith("#"):
            count, file_path, message = line.split("\t", 2)
            baseline[FindingKey(file_path, message)] = int(count)
    return baseline


def compare_feature_findings(
    findings: Counter[FindingKey], baseline: Counter[FindingKey]
) -> list[str]:
    """Ratchet: new findings fail, and fixed ones must leave the baseline."""
    errors = []
    for key in sorted(set(findings) | set(baseline)):
        found, allowed = findings[key], baseline[key]
        if found > allowed:
            errors.append(f"new ({found} > {allowed}): {key.path}: {key.message}")
        elif found < allowed:
            errors.append(
                f"fixed, shrink baseline ({found} < {allowed}): {key.path}: {key.message}"
            )
    return errors


# Timeout policy is deny-level even while unrelated feature findings are
# ratcheted: a finding of these ban_unbounded_sync lints fails the product
# pass outright and never enters the baseline.
STRICT_PRODUCT_LINTS = frozenset(
    {
        "ban_std_pathbuf",
        "ban_unbounded_sync",
        "ban_guard_across_await",
        "ban_sweep_under_exclusion",
    }
)


def parse_json_findings(output: str) -> ProductFindings:
    """Read `--message-format=json` lines. Prints each rendered diagnostic so
    the log reads like a human-format run."""
    findings: Counter[FindingKey] = Counter()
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
        identity = (
            path,
            spans[0].get("line_start"),
            spans[0].get("column_start"),
            code,
            message.get("message"),
        )
        if identity in emitted:
            continue
        emitted.add(identity)
        if message.get("rendered"):
            print(message["rendered"], end="")
        if code in STRICT_PRODUCT_LINTS:
            strict.append(f"{path}: {message.get('message')} ({code})")
        else:
            findings[FindingKey(path, str(message.get("message", "")).strip())] += 1
    return ProductFindings(findings, strict, seen)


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
    configured = (
        env.get("CARGO_TARGET_DIR") or _env.get(EnvKey.CARGO_TARGET_DIR) or "target"
    )
    path = Path(configured)
    return path if path.is_absolute() else SCRIPT_DIR / path


def _isolated_target_env(
    base_env: dict[str, str],
    subdir: str,
    *,
    base_root: Path | None = None,
) -> dict[str, str]:
    """Isolate worker artifacts while Soldr schedules compiler processes."""
    target_root = base_root if base_root is not None else _base_target_dir(base_env)
    updated = dict(base_env)
    updated["CARGO_TARGET_DIR"] = str(target_root / "lint-targets" / subdir)
    return updated


def _run_to_output(
    command: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
) -> CommandOutput:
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
            return CommandOutput(result.returncode, result.stdout)
        out.seek(0)
        return CommandOutput(
            result.returncode, out.read().decode("utf-8", errors="replace")
        )


def _dylint_command_prefix(*, libraries_warm: bool = False) -> list[str]:
    """`soldr dylint` loading every library the workspace metadata declares.

    soldr and cargo-dylint resolve and build those libraries while soldr holds
    the library store's lock. Never read a path under `target/dylint/libraries`
    here and pass it on: soldr repoints that link and replaces store entries
    under that lock (zccache#2471). `--all` with metadata loads only declared
    libraries, not stale ones another checkout left in the shared store.
    """
    # After a successful library build, take Soldr's shared reader lock
    # instead of serializing every target behind an exclusive rebuild.
    command = ["soldr", "dylint", "--all", "--fail-on-no-libraries"]
    if libraries_warm:
        command.append("--no-build")
    return [*command, "--"]


def _run_dylint_product_target(
    target: str | None,
    prefix: list[str],
    capped_env: dict[str, str],
) -> DylintTargetOutcome:
    command = [
        *prefix,
        "--workspace",
        "--lib",
        "--bins",
        "--features",
        ",".join(DYLINT_PRODUCT_FEATURES),
        *(["--target", target] if target else []),
        "--message-format=json",
    ]
    run_env = capped_env
    output = ""
    found = ProductFindings(Counter(), [], seen=False)
    for _attempt in range(2):
        result = _run_to_output(command, cwd=SCRIPT_DIR, env=_env.child_env(run_env))
        output = result.output
        if result.rc != 0:
            return DylintTargetOutcome(result.rc, Counter(), [], output)
        found = parse_json_findings(output)
        if found.seen or run_env.get("SOLDR_VERDICTS") == "off":
            break
        # A soldr verdict hit prints no diagnostics, which would read as
        # every finding fixed. Cargo replays its cached diagnostics, so a
        # verdict-off rerun on the same target dir is cheap.
        run_env = {**capped_env, "SOLDR_VERDICTS": "off"}
    return DylintTargetOutcome(0, found.findings, found.strict, output)


def dylint_product_pass(
    env: dict[str, str],
    targets: list[str | None],
    *,
    libraries_warm: bool = False,
) -> int:
    """Lint product features per OS against the shrinking baseline.

    One capped run per OS: capping lints to warnings on workspace crates
    keeps one crate's findings from hiding its dependents, and the JSON lint
    codes separate the deny-level timeout lints (STRICT_PRODUCT_LINTS) from
    the ratcheted ones, so no second strict build is needed. A key's count is
    its maximum across OSes.

    When `libraries_warm` is True (e.g. `lint_dylint_only("product")` already
    ran `soldr dylint list --all` to warm/build every declared `.so`), every
    target fans out in a single parallel wave on disjoint `CARGO_TARGET_DIR`s
    instead of paying a serial host wave before cross-OS targets. Otherwise the
    first target runs alone to build the lint libraries before the rest fan out
    (soldr#4519).
    """
    if not targets:
        return 0
    capped = {**env, "DYLINT_RUSTFLAGS": "--cap-lints=warn"}
    prefix = _dylint_command_prefix(libraries_warm=libraries_warm)
    findings: Counter[FindingKey] = Counter()
    if libraries_warm and len(targets) > 1:
        remaining = list(targets)
    else:
        first, *remaining = targets
        res = _run_dylint_product_target(first, prefix, capped)
        if res.rc != 0:
            print(res.output)
            return res.rc
        if res.strict:
            for line in res.strict:
                print(
                    f"dylint product features: deny-level finding: {line}",
                    file=sys.stderr,
                )
            return 1
        findings |= res.findings

    if remaining:
        workers = resolve_lint_parallelism(len(remaining))
        if workers <= 1 or len(remaining) == 1:
            for target in remaining:
                target_env = (
                    _isolated_target_env(capped, f"dylint-product-{target}")
                    if target is not None
                    else capped
                )
                res = _run_dylint_product_target(target, prefix, target_env)
                if res.rc != 0:
                    print(res.output)
                    return res.rc
                if res.strict:
                    for line in res.strict:
                        print(
                            f"dylint product features: deny-level finding: {line}",
                            file=sys.stderr,
                        )
                    return 1
                findings |= res.findings
        else:
            results_by_idx: dict[int, DylintTargetOutcome] = {}
            with ThreadPoolExecutor(max_workers=workers) as pool:
                future_to_idx = {}
                for idx, target in enumerate(remaining):
                    # Keep the host OS pass on the warm default target dir
                    # (target/dylint/target/<nightly>/, disjoint from Clippy's
                    # target/debug/) and isolate only cross-OS targets (#4519).
                    target_env = (
                        dict(capped)
                        if target is None
                        else _isolated_target_env(capped, f"dylint-product-{target}")
                    )
                    future = pool.submit(
                        _run_dylint_product_target, target, prefix, target_env
                    )
                    future_to_idx[future] = idx
                for future in as_completed(future_to_idx):
                    results_by_idx[future_to_idx[future]] = future.result()
            for idx in range(len(remaining)):
                res = results_by_idx[idx]
                if res.rc != 0:
                    print(res.output)
                    return res.rc
                if res.strict:
                    for line in res.strict:
                        print(
                            f"dylint product features: deny-level finding: {line}",
                            file=sys.stderr,
                        )
                    return 1
                findings |= res.findings

    errors = compare_feature_findings(
        findings, load_feature_baseline(DYLINT_FEATURE_BASELINE)
    )
    for error in errors:
        print(f"dylint product features: {error}", file=sys.stderr)
    return 1 if errors else 0


def combined_lint_pass(env: dict[str, str]) -> int:
    """Run Clippy and every workspace Dylint library in one compiler per OS.

    `--with-clippy=lib,bins` (soldr 0.9.72) loads Clippy's lints beside the
    Dylint libraries: Clippy checks every target, the project lints only the
    library and binaries. Needs the libraries built already, so the targets can
    run side by side under soldr's shared library lock.
    """
    command = [  # ci-lint: allow GEN-039 this is a `soldr lint` extra
        "soldr",
        "cargo",
        "dylint",
        "--with-clippy=lib,bins",
        "--all",
        "--fail-on-no-libraries",
        "--no-build",
        "--",
        "--workspace",
        # One crate's finding must not hide another crate's.
        "--keep-going",
        "--all-targets",
        "--features",
        ",".join(CLIPPY_HOSTED_FEATURES),
    ]
    strict = {**env, "DYLINT_RUSTFLAGS": "-D warnings"}

    def run_target(target: str) -> CommandOutput:
        return _run_to_output(
            [*command, "--target", target],
            cwd=SCRIPT_DIR,
            env=_env.child_env(
                _isolated_target_env(strict, f"dylint-product-{target}")
            ),
        )

    targets = list(DYLINT_OS_TARGETS.values())
    with ThreadPoolExecutor(resolve_lint_parallelism(len(targets))) as pool:
        results = list(pool.map(run_target, targets))
    failed = [
        (target, result) for target, result in zip(targets, results) if result.rc != 0
    ]
    for target, result in failed:
        print(result.output)
        print(f"combined lint failed for {target}", file=sys.stderr)
    return failed[0][1].rc if failed else 0


def dylint_manifests() -> list[str]:
    """Return every standalone Dylint library manifest in stable order."""
    return [
        path.relative_to(SCRIPT_DIR).as_posix()
        for path in sorted((SCRIPT_DIR / "dylints").glob("*/Cargo.toml"))
    ]


def is_soldr_cargo_command(cmd):
    return len(cmd) >= 2 and Path(cmd[0]).name.startswith("soldr") and cmd[1] == "cargo"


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


def ensure_dylint_components():
    """Install the Rust components required to build the workspace dylint."""
    if which("rustup") is None:
        print(
            "rustup is required for workspace dylint setup.",
            file=sys.stderr,
        )
        return 1

    result = run_cmd_capture(
        [
            "rustup",
            "component",
            "list",
            "--toolchain",
            DYLINT_TOOLCHAIN,
            "--installed",
        ]
    )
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
        "Installing missing Rust components for dylint: " + ", ".join(missing),
        file=sys.stderr,
    )
    result = run_cmd(
        [
            "rustup",
            "component",
            "add",
            "--toolchain",
            DYLINT_TOOLCHAIN,
            *missing,
        ]
    )
    return result.returncode


def skip_dylint_on_windows():
    # Retained as a routing seam for callers and tests; every native host now
    # runs the custom late lint, including Windows.
    return False


def dylint_cross_targets() -> list[str]:
    """Return the OS target triples the native host pass does not select."""
    host = {"win32": "windows", "darwin": "macos"}.get(sys.platform, "linux")
    return [target for os_name, target in DYLINT_OS_TARGETS.items() if os_name != host]


def lint_dylint_only(
    selected: DylintPass = DylintPass.ALL, *, all_platforms: bool = False
):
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
    plan = plan_dylint_pass(selected)
    commands = [["soldr", "dylint", "prepare"]]
    if plan.host_default:
        commands.append(workspace)
    commands.append(
        [
            "soldr",
            "rustup",
            "target",
            "add",
            "--toolchain",
            DYLINT_TOOLCHAIN,
            *cross_targets,
        ]
    )
    if plan.warm_libraries:
        commands.append(["soldr", "dylint", "list", "--all"])
    if plan.cross_default:
        commands.extend([*workspace, "--target", target] for target in cross_targets)
    for command in commands:
        # A verdict can survive library eviction. Only the materialization
        # step needs to run unconditionally, keeping Cargo fingerprints.
        build = command == ["soldr", "dylint", "list", "--all"]
        overrides = {EnvKey.SOLDR_VERDICTS: "off"} if build else None
        result = subprocess.run(
            command,
            text=True,
            encoding="utf-8",
            errors="replace",
            cwd=str(SCRIPT_DIR),
            env=_env.child_env(env, values=overrides),
        )
        if result.returncode != 0:
            return result.returncode
    if not (plan.product_ratchet or plan.combined):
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
    if plan.combined:
        return combined_lint_pass(env)
    if plan.warm_libraries:
        return dylint_product_pass(
            env,
            [*cross_targets] if all_platforms else [None, *cross_targets],
            libraries_warm=True,
        )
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


def parse_dylint_version(manifest: str) -> str:
    """The exact Dylint version a lint library's Cargo.toml pins."""
    pin = tomllib.loads(manifest)["dev-dependencies"]["dylint_testing"]
    return str(pin).removeprefix("=")


def soldr_dylint_drivers(env: dict[str, str]) -> Path:
    """Soldr's driver directory for the Dylint version the libraries pin.

    Soldr documents it as `<soldr root>/dylint/drivers/v<cargo-dylint version>`.
    """
    version = parse_dylint_version(
        (SCRIPT_DIR / dylint_manifests()[0]).read_text(encoding="utf-8")
    )
    configured = env.get("SOLDR_CACHE_DIR")
    root = Path(configured) if configured else Path.home() / ".soldr"
    return root / "dylint" / "drivers" / f"v{version}"


def _run_dylint_fixture_target(
    base: list[str],
    target: str,
    env: dict[str, str],
) -> CommandOutput:
    negative = _run_to_output(
        [*base, "--features", "violate", "--target", target],
        cwd=DYLINT_FIXTURE,
        env=_env.child_env(env),
    )
    if negative.rc == 0 or DYLINT_FIXTURE_FINDING not in negative.output:
        return CommandOutput(
            1,
            f"{negative.output}\ndylint fixture: {target}: violating build did not report the finding",
        )
    positive = _run_to_output(
        [*base, "--target", target],
        cwd=DYLINT_FIXTURE,
        env=_env.child_env(env),
    )
    return CommandOutput(
        positive.rc,
        f"{negative.output}\n{positive.output}" if positive.output else negative.output,
    )


def lint_dylint_fixture() -> int:
    """Prove custom-lint selection for every OS (ci.yml `dylint` job).

    A violating fixture build must fail with the lint's finding for each OS
    triple and a clean one must pass, so a Dylint run that silently loads no
    library can never read as green.
    """
    env = dylint_tool_env()
    base = _dylint_command_prefix()
    targets = list(DYLINT_OS_TARGETS.values())
    workers = resolve_lint_parallelism(len(targets))
    if workers <= 1:
        for target in targets:
            result = _run_dylint_fixture_target(base, target, env)
            if result.output:
                print(result.output)
            if result.rc != 0:
                return result.rc
        return 0
    results: dict[str, CommandOutput] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        future_to_target = {
            pool.submit(
                _run_dylint_fixture_target,
                base,
                target,
                _isolated_target_env(env, f"dylint-fixture-{target}"),
            ): target
            for target in targets
        }
        for future in as_completed(future_to_target):
            results[future_to_target[future]] = future.result()
    for target in targets:
        result = results[target]
        if result.output:
            print(result.output)
        if result.rc != 0:
            return result.rc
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
        (
            "#!/usr/bin/env bash\n"
            "unset IN_SOLDR_PID\n"
            f"export RUSTUP_TOOLCHAIN={DYLINT_TOOLCHAIN}\n"
            f'exec soldr rustup run {DYLINT_TOOLCHAIN} cargo "$@"\n'
        ),
        encoding="utf-8",
    )
    shim.chmod(0o755)
    env["PATH"] = os.pathsep.join([str(shim_dir), env.get("PATH", "")])
    return shim_dir


def _dylint_source_files_by_edition() -> list[EditionSources]:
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
    return [
        EditionSources(edition, tuple(files))
        for edition, files in sorted(by_edition.items())
    ]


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
    for sources in by_edition:
        if not sources.files:
            continue
        result = run_cmd(
            [*rustfmt_cmd, "--edition", sources.edition, "--check", *sources.files],
            env_overrides={EnvKey.SOLDR_VERDICTS: "off"},
        )
        if result.returncode != 0:
            print(
                f"Dylint library formatting issues found (edition {sources.edition}).",
                file=sys.stderr,
            )
            return result.returncode
    return 0


def lint_dylint_libraries(*, compile_only: bool = False) -> int:
    """Build or run the test binaries for each standalone lint library."""
    if sys.platform == "win32":
        print(
            "dylint library tests need a POSIX shell for the Cargo shim",
            file=sys.stderr,
        )
        return 1
    env = dylint_tool_env()
    env.pop("SOLDR_DYLINT_TOOLCHAIN", None)
    # Soldr never writes to a caller's driver directory (soldr#6026), so let
    # `soldr dylint prepare` fill its own and read the driver from there.
    env.pop("DYLINT_DRIVER_PATH", None)
    env.pop("DYLINT_HOME", None)
    prepare = subprocess.run(
        ["soldr", "dylint", "prepare"],
        text=True,
        encoding="utf-8",
        errors="replace",
        cwd=str(SCRIPT_DIR),
        env=_env.child_env(
            env, values={EnvKey.SOLDR_DYLINT_TOOLCHAIN: DYLINT_TOOLCHAIN}
        ),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    if prepare.returncode != 0:
        print(prepare.stdout)
        return prepare.returncode
    # dylint_testing looks the driver up by the bare nightly name here, and
    # otherwise tries to build dylint_driver from source.
    drivers = soldr_dylint_drivers(env)
    if not (drivers / DYLINT_TOOLCHAIN / "dylint-driver").is_file():
        print(f"no prebuilt Dylint driver in {drivers}", file=sys.stderr)
        print(prepare.stdout)
        return 1
    env["DYLINT_DRIVER_PATH"] = str(drivers)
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
    cmd = cargo_command(f"+{DYLINT_TOOLCHAIN}", "clippy")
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
        result = run_cmd(
            cargo_command(
                f"+{DYLINT_TOOLCHAIN}",
                "clippy",
                "--workspace",
                "--all-targets",
                *features,
                "--",
                "-D",
                "warnings",
            )
        )
        if result.returncode != 0:
            return result.returncode
    return 0


def lint_clippy_hosted(
    *, all_platforms: bool = False, after_combined: bool = False
) -> int:
    """clippy.yml's Clippy job: hosted features, then spawn ownership.

    With `after_combined`, the workspace pass skips the targets that
    `combined_lint_pass` already checks. Spawn ownership still runs on every
    target, because it denies a lint for one crate only.

    Runs independent passes concurrently with disjoint `CARGO_TARGET_DIR`s
    (soldr#4519) so the `--features test-support` spawn-ownership pass never
    thrashes the workspace hosted-feature Cargo fingerprint.
    """
    targets = (
        [("--target", target) for target in release_targets()]
        if all_platforms
        else [()]
    )
    passes = [
        (
            "workspace",
            [
                "--workspace",
                "--all-targets",
                "--features",
                ",".join(CLIPPY_HOSTED_FEATURES),
                "--",
                "-D",
                "warnings",
            ],
        ),
        # #2027: crates/zccache-daemon-core/clippy.toml bans
        # kernal_api::SpawnSpec::new outside daemon::server::compiler_spawn.
        (
            "spawn-ownership",
            [
                "-p",
                "zccache-daemon-core",
                "--all-targets",
                "--features",
                "test-support",
                "--",
                "-A",
                "clippy::all",
                "-D",
                "clippy::disallowed_methods",
            ],
        ),
    ]
    jobs: list[LintCommand] = []
    for pass_name, args in passes:
        for target_args in targets:
            if (
                after_combined
                and pass_name == "workspace"
                and target_args
                and target_args[1] in DYLINT_OS_TARGETS.values()
            ):
                continue
            suffix = f"{pass_name}-{target_args[1]}" if target_args else pass_name
            cmd = cargo_command(f"+{DYLINT_TOOLCHAIN}", "clippy", *target_args, *args)
            jobs.append(LintCommand(suffix, tuple(cmd)))

    workers = resolve_lint_parallelism(len(jobs))
    base_env = self_build_env()
    # Match Dylint's dependency flags. Clippy still denies warnings via argv.
    base_env.pop("RUSTFLAGS", None)
    base_env.pop("RUSTUP_TOOLCHAIN", None)

    def _run_one(job: LintCommand) -> CommandOutput:
        suffix = job.label
        if suffix == "workspace":
            env = dict(base_env)
        elif suffix.startswith("workspace-"):
            # Share the product dependency cache by target. Spawn ownership
            # has a different feature graph and keeps its own directory.
            target = suffix.removeprefix("workspace-")
            env = _isolated_target_env(base_env, f"dylint-product-{target}")
        else:
            env = _isolated_target_env(base_env, f"clippy-hosted-{suffix}")
        return _run_to_output(list(job.argv), cwd=SCRIPT_DIR, env=_env.child_env(env))

    results: dict[str, CommandOutput] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        future_to_suffix = {pool.submit(_run_one, job): job.label for job in jobs}
        for future in as_completed(future_to_suffix):
            results[future_to_suffix[future]] = future.result()
    for job in jobs:
        result = results[job.label]
        if result.rc != 0:
            if result.output:
                print(result.output)
            return result.rc
    return 0


CI_EXTRAS: tuple[LintCommand, ...] = (
    LintCommand(
        "Static checks (repo policy + metadata)",
        (
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "python",
            "-m",
            "ci.lint",
            "--static-checks",
        ),
    ),
    LintCommand(
        "Docs (rustdoc)",
        (
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "python",
            "-m",
            "ci.lint",
            "--docs",
        ),
    ),
    LintCommand(
        "Clippy (remaining targets + spawn ownership)",
        (
            "uv",
            "run",
            "--no-project",
            "python",
            "-m",
            "ci.lint",
            "--clippy-hosted",
            "--all-platforms",
            "--after-combined",
        ),
    ),
    # One leg per OS, not per published triple: check_dylint_wiring.py rejects
    # a first-party cfg gate finer than the OS, so the other triples lint the
    # same source again.
    LintCommand(
        "Clippy + Dylint (combined)",
        (
            "uv",
            "run",
            "--no-project",
            "python",
            "-m",
            "ci.lint",
            "--dylint-only",
            "--pass",
            "combined",
        ),
    ),
    LintCommand(
        "Dylint (fixture)",
        ("uv", "run", "--no-project", "python", "-m", "ci.lint", "--dylint-fixture"),
    ),
)


def lint_ci_extras() -> int:
    """Run all `[workspace.metadata.soldr.lint]` repo extras concurrently (soldr#4519).

    Independent tracks (static checks, rustdoc, Clippy on the remaining targets,
    and combined Clippy + Dylint -> fixture) run in parallel with disjoint `CARGO_TARGET_DIR`s so a
    13-CPU runner overlaps them instead of idling at ~1 CPU across a 40-minute
    serial chain.
    """
    base_env = _env.snapshot()
    # Install once before the two consumers start. Neither may silently
    # fall back to the workspace stable compiler when a target is missing.
    prepared = subprocess.run(
        [
            "soldr",
            "rustup",
            "toolchain",
            "install",
            DYLINT_TOOLCHAIN,
            "--profile",
            "minimal",
            "--component",
            "clippy,rustc-dev,llvm-tools-preview,rust-src",
            "--target",
            ",".join(release_targets()),
        ],
        cwd=SCRIPT_DIR,
        env=_env.child_env(base_env),
        check=False,
    )
    if prepared.returncode:
        return prepared.returncode
    base_root = _base_target_dir(base_env)
    static_checks, docs, clippy, combined_lint, dylint_fixture = (
        extra.argv for extra in CI_EXTRAS
    )
    waves = [
        LintWave(
            "Static checks",
            (
                LintStep(
                    LintCommand("Static checks", static_checks),
                    target_dir="static-checks",
                ),
            ),
        ),
        LintWave(
            "Docs (rustdoc)",
            (LintStep(LintCommand("Docs (rustdoc)", docs), target_dir="docs"),),
        ),
        LintWave(
            "Clippy (remaining targets)",
            (LintStep(LintCommand("Clippy (remaining targets)", clippy)),),
        ),
        LintWave(
            "Clippy + Dylint (combined + fixture)",
            (
                LintStep(LintCommand("Clippy + Dylint (combined)", combined_lint)),
                LintStep(LintCommand("Dylint (fixture)", dylint_fixture)),
            ),
        ),
    ]

    workers = resolve_lint_parallelism(len(waves))

    def _run_wave(wave: LintWave) -> WaveOutcome:
        start = time.monotonic()
        combined: list[str] = []
        for step in wave.steps:
            env = dict(base_env)
            if step.target_dir is not None:
                env = _isolated_target_env(env, step.target_dir, base_root=base_root)
            result = _run_to_output(
                list(step.command.argv), cwd=SCRIPT_DIR, env=_env.child_env(env)
            )
            if result.output:
                combined.append(result.output)
            if result.rc != 0:
                return WaveOutcome(
                    f"{wave.name} / {step.command.label}",
                    result.rc,
                    time.monotonic() - start,
                    "\n".join(combined),
                )
        return WaveOutcome(wave.name, 0, time.monotonic() - start, "\n".join(combined))

    start_all = time.monotonic()
    outcomes: dict[int, WaveOutcome] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        future_to_idx = {
            pool.submit(_run_wave, wave): idx for idx, wave in enumerate(waves)
        }
        for future in as_completed(future_to_idx):
            outcome = future.result()
            outcomes[future_to_idx[future]] = outcome
            status = "ok  " if outcome.rc == 0 else "FAIL"
            print(f"{status} {outcome.secs:6.1f}s  {outcome.label}", flush=True)

    failed = [outcomes[i] for i in range(len(waves)) if outcomes[i].rc != 0]
    for outcome in failed:
        print(f"\n===== FAIL: {outcome.label} (exit {outcome.rc}) =====", flush=True)
        if outcome.output:
            print(outcome.output.rstrip()[-20000:], flush=True)
    total = time.monotonic() - start_all
    print(
        f"ci.lint --ci-extras: {len(waves) - len(failed)}/{len(waves)} waves passed in {total:.0f}s",
        flush=True,
    )
    return 1 if failed else 0


FP_CACHE_FILE = SCRIPT_DIR / ".cache" / "soldr-lint-fp.json"
FP_EXTENSIONS: tuple[str, ...] = (
    "rs",
    "toml",
    "lock",
    "py",
    "pyi",
    "sh",
    "bash",
    "yml",
    "yaml",
    "txt",
    "json",
    "md",
)
FP_EXCLUDES: tuple[str, ...] = (
    "target",
    ".git",
    ".cache",
    ".venv",
    "__pycache__",
    ".pytest_cache",
    "dist",
    "build",
    ".perf-local",
    ".perf-standalone",
)


def fp_check_command(cache_file: Path = FP_CACHE_FILE) -> list[str]:
    """Build the `zccache fp ... check` command for the lint input surface."""
    cmd = [
        "zccache",
        "fp",
        "--cache-file",
        str(cache_file),
        "check",
        "--root",
        str(SCRIPT_DIR),
    ]
    for ext in FP_EXTENSIONS:
        cmd.extend(["--ext", ext])
    for excl in FP_EXCLUDES:
        cmd.extend(["--exclude", excl])
    return cmd


def fp_mark_command(cache_file: Path, *, success: bool) -> list[str]:
    """Build the `zccache fp ... mark-success|mark-failure` command."""
    return [
        "zccache",
        "fp",
        "--cache-file",
        str(cache_file),
        "mark-success" if success else "mark-failure",
    ]


def _fp_cache_disabled(no_cache: bool) -> bool:
    return no_cache or _env.get(EnvKey.SOLDR_LINT_NO_CACHE) == "1"


def lint_workspace(
    *,
    check: bool = True,
    no_cache: bool = False,
    cache_file: Path = FP_CACHE_FILE,
) -> int:
    """Run workspace lint exclusively through `soldr lint` with `zccache fp` caching."""
    use_cache = (
        check and not _fp_cache_disabled(no_cache) and which("zccache") is not None
    )
    fp_pending = False
    if use_cache:
        cache_file.parent.mkdir(parents=True, exist_ok=True)
        fp_res = subprocess.run(
            fp_check_command(cache_file),
            cwd=str(SCRIPT_DIR),
            env=_env.child_env(clean_env()),
            check=False,
        )
        if fp_res.returncode == 1:
            print("soldr lint: cache hit (zccache fp: no changes)", flush=True)
            return 0
        if fp_res.returncode == 0:
            fp_pending = True
        else:
            print(
                f"zccache fp check exited {fp_res.returncode}; running soldr lint uncached",
                file=sys.stderr,
            )

    soldr_cmd = (
        ["soldr", "lint", "--check", "--skip", "py-policy"]
        if check
        else ["soldr", "lint", "--fix", "--skip", "py-policy"]
    )
    result = subprocess.run(
        soldr_cmd,
        cwd=str(SCRIPT_DIR),
        env=_env.child_env(self_build_env()),
        check=False,
    )
    if fp_pending:
        subprocess.run(
            fp_mark_command(cache_file, success=(result.returncode == 0)),
            cwd=str(SCRIPT_DIR),
            env=_env.child_env(clean_env()),
            check=False,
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

    no_cache = False
    if "--no-cache" in args:
        args.remove("--no-cache")
        no_cache = True
    if "--check" in args:
        args.remove("--check")

    if (
        _env.get(EnvKey.ZCCACHE_LINT_SKIP_EXTRA) == "1"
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
        if not args:
            return lint_workspace(check=False, no_cache=True)

    if args and args[0].endswith(".rs"):
        return lint_single_file(args[0])

    if args and args[0] == "--dylint-only":
        parser = argparse.ArgumentParser(description="Dylint for every OS")
        parser.add_argument("--dylint-only", action="store_true")
        parser.add_argument(
            "--pass",
            dest="pass_name",
            choices=tuple(item.value for item in DylintPass),
            default=DylintPass.ALL.value,
        )
        parser.add_argument("--all-platforms", action="store_true")
        options = parser.parse_args(args)
        selected = DylintPass(options.pass_name)
        if options.all_platforms:
            return lint_dylint_only(selected, all_platforms=True)
        return lint_dylint_only(selected)

    if args == ["--ci-extras"]:
        return lint_ci_extras()
    if args == ["--clippy-only"]:
        return lint_clippy_only()
    if args == ["--clippy-hosted"]:
        return lint_clippy_hosted()
    if args == ["--clippy-hosted", "--all-platforms", "--after-combined"]:
        return lint_clippy_hosted(all_platforms=True, after_combined=True)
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

        return local_gate.main(["--lane", "lint"])
    if args == ["--docs"]:
        from ci import local_gate

        return local_gate.main(["--lane", "docs"])

    return lint_workspace(check=True, no_cache=no_cache)


if __name__ == "__main__":
    sys.exit(main())

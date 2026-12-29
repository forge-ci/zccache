"""Run workspace linting exclusively through `soldr lint` with `zccache fp` caching.

Usage:
    ./lint                  # `soldr lint --check` with client-side `zccache fp` caching
    ./lint --no-cache       # bypass `zccache fp` cache (or set SOLDR_LINT_NO_CACHE=1)
    ./lint --fix            # auto-fix Rust + Python formatting via `soldr lint --fix`
    ./lint <file.rs>        # per-crate formatting + clippy (no Dylint)

`soldr lint` (Cargo.toml [workspace.metadata.soldr.lint]) is the sole lint
engine for BOTH Rust and Python (forge-ci/ci.yml#775). Warm lint target is
< 120s (~12s target); unchanged local runs hit `.cache/soldr-lint-fp.json`
via `zccache fp` in < 1s. Lint never runs under bosn.
"""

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
from dataclasses import dataclass
from pathlib import Path
from shutil import which

from ci import check_kernal_api_baseline
from ci import typed_env as _env
from ci.env import clean_env
from ci.env_keys import EnvKey
from ci.release_checks import ReleaseCheckError, validate_release_metadata
from ci.soldr import rust_tool_command, self_build_env

SCRIPT_DIR = Path(__file__).parent.parent.resolve()
DYLINT_TOOLCHAIN = "nightly-2026-11-13"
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
DYLINT_FIXTURE = SCRIPT_DIR / "ci" / "dylint-target-fixture"
DYLINT_FIXTURE_FINDING = (
    "use zccache_core::path::NormalizedPath instead of std::path::PathBuf"
)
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
            errors.append(
                f"fixed, shrink baseline ({found} < {allowed}): {key[0]}: {key[1]}"
            )
    return errors


# Timeout policy is deny-level even while unrelated feature findings are
# ratcheted: a finding of these ban_unbounded_sync lints fails the product
# pass outright and never enters the baseline.
STRICT_PRODUCT_LINTS = frozenset(
    {
        "ban_unbounded_sync",
        "ban_guard_across_await",
        "ban_sweep_under_exclusion",
    }
)


def parse_json_findings(
    output: str,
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
            findings[(path, str(message.get("message", "")).strip())] += 1
    return findings, strict, seen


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


# Backend of the soldr lint extra. JSON diagnostics power the baseline and
# deliberate fixture findings. prepare/list also provision dylint_testing.
DYLINT_DRIVER = ("soldr", "dylint")


def _dylint_command_prefix() -> list[str]:
    """`soldr dylint` loading every library the workspace metadata declares.

    soldr and cargo-dylint resolve and build those libraries while soldr holds
    the library store's lock. Never read a path under `target/dylint/libraries`
    here and pass it on: soldr repoints that link and replaces store entries
    under that lock (zccache#2471). `--all` with metadata loads only declared
    libraries, not stale ones another checkout left in the shared store.
    """
    return [
        *DYLINT_DRIVER,
        "--all",
        "--fail-on-no-libraries",
        "--",
    ]


@dataclass(frozen=True)
class _DylintFindingKey:
    path: str
    message: str


@dataclass(frozen=True)
class _DylintTargetOutcome:
    rc: int
    findings: Counter[_DylintFindingKey]
    strict: list[str]
    output: str


def _run_dylint_product_target(
    target: str | None,
    prefix: list[str],
    capped_env: dict[str, str],
) -> _DylintTargetOutcome:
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
    found: Counter[tuple[str, str]] = Counter()
    strict: list[str] = []
    for _attempt in range(2):
        rc, output = _run_to_output(
            command, cwd=SCRIPT_DIR, env=_env.child_env(run_env)
        )
        if rc != 0:
            return _DylintTargetOutcome(rc, Counter(), [], output)
        found, strict, seen = parse_json_findings(output)
        if seen or run_env.get("SOLDR_VERDICTS") == "off":
            break
        # A soldr verdict hit prints no diagnostics, which would read as
        # every finding fixed. Cargo replays its cached diagnostics, so a
        # verdict-off rerun on the same target dir is cheap.
        run_env = {**capped_env, "SOLDR_VERDICTS": "off"}
    keyed: Counter[_DylintFindingKey] = Counter(
        {_DylintFindingKey(key[0], key[1]): count for key, count in found.items()}
    )
    return _DylintTargetOutcome(0, keyed, strict, output)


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
    prefix = _dylint_command_prefix()
    keyed_findings: Counter[_DylintFindingKey] = Counter()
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
        keyed_findings |= res.findings

    if remaining:
        workers = resolve_lint_parallelism(len(remaining))
        if workers <= 1 or len(remaining) == 1:
            for target in remaining:
                target_env = (
                    _isolated_target_env(capped, f"dylint-product-{target}", 1)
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
                keyed_findings |= res.findings
        else:
            results_by_idx: dict[int, _DylintTargetOutcome] = {}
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
                keyed_findings |= res.findings

    findings = Counter(
        {(item.path, item.message): count for item, count in keyed_findings.items()}
    )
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
        and cmd[1] in ("cargo", "lint")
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


def skip_dylint_on_windows():
    # Retained as a routing seam for callers and tests; every native host now
    # runs the custom late lint, including Windows.
    return False


def dylint_cross_targets() -> list[str]:
    """Return the OS target triples the native host pass does not select."""
    host = {"win32": "windows", "darwin": "macos"}.get(sys.platform, "linux")
    return [target for os_name, target in DYLINT_OS_TARGETS.items() if os_name != host]


def lint_product_baseline() -> int:
    """Compare JSON findings over all default and shipping features, once per OS."""
    if which("soldr") is None:
        print("soldr is required for Dylint", file=sys.stderr)
        return 1
    env = dylint_tool_env()
    cross_targets = dylint_cross_targets()
    # Prepare the driver, then rebuild libraries once before parallel analyses.
    commands = [[*DYLINT_DRIVER, "prepare"]]
    if cross_targets:
        for toolchain in (["--toolchain", DYLINT_TOOLCHAIN], []):
            # Install serially to avoid concurrent multirust-config.toml writes.
            commands.append(
                ["soldr", "rustup", "target", "add", *toolchain, *cross_targets]
            )
    commands.append([*DYLINT_DRIVER, "list", "--all"])
    for command in commands:
        result = subprocess.run(command, cwd=str(SCRIPT_DIR), env=_env.child_env(env))
        if result.returncode:
            return result.returncode
    return dylint_product_pass(env, [None, *cross_targets], libraries_warm=True)


def dylint_tool_env() -> dict[str, str]:
    """Keep the nested toolchain marker unset when setup-soldr owns the pin."""
    env = self_build_env()
    env.pop("RUSTFLAGS", None)
    env.pop("RUSTUP_TOOLCHAIN", None)
    if env.get("SOLDR_DYLINT_CONFIGURED_TOOLCHAIN"):
        env.pop("SOLDR_DYLINT_TOOLCHAIN", None)
    else:
        env["SOLDR_DYLINT_TOOLCHAIN"] = DYLINT_TOOLCHAIN
    env["SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS"] = "1"
    return env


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
    base = _dylint_command_prefix()
    targets = list(DYLINT_OS_TARGETS.values())
    workers = resolve_lint_parallelism(len(targets))
    if workers <= 1:
        for target in targets:
            _, rc, output = _run_dylint_fixture_target(base, target, env)
            if output:
                print(output)
            if rc != 0:
                return rc
        return 0
    results: dict[str, tuple[int, str]] = {}
    with ThreadPoolExecutor(max_workers=workers) as pool:
        future_to_target = {
            pool.submit(
                _run_dylint_fixture_target,
                base,
                target,
                _isolated_target_env(env, f"dylint-fixture-{target}", workers),
            ): target
            for target in targets
        }
        for future in as_completed(future_to_target):
            target, rc, output = future.result()
            results[target] = (rc, output)
    for target in targets:
        rc, output = results[target]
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
        print(
            "dylint library tests need a POSIX shell for the Cargo shim",
            file=sys.stderr,
        )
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
        [*DYLINT_DRIVER, "prepare"],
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

    crate = detect_crate(file_path)
    scope = ["--package", crate] if crate else ["--workspace"]
    return run_cmd(
        [
            "soldr",
            "lint",
            "rust",
            "--host-only",
            "--only",
            "fmt",
            "--only",
            "clippy",
            "--all-targets",
            *scope,
        ]
    ).returncode


CI_EXTRAS: tuple[tuple[str, tuple[str, ...]], ...] = (
    (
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
    (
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
    (
        "Dylint (product)",
        (
            "uv",
            "run",
            "--no-project",
            "python",
            "-m",
            "ci.lint",
            "--product-baseline",
        ),
    ),
    (
        "Dylint (fixture)",
        ("uv", "run", "--no-project", "python", "-m", "ci.lint", "--dylint-fixture"),
    ),
)


def lint_ci_extras() -> int:
    """Run all `[workspace.metadata.soldr.lint]` repo extras concurrently (soldr#4519).

    Independent tracks (static checks, rustdoc, and product
    Dylint -> fixture) run in parallel with disjoint `CARGO_TARGET_DIR`s so a
    13-CPU runner overlaps them instead of idling at ~1 CPU across a 40-minute
    serial chain.
    """
    base_env = _env.snapshot()
    base_root = _base_target_dir(base_env)
    waves: list[tuple[str, list[tuple[str, list[str], dict[str, str]]]]] = [
        (
            "Static checks",
            [
                (
                    "Static checks",
                    list(CI_EXTRAS[0][1]),
                    _isolated_target_env(
                        base_env, "static-checks", 3, base_root=base_root
                    ),
                )
            ],
        ),
        (
            "Docs (rustdoc)",
            [
                (
                    "Docs (rustdoc)",
                    list(CI_EXTRAS[1][1]),
                    _isolated_target_env(base_env, "docs", 3, base_root=base_root),
                )
            ],
        ),
        (
            "Dylint (product + fixture)",
            [
                (
                    "Dylint (product)",
                    list(CI_EXTRAS[2][1]),
                    {
                        **base_env,
                        "SOLDR_LINT_PARALLELISM": _env.get(
                            EnvKey.SOLDR_LINT_PARALLELISM
                        )
                        or "3",
                    },
                ),
                ("Dylint (fixture)", list(CI_EXTRAS[3][1]), base_env),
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
                return (
                    f"{name} / {step_name}",
                    rc,
                    time.monotonic() - start,
                    "\n".join(combined),
                )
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

    soldr_cmd = ["soldr", "lint", "--check"] if check else ["soldr", "lint", "--fix"]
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

    if "--fix" in args:
        args.remove("--fix")
        if not args:
            return lint_workspace(check=False, no_cache=True)

    if args and args[0].endswith(".rs"):
        return lint_single_file(args[0])

    if args == ["--product-baseline"]:
        return lint_product_baseline()

    if args == ["--ci-extras"]:
        return lint_ci_extras()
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

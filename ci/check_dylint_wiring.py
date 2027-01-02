"""Reject Dylint libraries omitted from formatting or CI test wiring."""

import ast
import re
import sys
import tomllib
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def manifests(root: Path) -> set[str]:
    return {
        path.relative_to(root).as_posix()
        for path in (root / "dylints").glob("*/Cargo.toml")
    }


PLATFORM_BASELINE_KINDS = frozenset(
    {"attr_cfg", "cfg_macro", "native_import", "module_ref"}
)


def check_platform_baseline(root: Path, path: Path) -> list[str]:
    """Validate enforce_platform_boundary's exact-occurrence baseline.

    Each row is `path<TAB>kind<TAB>normalized<TAB>ordinal`. Rows must point at
    existing production sources (never an approved adapter zone or
    test trees), must be unique, and ordinals must be contiguous from zero
    per (path, kind, normalized) group. The header's total must match.
    """
    errors: list[str] = []
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    declared_total: int | None = None
    seen: set[str] = set()
    # Keyed by the row without its ordinal column.
    ordinals: dict[str, list[int]] = {}
    entry_count = 0
    for lineno, line in enumerate(lines, 1):
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            if stripped.startswith("# total ="):
                try:
                    declared_total = int(stripped.removeprefix("# total ="))
                except ValueError:
                    errors.append(
                        f"platform baseline total is not an integer: {lineno}"
                    )
            continue
        fields = line.split("\t")
        if len(fields) != 4:
            errors.append(f"platform baseline row must have 4 fields: {lineno}")
            continue
        file_path, kind, _, ordinal_text = fields
        entry_count += 1
        if kind not in PLATFORM_BASELINE_KINDS:
            errors.append(f"platform baseline unknown kind {kind!r}: {lineno}")
        if not file_path.startswith("crates/"):
            errors.append(f"platform baseline path outside crates/: {file_path}")
            continue
        target = root / file_path
        if not target.is_file():
            errors.append(f"stale platform-boundary baseline path: {file_path}")
        if file_path in {
            "crates/zccache-ipc/src/platform.rs",
            "crates/zccache-daemon-core/src/platform.rs",
            "crates/zccache-cli-core/src/platform.rs",
            "crates/zccache/src/platform.rs",
        }:
            errors.append(f"platform baseline entry in an allowed zone: {file_path}")
        if (
            "/tests/" in file_path
            or file_path.endswith("_tests.rs")
            or "/benches/" in file_path
        ):
            errors.append(
                f"platform baseline entry outside production scope: {file_path}"
            )
        if line in seen:
            errors.append(f"platform baseline duplicate row: {line.strip()}")
        seen.add(line)
        try:
            ordinal = int(ordinal_text)
        except ValueError:
            errors.append(
                f"platform baseline ordinal is not an integer: {line.strip()}"
            )
            continue
        ordinals.setdefault(line.rpartition("\t")[0], []).append(ordinal)
    for key, values in ordinals.items():
        expected = list(range(len(values)))
        if sorted(values) != expected:
            group = tuple(key.split("\t"))
            errors.append(
                (
                    f"platform baseline ordinals are not contiguous from zero "
                    f"for {group}: {sorted(values)}"
                )
            )
    if declared_total is not None and declared_total != entry_count:
        errors.append(f"platform baseline total {declared_total} != {entry_count} rows")
    return errors


# ci/lint.py runs Dylint once per OS (#1740). Late lints only see
# cfg-selected code, so a first-party gate finer than the OS (arch, env,
# pointer width) or on an unlisted OS would hide source from every leg.
DYLINT_OSES = frozenset({"linux", "windows", "macos"})
CFG_ATTR = re.compile(r"#!?\[\s*cfg(?:_attr)?\s*\(")
TARGET_PREDICATE = re.compile(r'\b(target_\w+)\s*=\s*"([^"]*)"')


def _cfg_attr_bodies(text: str):
    """Yield (start offset, body) for each `#[cfg(..)]`/`#[cfg_attr(..)]`."""
    for match in CFG_ATTR.finditer(text):
        end, depth = match.end(), 1
        while depth and end < len(text):
            depth += {"(": 1, ")": -1}.get(text[end], 0)
            end += 1
        yield match.end(), text[match.end() : end - 1]


def check_cfg_coverage(root: Path) -> list[str]:
    errors: list[str] = []
    for path in sorted((root / "crates").rglob("*.rs")):
        text = path.read_text(encoding="utf-8", errors="replace")
        for start, body in _cfg_attr_bodies(text):
            for predicate in TARGET_PREDICATE.finditer(body):
                key, value = predicate.groups()
                if key == "target_os" and value in DYLINT_OSES:
                    continue
                if key == "target_family" and value in {"unix", "windows"}:
                    continue
                line = text.count("\n", 0, start + predicate.start()) + 1
                errors.append(
                    (
                        f"{path.relative_to(root).as_posix()}:{line}: "
                        f'{key} = "{value}" gates source no Dylint OS leg selects '
                        "(gate on unix/windows/target_os, or add a leg to "
                        "ci/lint.py DYLINT_OS_TARGETS)"
                    )
                )
    return errors


def _lint_constant(root: Path, name: str):
    tree = ast.parse((root / "ci" / "lint.py").read_text(encoding="utf-8"))
    for node in tree.body:
        if isinstance(node, ast.Assign) and any(
            getattr(target, "id", None) == name for target in node.targets
        ):
            return ast.literal_eval(node.value)
    return None


def check_feature_inventory(root: Path) -> list[str]:
    """Every workspace feature is reached by the product pass or excluded."""
    tables = {}
    for manifest in (root / "crates").glob("*/Cargo.toml"):
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        tables[data["package"]["name"]] = data.get("features", {})
    pending = list(_lint_constant(root, "DYLINT_PRODUCT_FEATURES") or [])
    pending += [f"{crate}/default" for crate in tables]
    reached: set[str] = set()
    while pending:
        feature = pending.pop()
        if feature in reached:
            continue
        reached.add(feature)
        crate, _, name = feature.partition("/")
        for child in tables.get(crate, {}).get(name, []):
            if child.startswith("dep:"):
                continue
            pending.append(child if "/" in child else f"{crate}/{child}")
    excluded = set(_lint_constant(root, "DYLINT_EXCLUDED_FEATURES") or {})
    return [
        (
            f"{crate}/{name}: feature hidden from Dylint; add it to "
            "DYLINT_PRODUCT_FEATURES or DYLINT_EXCLUDED_FEATURES in ci/lint.py"
        )
        for crate, features in sorted(tables.items())
        for name in sorted(features)
        if f"{crate}/{name}" not in reached | excluded
    ]


@dataclass(frozen=True, slots=True)
class WorkspaceLint:
    """The root manifest's lint wiring. `extras` are joined command lines."""

    steps: frozenset[str]
    extras: tuple[str, ...]
    library_paths: frozenset[str]
    excluded: frozenset[str]


def parse_workspace_lint(manifest: Path) -> WorkspaceLint:
    workspace = tomllib.loads(manifest.read_text(encoding="utf-8")).get("workspace", {})
    metadata = workspace.get("metadata", {})
    lint = metadata.get("soldr", {}).get("lint", {})
    return WorkspaceLint(
        steps=frozenset(lint.get("steps", [])),
        extras=tuple(
            " ".join(str(part) for part in entry)
            for entry in lint.get("extra", [])
            if isinstance(entry, list)
        ),
        library_paths=frozenset(
            entry["path"]
            for entry in metadata.get("dylint", {}).get("libraries", [])
            if isinstance(entry, dict) and "path" in entry
        ),
        excluded=frozenset(workspace.get("exclude", [])),
    )


def check_soldr_lint_wiring(workspace: WorkspaceLint, expected: set[str]) -> list[str]:
    """`soldr lint` must run every Dylint library (lint never runs under bosn)."""
    errors: list[str] = []
    runs_dylint_via_extras = any(
        "ci.lint --ci-extras" in extra for extra in workspace.extras
    )
    if "dylint" not in workspace.steps and not runs_dylint_via_extras:
        errors.append(
            (
                '[workspace.metadata.soldr.lint] must include "dylint" in steps or '
                "run `ci.lint --ci-extras` in extra so `soldr lint` runs the dylints/* libraries"
            )
        )
    if "dylints/*" not in workspace.library_paths:
        for manifest in sorted(expected):
            if Path(manifest).parent.as_posix() not in workspace.library_paths:
                errors.append(f"[workspace.metadata.dylint] libraries omits {manifest}")
    return errors


def _check_lint_compilers(lint: str) -> list[str]:
    """Check the executed argument expressions, ignoring comments and docstrings."""
    errors: list[str] = []
    seen: set[str] = set()
    nightly = ast.dump(ast.parse('f"+{DYLINT_TOOLCHAIN}"', mode="eval").body)
    for node in ast.walk(ast.parse(lint)):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name):
            if node.func.id != "cargo_command":
                continue
            words = [
                a.value if isinstance(a, ast.Constant) else None for a in node.args
            ]
            if "clippy" not in words:
                continue
            seen.add("clippy")
            if ast.dump(node.args[0]) != nightly:
                errors.append(
                    f"ci/lint.py:{node.lineno} clippy: require +{{DYLINT_TOOLCHAIN}}"
                )
        elif isinstance(node, ast.List):
            words = [
                a.value if isinstance(a, ast.Constant) else None for a in node.elts
            ]
            if words[:3] != ["soldr", "rustup", "which"] or "rustc" not in words:
                continue
            seen.add("rustc")
            if words[3:5] != ["--toolchain", None] or (
                ast.unparse(node.elts[4]) != "DYLINT_TOOLCHAIN"
            ):
                errors.append(
                    f"ci/lint.py:{node.lineno} rustc: require --toolchain DYLINT_TOOLCHAIN"
                )
    for missing in sorted({"clippy", "rustc"} - seen):
        errors.append(f"ci/lint.py is missing a pinned {missing} command")
    return errors


def parse_toolchain_errors(
    root: Path, expected: set[str], lint: str, workflow: str
) -> list[str]:
    """Lint builds share one nightly, independent of the product MSRV."""
    shared = root / "dylints/rust-toolchain.toml"
    if not shared.is_file():
        return ["missing dylints/rust-toolchain.toml for the shared lint compiler"]
    data = tomllib.loads(shared.read_text(encoding="utf-8"))
    channel = data.get("toolchain", {}).get("channel", "")
    if not re.fullmatch(r"nightly-\d{4}-\d{2}-\d{2}", channel):
        return ["dylints/rust-toolchain.toml must pin a dated nightly"]

    errors = _check_lint_compilers(lint)
    if _lint_constant(root, "DYLINT_TOOLCHAIN") != channel:
        errors.append(f"ci/lint.py DYLINT_TOOLCHAIN must match {channel}")
    version = "6.8.0"
    for name in sorted(expected):
        manifest = root / name
        toolchain = manifest.with_name("rust-toolchain.toml")
        if toolchain.is_file():
            pin = tomllib.loads(toolchain.read_text(encoding="utf-8"))
            if pin.get("toolchain", {}).get("channel") != channel:
                errors.append(f"{toolchain.relative_to(root)} must pin {channel}")
        else:
            errors.append(f"missing {toolchain.relative_to(root)}")
        package = tomllib.loads(manifest.read_text(encoding="utf-8"))
        for section, dep in (
            ("dependencies", "dylint_linting"),
            ("dev-dependencies", "dylint_testing"),
        ):
            value = package.get(section, {}).get(dep)
            if isinstance(value, dict):
                value = value.get("version")
            if value != f"={version}":
                errors.append(f'{name} must pin {dep} = "={version}"')

    # This guard runs under uv --no-project with the standard library only.
    pins = {
        "dylint-toolchain": channel,
        "CARGO_ENV_RUSTUP_TOOLCHAIN": channel,
        "SOLDR_DYLINT_TOOLCHAIN": channel,
        "soldr rustup toolchain install": channel,
    }
    pattern = re.compile(
        r"\b(" + "|".join(pins) + r""")(?:\s*[:=]\s*|\s+)['"]?([^\s'"]+)"""
    )
    counts: Counter[str] = Counter()
    for line_number, line in enumerate(workflow.splitlines(), 1):
        for key, value in pattern.findall(line.partition("#")[0]):
            counts[key] += 1
            if value != pins[key]:
                errors.append(f"ci.yml:{line_number} {key} must use {pins[key]}")
        # setup-soldr fails when these differ from what the installed Soldr
        # ships, so a pin here breaks CI on every Soldr release that moves them.
        for key in ("cargo-dylint-version", "dylint-link-version"):
            if f"{key}:" in line.partition("#")[0]:
                errors.append(
                    f"ci.yml:{line_number} {key} must follow Soldr; remove it"
                )
    if not counts["dylint-toolchain"]:
        errors.append("ci.yml must set dylint-toolchain on each Dylint setup")
    return errors


PATHBUF_SUPPRESSION = re.compile(
    r"\b(?:allow|expect|warn)\s*\([^)]*\bban_std_pathbuf\b"
)


def check_pathbuf_suppressions(root: Path) -> list[str]:
    """`path.rs` owns every raw path conversion, so no source may opt out."""
    errors: list[str] = []
    for source in sorted((root / "crates").rglob("*.rs")):
        text = source.read_text(encoding="utf-8")
        for match in PATHBUF_SUPPRESSION.finditer(text):
            line = text.count("\n", 0, match.start()) + 1
            where = f"{source.relative_to(root).as_posix()}:{line}"
            errors.append(f"ban_std_pathbuf may not be suppressed: {where}")
    return errors


def check(root: Path = ROOT) -> list[str]:
    """Return wiring errors; kept pure so pytest can exercise fixtures."""
    expected = manifests(root)
    lint = (root / "ci" / "lint.py").read_text(encoding="utf-8")
    workflow = (root / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    errors = parse_toolchain_errors(root, expected, lint, workflow)
    if 'glob("*/Cargo.toml")' not in lint:
        errors.append("ci/lint.py must discover every dylints/*/Cargo.toml")
    workspace = parse_workspace_lint(root / ("Cargo" + ".toml"))
    wired_via_soldr_lint = "soldr lint" in workflow and any(
        "ci/check_dylint_wiring.py" in extra for extra in workspace.extras
    )
    if "ci/check_dylint_wiring.py" not in workflow and not wired_via_soldr_lint:
        errors.append("CI dylint job must run ci/check_dylint_wiring.py")
    # The CI dylint job wires each library via an explicit named step (rather
    # than a `dylints/*/Cargo.toml` glob loop) so failures point at the
    # specific library. Each step runs from the library's own directory (so
    # its .cargo/config.toml applies -- ci-lint RUST-016), and every
    # discovered library must appear as a working-directory so none is
    # silently dropped from formatting/test coverage.
    # Since the library suites moved to the pool `dylint-libraries` job, that
    # job runs them all through `ci.lint --dylint-libraries`, which discovers
    # every dylints/*/Cargo.toml and tests each from its own directory.
    if "ci.lint --dylint-libraries" in workflow:
        expected = set()
    for manifest in sorted(expected):
        if f"working-directory: {Path(manifest).parent.as_posix()}\n" not in workflow:
            errors.append(f"CI dylint job must format and test {manifest}")
    errors.extend(check_soldr_lint_wiring(workspace, expected))
    for manifest in expected:
        lint_dir = Path(manifest).parent
        if lint_dir.as_posix() not in workspace.excluded:
            errors.append(
                f"workspace.exclude is missing standalone Dylint: {lint_dir.as_posix()}"
            )
        for required in (
            "README.md",
            "rust-toolchain.toml",
            "src/README.md",
            "src/lib.rs",
        ):
            if not (root / lint_dir / required).is_file():
                errors.append(f"{lint_dir.as_posix()} is missing {required}")
        source = (root / lint_dir / "src" / "lib.rs").read_text(encoding="utf-8")
        declarations = re.findall(
            r"const\s+\w*SOURCE_PREFIX\w*[^;]+;",
            source,
            flags=re.DOTALL,
        )
        for declaration in declarations:
            for prefix in re.findall(r'"(crates/[^"]+)"', declaration):
                if not (root / prefix).exists():
                    errors.append(
                        f"stale Dylint source prefix: {lint_dir.as_posix()}: {prefix}"
                    )
    for allowlist in (root / "dylints").glob("*/src/allowlist.txt"):
        seen_entries: set[str] = set()
        entries: list[str] = []
        for line in allowlist.read_text(encoding="utf-8").splitlines():
            entry = line.strip()
            if not entry or entry.startswith("#"):
                continue
            if entry in seen_entries:
                errors.append(
                    f"duplicate allowlist path: {allowlist.relative_to(root)}: {entry}"
                )
            seen_entries.add(entry)
            entries.append(entry)
            if entry.startswith("crates/") and not (root / entry).exists():
                errors.append(
                    f"stale allowlist path: {allowlist.relative_to(root)}: {entry}"
                )
        if allowlist.parent.parent.name == "ban_std_pathbuf":
            owner = "crates/zccache-core/src/path.rs"
            errors.extend(
                f"ban_std_pathbuf allowlist may only contain {owner}, found: {extra}"
                for extra in entries
                if extra != owner
            )
    errors.extend(check_pathbuf_suppressions(root))
    for baseline in (root / "dylints").glob("*/src/baseline.txt"):
        errors.extend(check_platform_baseline(root, baseline))
    errors.extend(check_cfg_coverage(root))
    errors.extend(check_feature_inventory(root))
    return errors


def main() -> int:
    errors = check()
    if errors:
        print("Dylint wiring errors:", file=sys.stderr)
        print("\n".join(f"- {error}" for error in errors), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

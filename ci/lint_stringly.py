"""Anti-stringly and anti-hand-rolled-env-bool guardrail (STR-06, ENV-05).

Invoked through ``soldr lint`` (via ``ci/local_gate.py --lane lint`` ->
``ci/lint.py --static-checks``) — never as a standalone lint strategy.

Checks:
1. Production Python files under ``ci/`` and ``python/zccache/`` (excluding
   tests) must not declare ``StrEnum`` subclasses or multi-string
   ``Literal["a", "b", ...]`` annotations; use plain ``Enum`` instead.
2. Production Rust (``crates/``) and Python (``ci/``, ``python/zccache/``)
   files outside the canonical owners (``env_policy.rs``, ``typed_env.py``)
   must not introduce hand-rolled boolean env-var spelling sets.
"""

from __future__ import annotations

import ast
import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]

PYTHON_SCAN_ROOTS = ("ci", "python/zccache")
RUST_SCAN_ROOTS = ("crates",)

ENV_BOOL_OWNERS = frozenset(
    {
        "crates/zccache-core/src/config/env_policy.rs",
        "ci/typed_env.py",
    }
)

_RUST_BOOL_SET_RE = re.compile(
    r'"1"\s*\|\s*"true"|"true"\s*\|\s*"1"|"0"\s*\|\s*"false"|"false"\s*\|\s*"0"'
)
_PY_BOOL_SET_RE = re.compile(
    (
        r"""(?:in\s*[\(\[\{]\s*['"](?:1|true|yes|on)['"]\s*,\s*['"](?:true|1|yes|on)['"]"""
        r"""|in\s*[\(\[\{]\s*['"](?:0|false|no|off)['"]\s*,\s*['"](?:false|0|no|off)['"])"""
    )
)


@dataclass(frozen=True, slots=True)
class Violation:
    path: str
    line: int
    rule: str
    detail: str

    def format(self) -> str:
        return f"{self.path}:{self.line}: [{self.rule}] {self.detail}"


def _is_test_path(rel: Path) -> bool:
    parts = set(rel.parts)
    if "tests" in parts:
        return True
    name = rel.name
    return name.startswith("test_") or name.endswith(("_test.rs", "_tests.rs"))


def check_python_file(rel: Path, source: str) -> list[Violation]:
    violations: list[Violation] = []
    rel_posix = rel.as_posix()
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return violations

    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef):
            for base in node.bases:
                is_str_enum = (isinstance(base, ast.Name) and base.id == "StrEnum") or (
                    isinstance(base, ast.Attribute) and base.attr == "StrEnum"
                )
                if is_str_enum:
                    violations.append(
                        Violation(
                            rel_posix,
                            node.lineno,
                            "STR-06",
                            f"class {node.name} inherits StrEnum; use plain Enum",
                        )
                    )
        elif isinstance(node, ast.Subscript):
            val = node.value
            is_literal = (isinstance(val, ast.Name) and val.id == "Literal") or (
                isinstance(val, ast.Attribute) and val.attr == "Literal"
            )
            if is_literal and isinstance(node.slice, ast.Tuple):
                str_elts = [
                    elt.value
                    for elt in node.slice.elts
                    if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
                ]
                if len(str_elts) >= 2:
                    violations.append(
                        Violation(
                            rel_posix,
                            node.lineno,
                            "STR-06",
                            f"multi-string Literal{str_elts!r}; use plain Enum",
                        )
                    )

    if rel_posix not in ENV_BOOL_OWNERS:
        for lineno, line in enumerate(source.splitlines(), 1):
            if _PY_BOOL_SET_RE.search(line):
                violations.append(
                    Violation(
                        rel_posix,
                        lineno,
                        "ENV-05",
                        "hand-rolled boolean env parser; use ci.typed_env.is_truthy / is_off",
                    )
                )
    return violations


def check_rust_file(rel: Path, source: str) -> list[Violation]:
    rel_posix = rel.as_posix()
    if rel_posix in ENV_BOOL_OWNERS:
        return []
    violations: list[Violation] = []
    in_tests = False
    for lineno, line in enumerate(source.splitlines(), 1):
        stripped = line.strip()
        if stripped.startswith("#[cfg(test)]"):
            in_tests = True
        if in_tests or stripped.startswith("//"):
            continue
        if _RUST_BOOL_SET_RE.search(line):
            violations.append(
                Violation(
                    rel_posix,
                    lineno,
                    "ENV-05",
                    "hand-rolled boolean env parser; use zccache_core::config::is_truthy / is_off",
                )
            )
    return violations


def check(root: Path = REPO_ROOT) -> list[Violation]:
    violations: list[Violation] = []
    for scan_root in PYTHON_SCAN_ROOTS:
        base = root / scan_root
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            rel = path.relative_to(root)
            if _is_test_path(rel):
                continue
            violations.extend(
                check_python_file(
                    rel, path.read_text(encoding="utf-8", errors="replace")
                )
            )
    for scan_root in RUST_SCAN_ROOTS:
        base = root / scan_root
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.rs")):
            rel = path.relative_to(root)
            if _is_test_path(rel):
                continue
            violations.extend(
                check_rust_file(rel, path.read_text(encoding="utf-8", errors="replace"))
            )
    return violations


def main() -> int:
    violations = check()
    if not violations:
        print("lint_stringly: ok (0 violations)")
        return 0
    for violation in violations:
        print(violation.format(), file=sys.stderr)
    print(f"lint_stringly: FAIL ({len(violations)} violation(s))", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())

"""Ratchet: raw environment access may only shrink (ENV-002 candidate).

forge-ci/ci.yml#647 bans raw-string environment access; zccache#2401 migrates
this tree onto typed accessors. This check keeps the debt from growing while
that happens. It mirrors soldr's `.github/scripts/env_access_ratchet.py`.

Counted, per file:

* Rust (`*.rs`, comments and string literals masked): `env::var(`,
  `env::var_os(`, `env::vars(`, `env::vars_os(`, `env::set_var(`,
  `env::remove_var(`, and child builders `.env(`, `.envs(`, `.env_remove(`,
  `.env_clear(`.
* Python (`*.py`, AST): `os.environ`, `os.getenv`, `os.putenv`,
  `os.unsetenv`, those names imported from `os`, and `env=` keywords.

For each added, modified or renamed file (renames keep their old path's
count) the count at HEAD must not exceed the merge base's; new files start at
zero. The merge base is the baseline, so no baseline file is kept. Reviewed
adapters (`ADAPTERS`) are exempt.

Usage:
    python ci/env_access_ratchet.py [--base-ref origin/main] [--list]
"""

from __future__ import annotations

import argparse
import ast
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

ADAPTERS = frozenset(
    {
        # The registered-switch owner: one lookup and parser per setting.
        "crates/zccache-core/src/config/env_key.rs",
        "crates/zccache-core/src/config/env_policy.rs",
        # The request-scoped child environment sink.
        "crates/zccache-daemon-core/src/daemon/server/client_env.rs",
        # This script: it reads the Actions base ref (GITHUB_BASE_REF).
        "ci/env_access_ratchet.py",
        # The Python adapter: typed EnvKey access for CI scripts.
        "ci/typed_env.py",
    }
)
EXCLUDED_DIR_NAMES = {"target", ".venv", "__pycache__"}

RUST_PROCESS_ENV_RE = re.compile(
    r"\benv\s*::\s*(?:var|var_os|vars|vars_os|set_var|remove_var)\s*\("
)
RUST_CHILD_ENV_RE = re.compile(r"\.\s*(?:env|envs|env_remove|env_clear)\s*\(")
RUST_MASK_RE = re.compile(
    r'//[^\n]*|/\*.*?\*/|b?r(#*)".*?"\1|b?"(?:\\.|[^"\\])*"|b?\'(?:\\.|[^\'\\])\'',
    re.DOTALL,
)
PY_OS_ENV_NAMES = frozenset({"environ", "getenv", "putenv", "unsetenv"})


def mask_rust(source: str) -> str:
    """Blank comments and string/char literals, keeping newlines."""
    return RUST_MASK_RE.sub(
        lambda match: re.sub(r"[^\n]", " ", match.group(0)), source
    )


def rust_count(source: str) -> int:
    masked = mask_rust(source)
    return len(RUST_PROCESS_ENV_RE.findall(masked)) + len(
        RUST_CHILD_ENV_RE.findall(masked)
    )


def python_count(source: str) -> int:
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError):
        return 0
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.module == "os":
            for alias in node.names:
                if alias.name in PY_OS_ENV_NAMES:
                    imported.add(alias.asname or alias.name)
    found = 0
    for node in ast.walk(tree):
        if (
            isinstance(node, ast.Attribute)
            and node.attr in PY_OS_ENV_NAMES
            and isinstance(node.value, ast.Name)
            and node.value.id == "os"
        ):
            found += 1
        elif isinstance(node, ast.Name) and node.id in imported and isinstance(node.ctx, ast.Load):
            found += 1
        elif isinstance(node, ast.keyword) and node.arg == "env":
            found += 1
    return found


def count(path: str, source: str | None) -> int:
    if source is None or path in ADAPTERS:
        return 0
    suffix = PurePosixPath(path).suffix
    if suffix == ".rs":
        return rust_count(source)
    if suffix == ".py":
        return python_count(source)
    return 0


def is_scanned(path: str) -> bool:
    posix = PurePosixPath(path)
    if posix.suffix not in (".rs", ".py"):
        return False
    return not any(part in EXCLUDED_DIR_NAMES for part in posix.parts[:-1])


@dataclass(frozen=True)
class Growth:
    path: str
    base_path: str | None
    before: int
    after: int

    def describe(self) -> str:
        origin = "" if self.base_path in (None, self.path) else f" (from {self.base_path})"
        return (
            f"{self.path}{origin}: raw env access {self.before} -> {self.after}. "
            "Read through the typed zccache_core::config accessors instead."
        )


class NoMergeBase(Exception):
    """The base is unreachable, usually a shallow checkout."""


def _git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def resolve_base(base_ref: str) -> str:
    try:
        return _git("merge-base", base_ref, "HEAD").strip()
    except subprocess.CalledProcessError as error:
        raise NoMergeBase(base_ref) from error


def changed_files(base: str) -> list[tuple[str, str | None]]:
    raw = _git("diff", "--name-status", "-M", "--diff-filter=AMR", base, "HEAD")
    pairs: list[tuple[str, str | None]] = []
    for line in raw.splitlines():
        fields = line.split("\t")
        status = fields[0]
        if status.startswith("R") and len(fields) == 3:
            pairs.append((fields[2], fields[1]))
        elif status == "A" and len(fields) == 2:
            pairs.append((fields[1], None))
        elif status == "M" and len(fields) == 2:
            pairs.append((fields[1], fields[1]))
    return sorted(pair for pair in pairs if is_scanned(pair[0]))


def read_worktree(path: str) -> str | None:
    try:
        return Path(path).read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return None


def read_at_ref(ref: str, path: str) -> str | None:
    try:
        blob = subprocess.run(
            ["git", "show", f"{ref}:{path}"], check=True, capture_output=True
        ).stdout
    except subprocess.CalledProcessError:
        return None
    return blob.decode("utf-8", errors="replace")


def evaluate(base_ref: str) -> tuple[list[Growth], int]:
    base = resolve_base(base_ref)
    growth: list[Growth] = []
    files = changed_files(base)
    for path, base_path in files:
        after = count(path, read_worktree(path))
        before = 0 if base_path is None else count(base_path, read_at_ref(base, base_path))
        if after > before:
            growth.append(Growth(path, base_path, before, after))
    return growth, len(files)


def inventory() -> list[tuple[str, int]]:
    rows = []
    for path in _git("ls-files").splitlines():
        if is_scanned(path):
            found = count(path, read_worktree(path))
            if found:
                rows.append((path, found))
    rows.sort(key=lambda row: (-row[1], row[0]))
    return rows


def default_base_ref() -> str:
    return f"origin/{os.environ.get('GITHUB_BASE_REF') or 'main'}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", default=None)
    parser.add_argument("--list", dest="list_all", action="store_true")
    args = parser.parse_args(argv)

    if args.list_all:
        rows = inventory()
        print(f"env_access_ratchet: {sum(n for _, n in rows)} raw sites in {len(rows)} files")
        for path, found in rows:
            print(f"  {found:5d} {path}")
        return 0

    base_ref = args.base_ref or default_base_ref()
    try:
        growth, checked = evaluate(base_ref)
    except NoMergeBase:
        print(f"env_access_ratchet: skipped, no merge base with {base_ref}.", file=sys.stderr)
        return 0
    if not growth:
        print(f"env_access_ratchet: {checked} changed file(s) checked, no growth.")
        return 0
    print("env_access_ratchet: FAIL (ENV-002, forge-ci/ci.yml#647)", file=sys.stderr)
    for item in growth:
        print(f"  - {item.describe()}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())

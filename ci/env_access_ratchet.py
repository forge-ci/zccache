"""Reject raw environment access (ENV-002, forge-ci/ci.yml#647, zccache#2401).

Scan every tracked file, even without a merge base. Use --base-ref to also
report changes against a branch. Only typed adapters and exact Dylint UI
inputs are exempt. The inventory lists those fixture reads separately.

Counted, per file:

* Rust (`*.rs`, comments and string literals masked): `env::var(`,
  `env::var_os(`, `env::vars(`, `env::vars_os(`, `env::set_var(`,
  `env::remove_var(`, and child builders `.env(`, `.envs(`, `.env_remove(`,
  `.env_clear(`.
* Python (`*.py`, AST): `os.environ`, `os.getenv`, `os.putenv`,
  `os.unsetenv`, those names imported from `os`, and `env=` keywords unless built by the
  imported CI adapter, directly or through an unmodified local.

Usage:
    python ci/env_access_ratchet.py [--base-ref origin/main] [--list]
"""

from __future__ import annotations

import argparse
import ast
import hashlib
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

ADAPTERS = frozenset(
    {
        # The registered-switch owner: one lookup and parser per setting.
        "crates/zccache-core/src/config/env_key.rs",
        # Runtime implementations of CommandEnvExt and SpawnSpecEnvExt.
        "crates/zccache-core/src/config/env_child.rs",
        "crates/zccache-core/src/config/env_policy.rs",
        # The request-scoped child environment sink.
        "crates/zccache-daemon-core/src/daemon/server/client_env.rs",
        # The Python adapter: typed EnvKey access for CI scripts.
        "ci/typed_env.py",
        # Generated adapter for the dependency-free benchmark fixture.
        "perf/fixtures/embedded-mixed/env_key.rs",
        # Generated package adapters, checked by gen_env_keys_py.py --check.
        "python/zccache/_env.py",
        "python/zccache/watcher/_env.py",
        "crates/zccache-watcher/python/zccache/watcher/_env.py",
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
    return RUST_MASK_RE.sub(lambda match: re.sub(r"[^\n]", " ", match.group(0)), source)


def rust_count(source: str) -> int:
    masked = mask_rust(source)
    return len(RUST_PROCESS_ENV_RE.findall(masked)) + len(
        RUST_CHILD_ENV_RE.findall(masked)
    )


def _adapter_call(value: ast.AST, adapters: set[str]) -> bool:
    return (
        isinstance(value, ast.Call)
        and isinstance(value.func, ast.Attribute)
        and value.func.attr in {"snapshot", "child_env"}
        and isinstance(value.func.value, ast.Name)
        and value.func.value.id in adapters
    )


def _local_child_env(
    value: ast.AST, parents: dict[ast.AST, ast.AST], adapters: set[str]
) -> bool:
    """Accept one local assignment used exclusively as env= arguments.

    Aliasing, mutating, passing to another function, or rebinding the name
    makes its contents uncertain. Keep counting all such cases.
    """
    if not isinstance(value, ast.Name):
        return False
    scope: ast.AST = value
    while not isinstance(scope, (ast.FunctionDef, ast.AsyncFunctionDef)):
        if isinstance(scope, (ast.Module, ast.Lambda, ast.ClassDef)):
            return False
        scope = parents[scope]
    bound = False
    for node in ast.walk(scope):
        if isinstance(node, ast.arg) and node.arg == value.id:
            return False
        if not isinstance(node, ast.Name) or node.id != value.id:
            continue
        owner = parents[node]
        if isinstance(owner, ast.keyword) and owner.arg == "env":
            continue
        if (
            bound
            or not isinstance(owner, ast.Assign)
            or owner.targets != [node]
            or parents[owner] is not scope
            or owner.lineno >= value.lineno
            or not _adapter_call(owner.value, adapters)
        ):
            return False
        bound = True
    return bound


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
    adapters = {
        alias.asname or alias.name
        for statement in tree.body
        if isinstance(statement, ast.ImportFrom)
        and statement.module == "ci"
        and not statement.level
        for alias in statement.names
        if alias.name == "typed_env"
    }
    parents = {
        child: node for node in ast.walk(tree) for child in ast.iter_child_nodes(node)
    }
    found = 0
    for node in ast.walk(tree):
        if (
            isinstance(node, ast.Attribute)
            and node.attr in PY_OS_ENV_NAMES
            and isinstance(node.value, ast.Name)
            and node.value.id == "os"
        ):
            found += 1
        elif (
            isinstance(node, ast.Name)
            and node.id in imported
            and isinstance(node.ctx, ast.Load)
        ):
            found += 1
        elif isinstance(node, ast.keyword) and node.arg == "env":
            value = node.value
            if not _adapter_call(value, adapters) and not _local_child_env(
                value, parents, adapters
            ):
                found += 1
    return found


# These Dylint UI inputs exercise diagnostics on literal raw reads.
# Pin the complete source (normalized for Git line endings). Any edit restores
# the full raw count until the fixture is reviewed again.
FIXTURE_SHA256 = {
    "dylints/ban_registered_env_read/ui/disallowed.rs": "0bdb00016abe635e85e0736626ca11c1ffb4bfa1686de3e9d060a792542f65d4",
    "dylints/ban_raw_env_flag/ui/allowed.rs": "cea4dc8cffb70e2faa6b786efc9e70c1429243b5f9cf464d0f6c1692c0aec395",
    "dylints/ban_raw_env_flag/ui/disallowed.rs": "edf30e36c65da566e513f1876937e38dcee0ab1d904c333b06196695624f3233",
}


def pinned_fixture(path: str, source: str) -> bool:
    expected = FIXTURE_SHA256.get(path)
    return (
        expected is not None
        and hashlib.sha256(source.replace("\r\n", "\n").encode()).hexdigest()
        == expected
    )


def count(path: str, source: str | None) -> int:
    if source is None or path in ADAPTERS:
        return 0
    suffix = PurePosixPath(path).suffix
    if suffix == ".rs":
        return 0 if pinned_fixture(path, source) else rust_count(source)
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
        origin = (
            "" if self.base_path in (None, self.path) else f" (from {self.base_path})"
        )
        return (
            f"{self.path}{origin}: raw env access {self.before} -> {self.after}. "
            "Read through the typed zccache_core::config accessors instead."
        )


@dataclass(frozen=True, slots=True)
class ChangedFile:
    """A changed path and where the base had it (`None` when it is new)."""

    path: str
    base_path: str | None


@dataclass(frozen=True, slots=True)
class Evaluation:
    growth: list[Growth]
    checked: int


@dataclass(frozen=True, slots=True)
class FileCount:
    path: str
    sites: int


class NoMergeBase(Exception):
    """The base is unreachable, usually a shallow checkout."""


def _git(*args: str) -> str:
    return subprocess.run(
        ["git", *args],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).stdout


def resolve_base(base_ref: str) -> str:
    try:
        return _git("merge-base", base_ref, "HEAD").strip()
    except subprocess.CalledProcessError as error:
        raise NoMergeBase(base_ref) from error


def changed_files(base: str) -> list[ChangedFile]:
    raw = _git("diff", "--name-status", "-M", "--diff-filter=AMR", base, "HEAD")
    changed: list[ChangedFile] = []
    for line in raw.splitlines():
        fields = line.split("\t")
        status = fields[0]
        if status.startswith("R") and len(fields) == 3:
            changed.append(ChangedFile(fields[2], fields[1]))
        elif status == "A" and len(fields) == 2:
            changed.append(ChangedFile(fields[1], None))
        elif status == "M" and len(fields) == 2:
            changed.append(ChangedFile(fields[1], fields[1]))
    return sorted(
        (file for file in changed if is_scanned(file.path)), key=lambda file: file.path
    )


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


def evaluate(base_ref: str) -> Evaluation:
    base = resolve_base(base_ref)
    growth: list[Growth] = []
    files = changed_files(base)
    for file in files:
        after = count(file.path, read_worktree(file.path))
        before = (
            0
            if file.base_path is None
            else count(file.base_path, read_at_ref(base, file.base_path))
        )
        if after > before:
            growth.append(Growth(file.path, file.base_path, before, after))
    return Evaluation(growth, len(files))


def inventory() -> list[FileCount]:
    rows: list[FileCount] = []
    for path in _git("ls-files").splitlines():
        if is_scanned(path):
            found = count(path, read_worktree(path))
            if found:
                rows.append(FileCount(path, found))
    rows.sort(key=lambda row: (-row.sites, row.path))
    return rows


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", default=None)
    parser.add_argument("--list", dest="list_all", action="store_true")
    args = parser.parse_args(argv)

    rows = inventory()
    if args.list_all or rows or not args.base_ref:
        for path in FIXTURE_SHA256:
            source = read_worktree(path)
            if source and pinned_fixture(path, source):
                print(f"  {rust_count(source):5d} pinned fixture reads in {path}")
        print(
            f"env_access_ratchet: {sum(row.sites for row in rows)} raw sites in {len(rows)} files"
        )
        for row in rows:
            print(f"  {row.sites:5d} {row.path}")
        if rows and not args.list_all:
            print("env_access_ratchet: FAIL (ENV-002)", file=sys.stderr)
            return 1
        return 0

    base_ref = args.base_ref
    try:
        result = evaluate(base_ref)
    except NoMergeBase:
        print(
            f"env_access_ratchet: zero raw sites, no merge base with {base_ref}.",
            file=sys.stderr,
        )
        return 0
    if not result.growth:
        print(
            f"env_access_ratchet: {result.checked} changed file(s) checked, no growth."
        )
        return 0
    print("env_access_ratchet: FAIL (ENV-002, forge-ci/ci.yml#647)", file=sys.stderr)
    for item in result.growth:
        print(f"  - {item.describe()}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())

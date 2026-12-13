"""Generate ``ci/env_keys.py`` from the Rust ``EnvKey`` registry (#2401).

The registry is the ``env_keys!`` table in
``crates/zccache-core/src/config/env_key.rs``, so the Python ``EnvKey`` enum
and the Rust one share a single source of truth.

Usage:
    python ci/gen_env_keys_py.py          # rewrite the module
    python ci/gen_env_keys_py.py --check  # exit 1 when it is stale
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
REGISTRY = REPO / "crates" / "zccache-core" / "src" / "config" / "env_key.rs"
MODULE = REPO / "ci" / "env_keys.py"
ENTRY = re.compile(r'^\s+(\w+) = "([^"]+)",$', re.MULTILINE)

HEADER = '''"""Typed environment keys, generated from the Rust registry -- do not edit.

Regenerate with ``python ci/gen_env_keys_py.py`` after changing
``crates/zccache-core/src/config/env_key.rs``.
"""

from enum import Enum


class EnvKey(Enum):
    """Every registered environment variable; the value is its exact name."""

'''

# Black's default limit; longer members use Black's parenthesized form so
# formatting never rewrites the generated file.
LINE_LENGTH = 88


def registry_names(source: str) -> list[str]:
    start = source.index("env_keys! {")
    end = source.index("\n}\n", start)
    return sorted(name for _, name in ENTRY.findall(source[start:end]))


def member(name: str) -> str:
    line = f'    {name} = "{name}"'
    if len(line) <= LINE_LENGTH:
        return line
    return f'    {name} = (\n        "{name}"\n    )'


def render(names: list[str]) -> str:
    return HEADER + "\n".join(member(name) for name in names) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail when stale")
    args = parser.parse_args(argv)
    expected = render(registry_names(REGISTRY.read_text(encoding="utf-8")))
    if args.check:
        current = MODULE.read_text(encoding="utf-8") if MODULE.exists() else ""
        if current != expected:
            print(f"{MODULE.relative_to(REPO)} is stale; run python ci/gen_env_keys_py.py")
            return 1
        return 0
    MODULE.write_text(expected, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())

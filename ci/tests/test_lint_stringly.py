"""Tests for the anti-stringly & boolean env parser guard (STR-06 / ENV-05)."""

from __future__ import annotations

from pathlib import Path

from ci import lint_stringly


def test_repo_passes_lint_stringly() -> None:
    assert lint_stringly.check() == []


def test_rejects_strenum_and_multi_string_literal() -> None:
    bad = (
        "from enum import StrEnum\n"
        "from typing import Literal\n"
        "class Mode(StrEnum):\n"
        "    A = 'a'\n"
        "Status = Literal['ok', 'err']\n"
    )
    violations = lint_stringly.check_python_file(Path("ci/sample.py"), bad)
    rules = [(v.rule, v.line) for v in violations]
    assert ("STR-06", 3) in rules
    assert ("STR-06", 5) in rules


def test_accepts_plain_enum_and_single_literal() -> None:
    good = (
        "from enum import Enum\n"
        "from typing import Literal\n"
        "class Mode(Enum):\n"
        "    A = 'a'\n"
        "Flag = Literal[True]\n"
    )
    assert lint_stringly.check_python_file(Path("ci/sample.py"), good) == []


def test_rejects_hand_rolled_boolean_env_parsers() -> None:
    bad_py = "def f(v):\n    return v in ('1', 'true', 'yes', 'on')\n"
    assert [
        v.rule for v in lint_stringly.check_python_file(Path("ci/sample.py"), bad_py)
    ] == ["ENV-05"]
    assert lint_stringly.check_python_file(Path("ci/typed_env.py"), bad_py) == []

    bad_rs = 'fn f(v: &str) -> bool { matches!(v, "1" | "true") }\n'
    assert [
        v.rule for v in lint_stringly.check_rust_file(Path("crates/x/src/a.rs"), bad_rs)
    ] == ["ENV-05"]
    assert (
        lint_stringly.check_rust_file(
            Path("crates/zccache-core/src/config/env_policy.rs"), bad_rs
        )
        == []
    )

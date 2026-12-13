"""Tests for the raw environment-access ratchet (ENV-002, forge-ci/ci.yml#647)."""

from __future__ import annotations

import os
import subprocess
from pathlib import Path

from ci import env_access_ratchet as ratchet

RAW = 'fn f() -> bool { std::env::var_os("ZCCACHE_DISABLE").is_some() }\n'
TYPED = "fn f() -> bool { zccache_core::config::zccache_disabled() }\n"


def _git(repo: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)


def _repo(tmp_path: Path) -> Path:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _git(repo, "config", "user.email", "t@example.com")
    _git(repo, "config", "user.name", "t")
    return repo


def _commit(repo: Path, files: dict[str, str], message: str) -> None:
    for rel, content in files.items():
        path = repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "-m", message)


def _evaluate(repo: Path):
    cwd = Path.cwd()
    os.chdir(repo)
    try:
        return ratchet.evaluate("main")
    finally:
        os.chdir(cwd)


def _branch(tmp_path: Path, base: dict[str, str], head: dict[str, str]):
    repo = _repo(tmp_path)
    _commit(repo, base, "base")
    _git(repo, "checkout", "-q", "-b", "topic")
    _commit(repo, head, "topic")
    return _evaluate(repo)


def test_rust_counts_raw_access_but_not_comments_strings_or_typed_calls():
    source = (
        '// std::env::var("X")\n'
        'let s = "env::var(";\n'
        "let c = 'e';\n"
        'std::env::var("A"); env::set_var("B", "1"); env::remove_var("C");\n'
        'cmd.env("D", "1").env_remove("E").envs(map).env_clear();\n'
        "zccache_core::config::zccache_disabled();\n"
    )
    assert ratchet.rust_count(source) == 7


def test_python_counts_environ_getenv_aliases_and_env_kwarg():
    source = (
        "import os, subprocess\n"
        "from os import getenv as ge\n"
        "a = os.environ['X']\n"
        "b = os.getenv('Y')\n"
        "c = ge('Z')\n"
        "subprocess.run(['x'], env={'A': '1'})\n"
        "s = 'os.getenv'\n"
    )
    assert ratchet.python_count(source) == 4


def test_adapters_are_exempt():
    assert ratchet.count("crates/zccache-core/src/config/env_policy.rs", RAW) == 0
    assert ratchet.count("crates/zccache-core/src/lib.rs", RAW) == 1


def test_new_raw_access_fails(tmp_path):
    growth, checked = _branch(tmp_path, {"src/lib.rs": TYPED}, {"src/lib.rs": TYPED + RAW})
    assert checked == 1
    assert [(g.path, g.before, g.after) for g in growth] == [("src/lib.rs", 0, 1)]


def test_new_file_with_raw_access_fails(tmp_path):
    growth, _ = _branch(tmp_path, {"src/lib.rs": TYPED}, {"src/new.rs": RAW})
    assert [(g.path, g.after) for g in growth] == [("src/new.rs", 1)]


def test_migrating_to_typed_access_passes(tmp_path):
    growth, _ = _branch(tmp_path, {"src/lib.rs": RAW}, {"src/lib.rs": TYPED})
    assert growth == []


def test_preexisting_debt_in_touched_file_passes(tmp_path):
    growth, _ = _branch(tmp_path, {"src/lib.rs": RAW}, {"src/lib.rs": RAW + "fn g() {}\n"})
    assert growth == []


def test_rename_carries_its_baseline(tmp_path):
    repo = _repo(tmp_path)
    body = RAW + "".join(f"fn g{i}() {{}}\n" for i in range(40))
    _commit(repo, {"src/old.rs": body}, "base")
    _git(repo, "checkout", "-q", "-b", "topic")
    _git(repo, "mv", "src/old.rs", "src/new.rs")
    _git(repo, "commit", "-q", "-m", "rename")
    growth, checked = _evaluate(repo)
    assert checked == 1
    assert growth == []

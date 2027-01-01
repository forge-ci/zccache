"""Typed Python environment access (#2401, forge-ci/ci.yml#647).

``ci.typed_env`` is the one reviewed adapter for ``os.environ`` in CI scripts;
its keys come from ``ci.env_keys``, generated from the Rust registry, so the
two languages cannot drift.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from ci import typed_env as _env
from ci.env_keys import EnvKey
from ci.gen_env_keys_py import SHELL_KEYS

REPO = Path(__file__).resolve().parents[2]


def test_generated_module_matches_the_registry():
    result = subprocess.run(
        [sys.executable, str(REPO / "ci" / "gen_env_keys_py.py"), "--check"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_python_keys_are_exactly_the_rust_registry():
    source = (REPO / "crates/zccache-core/src/config/env_key.rs").read_text(
        encoding="utf-8"
    )
    table = source[
        source.index("env_keys! {") : source.index("\n}\n", source.index("env_keys! {"))
    ]
    rust = set(re.findall(r'^\s+\w+ = "([^"]+)",$', table, re.M))
    # Typed as Any: hundreds of literal members make a checker's union explode.
    members: list[Any] = list(EnvKey)
    python = {member.value for member in members}
    assert python == rust
    assert all(member.name == member.value for member in members)


KEY = EnvKey.ZCCACHE_CI_BIN


@pytest.fixture(autouse=True)
def _isolated_key(monkeypatch):
    monkeypatch.delenv(KEY.value, raising=False)


def test_reads_match_os_environ(monkeypatch):
    assert _env.get(KEY) is None
    assert _env.get(KEY, "fallback") == "fallback"
    assert not _env.is_set(KEY)
    with pytest.raises(KeyError):
        _env.require(KEY)
    monkeypatch.setenv(KEY.value, "1")
    assert _env.get(KEY) == _env.snapshot()[KEY.value] == "1"
    assert _env.is_set(KEY)
    assert _env.require(KEY) == "1"


def test_get_accepts_any_default_like_os_environ(monkeypatch):
    # os.environ.get returns a non-str default untouched (e.g. a Path).
    fallback = Path("/nonexistent/default")
    assert _env.get(KEY, fallback) is fallback
    monkeypatch.setenv(KEY.value, "set")
    assert _env.get(KEY, fallback) == "set"


def test_writes_match_os_environ(monkeypatch):
    monkeypatch.setenv(KEY.value, "seed")
    monkeypatch.delenv(KEY.value)
    _env.set_value(KEY, "on")
    assert _env.snapshot()[KEY.value] == "on"
    assert _env.unset(KEY) == "on"
    assert _env.unset(KEY) is None
    assert KEY.value not in _env.snapshot()
    _env.set_value(KEY, "again")
    _env.delete(KEY)
    with pytest.raises(KeyError):
        _env.delete(KEY)


def test_snapshot_is_a_detached_copy(monkeypatch):
    monkeypatch.setenv(KEY.value, "before")
    snap = _env.snapshot()
    monkeypatch.setenv(KEY.value, "after")
    assert snap[KEY.value] == "before"


def test_child_env_sets_and_removes_typed_keys(monkeypatch):
    monkeypatch.setenv(EnvKey.ZCCACHE_CACHE_DIR.value, "/parent")
    env = _env.child_env(values={KEY: "1"}, remove=[EnvKey.ZCCACHE_CACHE_DIR])
    assert env[KEY.value] == "1"
    assert EnvKey.ZCCACHE_CACHE_DIR.value not in env
    assert _env.get(EnvKey.ZCCACHE_CACHE_DIR) == "/parent"
    base = _env.child_env({"ONLY": "x"}, values={KEY: "2"})
    assert base == {"ONLY": "x", KEY.value: "2"}


def test_child_env_remove_case_insensitive():
    env = _env.child_env(
        {"PSModulePath": "a", "psmodulepath": "b", "KEEP": "1"},
        remove_case_insensitive=[EnvKey.PSModulePath],
    )
    assert env == {"KEEP": "1"}


def test_canonical_boolean_env_helpers():
    for val in ("1", "true", "TRUE", " yes ", "On"):
        assert _env.is_truthy(val)
        assert not _env.is_off(val)
    for val in ("0", "false", "FALSE", " no ", "Off"):
        assert _env.is_off(val)
        assert not _env.is_truthy(val)
    for val in (None, "", "   ", "maybe"):
        assert not _env.is_truthy(val)
        assert not _env.is_off(val)


def test_docs_env_json_matches_rust_registry():
    doc = json.loads((REPO / "docs" / "env.json").read_text(encoding="utf-8"))
    keys = doc["keys"]
    names = {entry["name"] for entry in keys}
    members: list[Any] = list(EnvKey)
    # GEN-035 rejects mixed-case names; shell-only keys have no `EnvKey`.
    typed = {member.value for member in members if member.value.isupper()}
    shell = {key.name for key in SHELL_KEYS}
    assert not typed & shell
    assert names == typed | shell
    for entry in keys:
        assert entry["owner"] in {"owned", "foreign"}
        assert entry["visibility"] in {"public", "internal"}
        assert entry["kind"] == entry["type"]
        assert entry["kind"] in {"boolean", "integer", "path", "string"}

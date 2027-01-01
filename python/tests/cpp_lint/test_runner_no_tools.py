"""End-to-end tests for `cpp_lint()` using fake clang-query / IWYU stubs.

No real toolchain required. The stub fixtures in `conftest.py` emit
canned output mimicking the real tool's wire format; the runner
parses it the same way it would for real binaries.
"""

from __future__ import annotations

import threading
from dataclasses import dataclass
from pathlib import Path

import pytest

from zccache.cpp_lint import (
    AstQuery,
    CacheStatus,
    IwyuItem,
    LintInput,
    ResultFilter,
    ResultKind,
    Summary,
    cpp_lint,
)
from zccache.cpp_lint import _runner


@dataclass(frozen=True, slots=True)
class _Stream:
    """Everything one `cpp_lint` call yielded."""

    batches: list[tuple]
    summary: Summary


def _consume(iterator) -> _Stream:
    """Drain the iterator into its batches and final summary."""
    batches: list[tuple] = []
    summary: Summary | None = None
    for item in iterator:
        if isinstance(item, Summary):
            summary = item
        else:
            batches.append(item)
    assert summary is not None
    return _Stream(batches=batches, summary=summary)


def test_basic_ast_run(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="noexcept", matcher_body="match decl()"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
    )
    stream = _consume(cpp_lint(li))
    # One batch — one path (the TU) — one hit.
    assert len(stream.batches) == 1
    assert len(stream.batches[0]) == 1
    item = stream.batches[0][0]
    assert item.kind is ResultKind.AST
    assert item.item_name == "noexcept"
    assert item.warning is True
    assert item.error is False
    assert item.cache is CacheStatus.MISS
    assert stream.summary.warnings == 1
    assert stream.summary.errors == 0
    assert stream.summary.misses == 1
    assert stream.summary.hits == 0
    assert stream.summary.tus_invoked == 1


def test_cache_hit_on_second_run(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    cache_root = tmp_path / "cache"
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="noexcept", matcher_body="match decl()"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=cache_root,
    )
    # Warm.
    _consume(cpp_lint(li))
    # Replay.
    stream = _consume(cpp_lint(li))
    assert stream.summary.hits == 1
    assert stream.summary.misses == 0
    assert stream.summary.hit_rate == 1.0
    assert stream.batches[0][0].cache is CacheStatus.HIT


def test_cached_false_forces_fresh_run(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    cache_root = tmp_path / "cache"
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="noexcept", matcher_body="match decl()"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=cache_root,
    )
    _consume(cpp_lint(li))
    stream = _consume(cpp_lint(li, cached=False))
    # Cache write happened on first run; second run skips READ → MISS.
    assert stream.summary.hits == 0
    assert stream.summary.misses == 1
    assert stream.batches[0][0].cache is CacheStatus.MISS


def test_iwyu_run_emits_per_action_items(
    tmp_path: Path,
    stub_iwyu: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    li = LintInput(
        compile_commands=cc,
        iwyu_items=(IwyuItem(name="imports"),),
        default_scope=str(tmp_path / "**"),
        iwyu_path=stub_iwyu,
        cache_root=tmp_path / "cache",
    )
    stream = _consume(cpp_lint(li))
    # Stub emits one add + one keep for the TU.
    all_items = [it for batch in stream.batches for it in batch]
    kinds = {it.kind for it in all_items}
    assert kinds == {ResultKind.IWYU}
    actions = sorted({it.extra.get("action") for it in all_items})
    assert "add" in actions
    assert "keep" in actions
    assert stream.summary.warnings == 1   # the "add"
    assert stream.summary.successes == 1  # the "keep"


def test_filter_ALL_BUT_ERRORS_suppresses_non_errors(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="x", matcher_body="m"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
    )
    stream = _consume(
        cpp_lint(li, filter_out=ResultFilter.ALL_BUT_ERRORS)
    )
    assert stream.batches == []  # warnings suppressed
    assert stream.summary.warnings == 1  # still counted in summary


def test_per_path_grouping(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    """Two AstQuery items applied to same TU → single per-path tuple."""
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    li = LintInput(
        compile_commands=cc,
        ast_queries=(
            AstQuery(name="q1", matcher_body="m"),
            AstQuery(name="q2", matcher_body="m"),
        ),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
    )
    stream = _consume(cpp_lint(li))
    # One TU → one path (the TU itself) → one tuple containing both items' hits.
    assert len(stream.batches) == 1
    tuple_for_path = stream.batches[0]
    names = sorted(it.item_name for it in tuple_for_path)
    assert names == ["q1", "q2"]


def test_abort_signal_terminates_cleanly(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tus = [write_tu(f"a{i}.cpp") for i in range(10)]
    cc = compile_commands_for(tus)
    abort = threading.Event()
    abort.set()  # pre-set so the runner aborts immediately
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="x", matcher_body="m"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
        abort_signal=abort,
    )
    stream = _consume(cpp_lint(li))
    assert stream.summary.aborted is True


def test_max_errors_triggers_abort(
    tmp_path: Path,
    compile_commands_for,
    write_tu,
) -> None:
    """A failing tool path produces errors per TU; max_errors=1 aborts after 1."""
    tus = [write_tu(f"a{i}.cpp") for i in range(5)]
    cc = compile_commands_for(tus)
    # Use a tool path that exists but exits non-zero with no output —
    # mimics a parse error per TU.
    import sys

    nonexistent_helper = tmp_path / ("fail_tool.bat" if sys.platform == "win32" else "fail_tool")
    if sys.platform == "win32":
        nonexistent_helper.write_text("@echo off\r\nexit /b 1\r\n", encoding="utf-8")
    else:
        nonexistent_helper.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        nonexistent_helper.chmod(0o755)

    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="x", matcher_body="m"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=nonexistent_helper,
        cache_root=tmp_path / "cache",
        max_errors=1,
    )
    stream = _consume(cpp_lint(li))
    assert stream.summary.aborted is True
    assert stream.summary.errors >= 1


def test_order_emits_stable_sequence(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tus = [write_tu(f"z{i}.cpp") for i in range(3)]
    cc = compile_commands_for(tus)
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="x", matcher_body="m"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
        order=True,
    )
    runs = []
    for _ in range(3):
        stream = _consume(cpp_lint(li))
        paths = [batch[0].path for batch in stream.batches]
        runs.append(paths)
    # All three runs produce identical path order.
    assert runs[0] == runs[1] == runs[2]


def test_summary_includes_resolved_tool_paths(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
) -> None:
    tu = write_tu("a.cpp")
    cc = compile_commands_for([tu])
    li = LintInput(
        compile_commands=cc,
        ast_queries=(AstQuery(name="x", matcher_body="m"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
    )
    stream = _consume(cpp_lint(li))
    assert "clang-query" in stream.summary.resolved_tool_paths
    assert stream.summary.resolved_tool_paths["clang-query"] == str(stub_clang_query.resolve())
    assert stream.summary.tools_fetched == ()


@pytest.mark.parametrize("order", [False, True])
def test_worker_exception_reaches_the_caller(
    tmp_path: Path,
    stub_clang_query: Path,
    compile_commands_for,
    write_tu,
    monkeypatch: pytest.MonkeyPatch,
    order: bool,
) -> None:
    """#2578: a lost exception passed the lint unordered and hung it ordered."""
    real = _runner._run_ast_sub

    def fail_first_tu(sub_job, *args):
        if sub_job.tu.name == "a.cpp":
            raise RuntimeError("worker bug")
        return real(sub_job, *args)

    monkeypatch.setattr(_runner, "_run_ast_sub", fail_first_tu)
    li = LintInput(
        compile_commands=compile_commands_for([write_tu("a.cpp"), write_tu("b.cpp")]),
        ast_queries=(AstQuery(name="noexcept", matcher_body="match decl()"),),
        default_scope=str(tmp_path / "**"),
        clang_query_path=stub_clang_query,
        cache_root=tmp_path / "cache",
        order=order,
    )
    raised: list[BaseException] = []

    def consume() -> None:
        try:
            _consume(cpp_lint(li))
        except RuntimeError as error:
            raised.append(error)

    thread = threading.Thread(target=consume, daemon=True)
    thread.start()
    thread.join(timeout=30)
    assert not thread.is_alive(), "cpp_lint never returned"
    assert [str(error) for error in raised] == ["worker bug"]

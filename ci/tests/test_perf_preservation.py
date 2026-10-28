"""Ordinary performance runs must preserve existing caches and evidence."""

from subprocess import CompletedProcess

import pytest

from ci import perf_local, perf_local_results


def test_storage_preparation_does_not_prune(monkeypatch):
    calls = []
    monkeypatch.setattr(perf_local, "ensure_managed_volumes", lambda: calls.append("ensure"))
    monkeypatch.setattr(perf_local, "incremental_docker_gc", lambda: calls.append("prune"))
    perf_local.prepare_docker_storage()
    assert calls == ["ensure"]


def test_over_budget_preserves_all_volumes(monkeypatch):
    commands = []

    def run(command, **_kwargs):
        commands.append(command)
        if command[:2] == ["docker", "ps"]:
            return CompletedProcess(command, 0, "", "")
        return CompletedProcess(command, 0, str(perf_local.VOLUME_BUDGET_BYTES // 1024 + 1), "")

    monkeypatch.setattr(perf_local.subprocess, "run", run)
    with pytest.raises(RuntimeError, match="preserv"):
        perf_local.enforce_volume_budget()
    assert not any(command[:3] == ["docker", "volume", "rm"] for command in commands)


def test_existing_result_directory_is_never_removed(tmp_path, monkeypatch):
    destination = tmp_path / "existing"
    destination.mkdir()
    marker = destination / "prior-evidence"
    marker.write_text("keep", encoding="utf-8")
    monkeypatch.setattr(
        perf_local_results, "remove_previous_results",
        lambda *_args, **_kwargs: pytest.fail("attempted to remove previous evidence"),
        raising=False,
    )
    with pytest.raises(FileExistsError):
        perf_local_results.run_scenario(
            {"results": tmp_path, "bin_soldr": tmp_path}, "worktree-share", "medium", 1,
            destination, run_command=lambda *_args: None, host_volume_spec=lambda *_args: "",
            repo_root=tmp_path, image_runner="unused",
        )
    assert marker.read_text(encoding="utf-8") == "keep"


def test_new_run_does_not_reuse_existing_checkout_or_binary(tmp_path, monkeypatch):
    scratch = tmp_path / "perf-local"
    old_checkout = scratch / "soldr-src"
    old_checkout.mkdir(parents=True)
    marker = old_checkout / "user-work"
    marker.write_text("keep", encoding="utf-8")
    monkeypatch.setattr(perf_local, "PERF_LOCAL", scratch)
    first = perf_local.ensure_volume_dirs()
    second = perf_local.ensure_volume_dirs()
    assert first["soldr_src"] != old_checkout
    assert first["soldr_src"] != second["soldr_src"]
    assert first["bin_soldr"] != second["bin_soldr"]
    assert marker.read_text(encoding="utf-8") == "keep"


def test_source_ref_accepts_exact_commit_without_reset(tmp_path, monkeypatch):
    source = tmp_path / "owned-run" / "soldr-src"
    commands = []
    monkeypatch.setattr(perf_local, "run", lambda command, **_kwargs: commands.append(command))
    monkeypatch.setattr(perf_local, "pin_soldr_zccache_source", lambda *_args, **_kwargs: None)
    monkeypatch.setattr(perf_local, "git_head", lambda _path: "a" * 40)
    perf_local.ensure_soldr_source("a" * 40, source)
    assert commands[1] == ["git", "-C", str(source), "fetch", "--depth", "1", "origin", "a" * 40]
    assert commands[2] == ["git", "-C", str(source), "checkout", "--detach", "FETCH_HEAD"]
    assert all("reset" not in command for command in commands)

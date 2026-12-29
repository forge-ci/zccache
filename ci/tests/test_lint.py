import re
import shlex
from types import SimpleNamespace

import pytest

from ci import lint


def test_single_soldr_lint_job_replaces_sharded_dylint_and_clippy_jobs():
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(
        encoding="utf-8"
    )
    job = workflow.split("\n  lint:\n", 1)[1].split("\n  dylint-libraries:\n", 1)[0]
    assert "name: Lint (soldr lint)" in job
    assert (
        "fromJSON(needs.pool-lint.outputs.runs-on || '\"ubuntu-24.04\"')" in job
    )  # zccache#2360 leased runner + GEN-043f fallback
    assert "fromJSON(needs.ci-mode.outputs.plan || '{}').run_lint" in job
    assert "forge-ci/setup-soldr@5ec869715f2363846d7b35e6ed4340f6cb4caa5d" in job
    assert "soldr dylint" not in job
    assert "soldr lint --check --host-only" in job
    for retired in (
        "\n  fmt:\n",
        "\n  docs:\n",
        "\n  dylint:\n",
        "\n  dylint-product:\n",
        "\n  clippy:\n",
        "\n  wire-stability:\n",
        "\n  feature-matrix:\n",
        "dylint-platforms:",
        "dylint-coverage:",
    ):
        assert retired not in workflow, retired


def test_ci_lint_job_installs_targets_for_every_os_and_proves_fixture():
    # #1740 / #622: the single `lint` job runs `soldr lint --cross-dylint` across
    # all declared platforms and runs `ci.lint --dylint-fixture` via Cargo.toml
    # extras so every OS selection is linted and fixture-proven.
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(
        encoding="utf-8"
    )
    job = workflow.split("\n  lint:\n", 1)[1].split("\n  dylint-libraries:\n", 1)[0]
    for target in lint.DYLINT_OS_TARGETS.values():
        assert f"--target {target}" in job
    assert "soldr lint --check --host-only" in job
    cargo = (lint.SCRIPT_DIR / "Cargo.toml").read_text(encoding="utf-8")
    assert '"--ci-extras"' in cargo
    extras = [shlex.join(cmd) for _, cmd in lint.CI_EXTRAS]
    assert any("--dylint-fixture" in extra for extra in extras)


@pytest.mark.parametrize(
    ("platform", "expected"),
    [
        ("linux", ["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]),
        ("win32", ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"]),
        ("darwin", ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]),
    ],
)
def test_dylint_cross_targets_cover_every_other_os(monkeypatch, platform, expected):
    monkeypatch.setattr(lint.sys, "platform", platform)
    assert lint.dylint_cross_targets() == expected


def test_windows_local_dylint_cannot_return_a_green_skip(monkeypatch):
    monkeypatch.setattr(lint, "os", SimpleNamespace(name="nt"))
    assert not lint.skip_dylint_on_windows()


def test_dylint_sources_do_not_set_a_dated_toolchain_globally():
    forbidden = re.compile(
        r"""set_var\s*\(\s*["']RUSTUP_TOOLCHAIN["']\s*,\s*["']nightly-\d{4}-\d{2}-\d{2}"""
    )
    violations = [
        str(path.relative_to(lint.SCRIPT_DIR))
        for path in (lint.SCRIPT_DIR / "dylints").rglob("*.rs")
        if forbidden.search(path.read_text(encoding="utf-8"))
    ]

    assert not violations, (
        "Dylint tests must inherit the front-door toolchain instead of mutating "
        f"process-global RUSTUP_TOOLCHAIN: {violations}"
    )


def test_dylint_libraries_job_remains_in_ci_with_pinned_nightly():
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(
        encoding="utf-8"
    )
    libs_job = workflow.split("\n  dylint-libraries:\n", 1)[1].split("\n  msrv:\n", 1)[
        0
    ]
    assert "ci.lint --dylint-libraries-run" in libs_job
    assert "dylint-toolchain: nightly-2026-11-13" in libs_job
    assert 'export PATH="${CARGO_HOME}/bin:${PATH}"' not in libs_job
    assert '$(dirname "${RUSTC}")' not in libs_job


@pytest.mark.parametrize("failure", ["prepare", "list", "windows", "product"])
def test_product_baseline_fails_closed_for_setup_and_findings(monkeypatch, failure):
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(
        lint,
        "self_build_env",
        lambda: {"RUSTFLAGS": "-D warnings", "RUSTUP_TOOLCHAIN": "stable"},
    )
    monkeypatch.setattr(lint.sys, "platform", "linux")
    calls = []
    targets = ["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]

    def fake_run(command, **kwargs):
        assert "RUSTFLAGS" not in kwargs["env"]
        assert "RUSTUP_TOOLCHAIN" not in kwargs["env"]
        calls.append(command)
        failed = failure in command or (failure == "windows" and targets[0] in command)
        return SimpleNamespace(returncode=7 if failed else 0)

    def product(env, selected, *, libraries_warm):
        assert failure == "product"
        assert selected == [None, *targets]
        assert libraries_warm
        return 7

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    monkeypatch.setattr(lint, "dylint_product_pass", product)
    assert lint.lint_product_baseline() == 7
    assert calls[0] == ["soldr", "dylint", "prepare"]
    if failure == "product":
        assert calls[1:] == [
            [
                "soldr",
                "rustup",
                "target",
                "add",
                "--toolchain",
                lint.DYLINT_TOOLCHAIN,
                *targets,
            ],
            ["soldr", "rustup", "target", "add", *targets],
            ["soldr", "dylint", "list", "--all"],
        ]


def _fail_if_cargo_runs(*_args, **_kwargs):
    raise AssertionError("the dependency guard must fail before any cargo command")


@pytest.mark.parametrize("argv", [[], ["--fix"]], ids=["lint", "stop-hook-fix"])
def test_lint_rejects_a_forbidden_dependency_before_ci(monkeypatch, capsys, argv):
    # #1518: a direct running-process dependency must fail locally (./lint and
    # the Stop hook's `ci.lint --fix`), not first in CI.
    violation = (
        "forbidden direct dependency: crates/x/Cargo.toml: [dependencies] "
        "running-process -> running-process (reach it only through kernal-api, #1518)"
    )
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [violation])
    monkeypatch.setattr(lint, "run_cmd", _fail_if_cargo_runs)
    monkeypatch.setattr(lint.sys, "argv", ["lint", *argv])

    assert lint.main() == 1
    assert violation in capsys.readouterr().err


def test_lint_continues_to_soldr_lint_when_the_dependency_guard_is_clean(monkeypatch):
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    ran = []
    monkeypatch.setattr(
        lint.subprocess,
        "run",
        lambda cmd, **_: ran.append(cmd) or SimpleNamespace(returncode=0),
    )
    monkeypatch.setattr(lint.sys, "argv", ["lint", "--fix"])

    assert lint.main() == 0
    assert ran == [["soldr", "lint", "--fix"]]


def test_dylint_fixture_requires_a_finding_for_every_os(monkeypatch):
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    calls = []

    def fake_run(command, **kwargs):
        calls.append(command)
        if "violate" in command:
            return SimpleNamespace(returncode=1, stdout=lint.DYLINT_FIXTURE_FINDING)
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_dylint_fixture() == 0
    assert len(calls) == 2 * len(lint.DYLINT_OS_TARGETS)

    monkeypatch.setattr(
        lint.subprocess, "run", lambda c, **_: SimpleNamespace(returncode=0, stdout="")
    )
    assert lint.lint_dylint_fixture() == 1


def test_lint_job_uses_pinned_forge_ci_setup_soldr():
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(
        encoding="utf-8"
    )
    start = workflow.split("\n  lint:\n", 1)[1]
    block = re.split(r"\n  \S", start, maxsplit=1)[0]
    assert "forge-ci/setup-soldr@5ec869715f2363846d7b35e6ed4340f6cb4caa5d" in block
    assert "soldr lint --check --host-only" in block


@pytest.mark.parametrize(
    ("flag", "lanes"),
    [("--static-checks", [["--lane", "lint"]]), ("--docs", [["--lane", "docs"]])],
)
def test_lint_extra_flags_delegate_to_local_gate_despite_skip_env(
    monkeypatch, flag, lanes
):
    from ci import local_gate

    called = []
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setattr(local_gate, "main", lambda argv: called.append(argv) or 0)
    monkeypatch.delenv("ZCCACHE_LINT_SKIP_EXTRA", raising=False)
    monkeypatch.setattr(lint.sys, "argv", ["lint", flag])
    assert lint.main() == 0
    assert called == lanes

    called.clear()
    monkeypatch.setenv("ZCCACHE_LINT_SKIP_EXTRA", "1")
    assert lint.main() == 0
    assert called == lanes


def test_format_dylint_libraries_batches_rustfmt_by_edition(monkeypatch):
    commands = []
    monkeypatch.setattr(
        lint, "_resolve_rustfmt_command", lambda: ["/toolchain/bin/rustfmt"]
    )

    def fake_run_cmd(cmd, *, env_overrides=None):
        commands.append((cmd, env_overrides))
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(lint, "run_cmd", fake_run_cmd)
    assert lint.format_dylint_libraries() == 0
    assert len(commands) == 1
    cmd, overrides = commands[0]
    assert cmd[:4] == ["/toolchain/bin/rustfmt", "--edition", "2021", "--check"]
    assert len(cmd) > 20
    assert overrides == {lint.EnvKey.SOLDR_VERDICTS: "off"}


def test_resolve_rustfmt_command_falls_back_when_rustup_missing(monkeypatch):
    monkeypatch.setattr(lint, "which", lambda _name: None)
    monkeypatch.setattr(
        lint, "rust_tool_command", lambda tool, *args: ["soldr", tool, *args]
    )
    assert lint._resolve_rustfmt_command() == ["soldr", "rustfmt"]


def test_dylint_product_pass_isolates_target_dirs(monkeypatch, tmp_path):
    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "3")

    calls = []

    def fake_run(command, **kwargs):
        calls.append((command, kwargs["env"]))
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    targets = [None, "x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
    assert (
        lint.dylint_product_pass(
            {"CARGO_TARGET_DIR": str(tmp_path / "target")}, targets
        )
        == 0
    )
    # Each target has its own disjoint CARGO_TARGET_DIR and resolves libraries itself.
    target_dirs = {env["CARGO_TARGET_DIR"] for _, env in calls}
    assert len(target_dirs) == 3
    assert all("DYLINT_LIBRARY_PATH" not in env for _, env in calls)
    assert all("--all" in cmd and "--no-metadata" not in cmd for cmd, _ in calls)


def test_dylint_product_pass_libraries_warm_fans_out_all_targets_in_one_wave(
    monkeypatch, tmp_path
):
    import threading

    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "3")

    barrier = threading.Barrier(3, timeout=5)
    target_dirs: set[str] = set()
    lock = threading.Lock()

    def fake_run(command, **kwargs):
        with lock:
            target_dirs.add(kwargs["env"]["CARGO_TARGET_DIR"])
        # All 3 targets (host + Windows + macOS) must run concurrently in one wave.
        if kwargs["env"].get("SOLDR_VERDICTS") != "off":
            barrier.wait()
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    targets = [None, "x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
    assert (
        lint.dylint_product_pass(
            {"CARGO_TARGET_DIR": str(tmp_path / "target")},
            targets,
            libraries_warm=True,
        )
        == 0
    )
    assert len(target_dirs) == 3


def test_ci_extras_runs_all_waves_despite_skip_env(monkeypatch):
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setenv("ZCCACHE_LINT_SKIP_EXTRA", "1")
    monkeypatch.setattr(lint.sys, "argv", ["lint", "--ci-extras"])
    ran = []

    def fake_run(command, **kwargs):
        ran.append((command, kwargs["env"]))
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.main() == 0
    ran_cmds = [shlex.join(cmd) for cmd, _ in ran]
    for expected in (
        "ci.lint --static-checks",
        "ci.lint --docs",
        "ci.lint --product-baseline",
        "ci.lint --dylint-fixture",
    ):
        assert any(expected in cmd for cmd in ran_cmds), expected


def test_lint_workspace_zccache_fp_cache_hit_skips_soldr_lint(monkeypatch, tmp_path):
    cache_file = tmp_path / ".cache" / "soldr-lint-fp.json"
    monkeypatch.delenv("SOLDR_LINT_NO_CACHE", raising=False)
    monkeypatch.setattr(
        lint, "which", lambda name: "/tools/zccache" if name == "zccache" else None
    )
    monkeypatch.setattr(lint, "clean_env", lambda: {})
    calls = []

    def fake_run(cmd, **_kwargs):
        calls.append(cmd)
        return SimpleNamespace(returncode=1)

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_workspace(check=True, no_cache=False, cache_file=cache_file) == 0
    assert len(calls) == 1
    assert calls[0][:4] == ["zccache", "fp", "--cache-file", str(cache_file)]
    assert calls[0][4] == "check"


@pytest.mark.parametrize(
    ("soldr_rc", "expected_mark"),
    [(0, "mark-success"), (1, "mark-failure")],
)
def test_lint_workspace_zccache_fp_miss_marks_result(
    monkeypatch, tmp_path, soldr_rc, expected_mark
):
    cache_file = tmp_path / ".cache" / "soldr-lint-fp.json"
    monkeypatch.delenv("SOLDR_LINT_NO_CACHE", raising=False)
    monkeypatch.setattr(
        lint, "which", lambda name: "/tools/zccache" if name == "zccache" else None
    )
    monkeypatch.setattr(lint, "clean_env", lambda: {})
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    calls = []

    def fake_run(cmd, **_kwargs):
        calls.append(cmd)
        if cmd[:2] == ["soldr", "lint"]:
            return SimpleNamespace(returncode=soldr_rc)
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert (
        lint.lint_workspace(check=True, no_cache=False, cache_file=cache_file)
        == soldr_rc
    )
    assert len(calls) == 3
    assert calls[0][4] == "check"
    assert calls[1] == ["soldr", "lint", "--check"]
    assert calls[2] == ["zccache", "fp", "--cache-file", str(cache_file), expected_mark]


def test_lint_workspace_bypass_flags_skip_zccache_fp(monkeypatch, tmp_path):
    cache_file = tmp_path / ".cache" / "soldr-lint-fp.json"
    monkeypatch.setattr(lint, "which", lambda _name: "/tools/zccache")
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    calls = []
    monkeypatch.setattr(
        lint.subprocess,
        "run",
        lambda cmd, **_: calls.append(cmd) or SimpleNamespace(returncode=0),
    )

    monkeypatch.delenv("SOLDR_LINT_NO_CACHE", raising=False)
    assert lint.lint_workspace(check=True, no_cache=True, cache_file=cache_file) == 0
    assert calls == [["soldr", "lint", "--check"]]

    calls.clear()
    monkeypatch.setenv("SOLDR_LINT_NO_CACHE", "1")
    assert lint.lint_workspace(check=True, no_cache=False, cache_file=cache_file) == 0
    assert calls == [["soldr", "lint", "--check"]]


def test_lint_workspace_falls_through_when_zccache_fp_errors(monkeypatch, tmp_path):
    cache_file = tmp_path / ".cache" / "soldr-lint-fp.json"
    monkeypatch.delenv("SOLDR_LINT_NO_CACHE", raising=False)
    monkeypatch.setattr(lint, "which", lambda _name: "/tools/zccache")
    monkeypatch.setattr(lint, "clean_env", lambda: {})
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    calls = []

    def fake_run(cmd, **_kwargs):
        calls.append(cmd)
        return SimpleNamespace(returncode=2 if cmd[0] == "zccache" else 0)

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_workspace(check=True, no_cache=False, cache_file=cache_file) == 0
    assert len(calls) == 2
    assert calls[0][0] == "zccache"
    assert calls[1] == ["soldr", "lint", "--check"]

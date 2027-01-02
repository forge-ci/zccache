import os
import re
import shlex
from pathlib import Path
from types import SimpleNamespace

import pytest

from ci import lint
from ci.lint_records import DylintPass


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
    assert "forge-ci/setup-soldr@dev" in job
    assert "soldr dylint prepare" in job
    assert "soldr lint --check" in job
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
    assert "soldr lint --check" in job
    cargo = (lint.SCRIPT_DIR / "Cargo.toml").read_text(encoding="utf-8")
    assert '"--ci-extras"' in cargo
    extras = [shlex.join(extra.argv) for extra in lint.CI_EXTRAS]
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
    for manifest in (lint.SCRIPT_DIR / "dylints").glob("*/Cargo.toml"):
        text = manifest.read_text(encoding="utf-8")
        assert 'dylint_linting = "=6.8.0"' in text
        assert 'dylint_testing = "=6.8.0"' in text
    assert 'export PATH="${CARGO_HOME}/bin:${PATH}"' not in libs_job
    assert '$(dirname "${RUSTC}")' not in libs_job


def test_dylint_env_puts_selected_toolchain_first(monkeypatch):
    base_env = {"PATH": os.pathsep.join(["stable-bin", "other-bin"])}
    rustup = Path("host-shims") / "rustup"

    monkeypatch.setattr(lint, "self_build_env", lambda: base_env.copy())
    monkeypatch.setattr(
        lint,
        "which",
        lambda name: str(rustup) if name == "rustup" else None,
    )

    env = lint.dylint_env()

    assert env["RUSTUP_TOOLCHAIN"] == lint.DYLINT_TOOLCHAIN
    assert env["PATH"].split(os.pathsep)[0] == str(rustup.parent)


def test_lint_dylint_only_uses_managed_fast_path_and_fails_closed(monkeypatch):
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(
        lint,
        "self_build_env",
        lambda: {"RUSTFLAGS": "-D warnings", "RUSTUP_TOOLCHAIN": "1.100.1"},
    )
    attempts = iter(
        [
            SimpleNamespace(returncode=0, stdout="", stderr=""),
            SimpleNamespace(returncode=1, stdout="", stderr="finding\n"),
        ]
    )
    calls = []

    def fake_run(command, **kwargs):
        calls.append((command, kwargs))
        return next(attempts)

    monkeypatch.setattr(lint.subprocess, "run", fake_run)

    assert lint.lint_dylint_only() == 1
    assert len(calls) == 2
    assert calls[0][0] == ["soldr", "dylint", "prepare"]
    assert calls[1][0] == [
        "soldr",
        "dylint",
        "--all",
        "--",
        "--workspace",
        "--lib",
        "--bins",
    ]
    assert "RUSTFLAGS" not in calls[1][1]["env"]
    assert "RUSTUP_TOOLCHAIN" not in calls[1][1]["env"]


def test_lint_dylint_only_fails_closed_on_a_cross_target_finding(monkeypatch):
    # #1740: a Windows-only finding must fail local lint on a Linux host.
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    monkeypatch.setattr(lint.sys, "platform", "linux")
    calls = []

    def fake_run(command, **kwargs):
        calls.append(command)
        failed = "x86_64-pc-windows-msvc" in command and "dylint" in command
        return SimpleNamespace(returncode=1 if failed else 0, stdout="", stderr="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)

    assert lint.lint_dylint_only() == 1
    workspace = ["soldr", "dylint", "--all", "--", "--workspace", "--lib", "--bins"]
    assert calls == [
        ["soldr", "dylint", "prepare"],
        workspace,
        [
            "soldr",
            "rustup",
            "target",
            "add",
            "--toolchain",
            lint.DYLINT_TOOLCHAIN,
            "x86_64-pc-windows-msvc",
            "aarch64-apple-darwin",
        ],
        [*workspace, "--target", "x86_64-pc-windows-msvc"],
    ]


@pytest.mark.parametrize("pass_name", ["all", "default", "product"])
def test_split_dylint_passes_preserve_every_os_and_product_check(
    monkeypatch, pass_name
):
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    monkeypatch.setattr(lint.sys, "platform", "linux")
    calls = []
    product_targets = []

    def fake_run(command, **kwargs):
        if command == ["soldr", "dylint", "list", "--all"]:
            # A cached verdict can outlive the shared objects it listed.
            assert kwargs["env"].get("SOLDR_VERDICTS") == "off"
        calls.append(command)
        return SimpleNamespace(returncode=0)

    def product(env, targets, **_kwargs):
        product_targets.extend(targets)
        return 7  # A product finding must propagate through either entry point.

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    monkeypatch.setattr(lint, "dylint_product_pass", product)
    assert lint.lint_dylint_only(DylintPass(pass_name)) == (
        0 if pass_name == "default" else 7
    )
    analyses = [c for c in calls if "--all" in c and "list" not in c]
    targets = [
        c[c.index("--target") + 1] if "--target" in c else None for c in analyses
    ]
    expected = [None, "x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
    assert targets == ([] if pass_name == "product" else expected)
    assert product_targets == ([] if pass_name == "default" else expected)
    assert (["soldr", "dylint", "list", "--all"] in calls) == (pass_name == "product")
    active_add = [
        "soldr",
        "rustup",
        "target",
        "add",
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
    ]
    assert (active_add in calls) == (pass_name in ("all", "product"))


@pytest.mark.parametrize(
    "pass_name", ["all", "default", "product", "cross", "combined"]
)
def test_dylint_cli_selects_the_requested_pass(monkeypatch, pass_name):
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setattr(
        lint.sys, "argv", ["lint", "--dylint-only", "--pass", pass_name]
    )
    calls = []
    monkeypatch.setattr(
        lint, "lint_dylint_only", lambda selected: calls.append(selected) or 7
    )
    assert lint.main() == 7
    assert calls == [DylintPass(pass_name)]


def test_dylint_command_keeps_the_plugin_subcommand(monkeypatch):
    executable = "/opt/dylint"
    monkeypatch.setattr(lint, "which", lambda _: executable)

    assert lint.dylint_command() == [
        executable,
        "dylint",
        "--all",
        "--workspace",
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
    assert ran == [["soldr", "lint", "--fix", "--skip", "py-policy"]]


def test_cross_pass_leaves_the_host_pass_to_soldr_lint(monkeypatch):
    """`soldr lint`'s built-in Dylint step runs the host pass; the extra
    covers only the other OSes, never the product ratchet."""
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    monkeypatch.setattr(lint.sys, "platform", "linux")
    calls = []
    monkeypatch.setattr(
        lint.subprocess,
        "run",
        lambda c, **_: calls.append(c) or SimpleNamespace(returncode=0),
    )
    monkeypatch.setattr(
        lint, "dylint_product_pass", lambda *_: pytest.fail("product ran")
    )
    assert lint.lint_dylint_only(DylintPass.CROSS) == 0
    analyses = [c for c in calls if "--all" in c]
    assert [c[c.index("--target") + 1] for c in analyses] == [
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
    ]


def test_clippy_hosted_runs_hosted_features_and_spawn_ownership(monkeypatch):
    commands = []
    target_dirs = []
    monkeypatch.setattr(lint, "cargo_command", lambda *args: ["soldr", "cargo", *args])
    monkeypatch.setattr(
        lint, "self_build_env", lambda: {"CARGO_TARGET_DIR": "/base/target"}
    )

    def fake_run(command, **kwargs):
        commands.append(command)
        target_dirs.append(kwargs["env"]["CARGO_TARGET_DIR"])
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_clippy_hosted() == 0
    assert sorted(c[1:] for c in commands) == sorted(
        [
            [
                "cargo",
                f"+{lint.DYLINT_TOOLCHAIN}",
                "clippy",
                "--workspace",
                "--all-targets",
                "--features",
                ",".join(lint.CLIPPY_HOSTED_FEATURES),
                "--",
                "-D",
                "warnings",
            ],
            [
                "cargo",
                f"+{lint.DYLINT_TOOLCHAIN}",
                "clippy",
                "-p",
                "zccache-daemon-core",
                "--all-targets",
                "--features",
                "test-support",
                "--",
                "-A",
                "clippy::all",
                "-D",
                "clippy::disallowed_methods",
            ],
        ]
    )
    assert len(set(target_dirs)) == 2
    assert "/base/target" in target_dirs
    assert any(
        "lint-targets" in td and "clippy-hosted-spawn-ownership" in td
        for td in target_dirs
    )
    assert not (lint.SCRIPT_DIR / ".github/workflows/clippy.yml").exists()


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
    assert "forge-ci/setup-soldr@dev" in block
    assert "soldr lint --check" in block


@pytest.mark.parametrize(
    ("flag", "lanes"),
    [("--static-checks", [["--lane", "lint"]]), ("--docs", [["--lane", "docs"]])],
)
def test_lint_extra_flags_delegate_to_local_gate_and_honor_skip_env(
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
    assert called == []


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
        # Soldr takes an exclusive library-store lock for every builder.
        assert "--no-build" in command[: command.index("--")]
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


def test_ci_extras_cannot_be_skipped_by_legacy_env(monkeypatch):
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setenv("ZCCACHE_LINT_SKIP_EXTRA", "1")
    monkeypatch.delenv("SOLDR_LINT_PARALLELISM", raising=False)
    monkeypatch.setattr(lint.sys, "argv", ["lint", "--ci-extras"])
    ran = []

    def fake_run(command, **kwargs):
        ran.append((command, kwargs["env"]))
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.main() == 0
    assert all("SOLDR_LINT_PARALLELISM" not in env for _, env in ran)
    ran_cmds = [shlex.join(cmd) for cmd, _ in ran]
    for expected in (
        "ci.lint --static-checks",
        "ci.lint --docs",
        "ci.lint --clippy-hosted --all-platforms --after-combined",
        "ci.lint --dylint-only --pass combined",
        "ci.lint --dylint-fixture",
    ):
        assert any(expected in cmd for cmd in ran_cmds), expected
    # The combined pass runs one leg per OS; cfg gates are no finer than that.
    assert not any("--pass combined --all-platforms" in cmd for cmd in ran_cmds)


def _record_lint_runs(monkeypatch, tmp_path, returncode=0):
    runs = []
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "cargo_command", lambda *args: ["soldr", "cargo", *args])
    monkeypatch.setattr(
        lint, "self_build_env", lambda: {"CARGO_TARGET_DIR": str(tmp_path)}
    )

    def fake_run(command, **kwargs):
        runs.append((command, kwargs["env"]))
        failed = returncode if "--with-clippy=lib,bins" in command else 0
        return SimpleNamespace(returncode=failed, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    return runs


def test_combined_pass_runs_both_lint_sets_once_per_os(monkeypatch, tmp_path):
    runs = _record_lint_runs(monkeypatch, tmp_path)
    assert lint.lint_dylint_only(DylintPass.COMBINED) == 0
    combined = [(c, env) for c, env in runs if "--with-clippy=lib,bins" in c]
    targets = [c[c.index("--target") + 1] for c, _ in combined]
    assert sorted(targets) == sorted(lint.DYLINT_OS_TARGETS.values())
    for command, env in combined:
        assert {"--all", "--fail-on-no-libraries"} <= set(command)
        assert {"--workspace", "--keep-going", "--all-targets"} <= set(command)
        assert ",".join(lint.CLIPPY_HOSTED_FEATURES) in command
        assert env["DYLINT_RUSTFLAGS"] == "-D warnings"
    assert len({env["CARGO_TARGET_DIR"] for _, env in combined}) == len(combined)
    # `--no-build` needs the libraries first.
    commands = [c for c, _ in runs]
    assert commands.index(["soldr", "dylint", "list", "--all"]) < commands.index(
        combined[0][0]
    )


def test_combined_pass_fails_on_a_finding(monkeypatch, tmp_path):
    _record_lint_runs(monkeypatch, tmp_path, returncode=101)
    assert lint.lint_dylint_only(DylintPass.COMBINED) == 101


def test_clippy_still_checks_every_target_the_combined_pass_skips(
    monkeypatch, tmp_path
):
    runs = _record_lint_runs(monkeypatch, tmp_path)
    assert lint.lint_clippy_hosted(all_platforms=True, after_combined=True) == 0
    workspace, ownership = set(), set()
    for command, _ in runs:
        selected = workspace if "--workspace" in command else ownership
        selected.add(command[command.index("--target") + 1])
    assert workspace | set(lint.DYLINT_OS_TARGETS.values()) == set(
        lint.release_targets()
    )
    assert not workspace & set(lint.DYLINT_OS_TARGETS.values())
    assert ownership == set(lint.release_targets())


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
    assert calls[1] == ["soldr", "lint", "--check", "--skip", "py-policy"]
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
    assert calls == [["soldr", "lint", "--check", "--skip", "py-policy"]]

    calls.clear()
    monkeypatch.setenv("SOLDR_LINT_NO_CACHE", "1")
    assert lint.lint_workspace(check=True, no_cache=False, cache_file=cache_file) == 0
    assert calls == [["soldr", "lint", "--check", "--skip", "py-policy"]]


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
    assert calls[1] == ["soldr", "lint", "--check", "--skip", "py-policy"]

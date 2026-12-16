import os
import re
from pathlib import Path
from types import SimpleNamespace

import pytest

from ci import lint


def test_single_soldr_lint_job_replaces_sharded_dylint_and_clippy_jobs():
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    job = workflow.split("\n  lint:\n", 1)[1].split("\n  dylint-libraries:\n", 1)[0]
    assert "name: Lint (soldr lint)" in job
    assert "fromJSON(needs.pool-lint.outputs.runs-on)" in job  # zccache#2360 leased runner
    assert "needs.ci-mode.outputs.skip_lint != 'true'" in job
    assert "forge-ci/setup-soldr@8b802fd904bd0881985af22e9d19239249f3145e" in job
    assert "soldr dylint prepare" in job
    assert "soldr lint rust --check --host-only" in job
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
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    job = workflow.split("\n  lint:\n", 1)[1].split("\n  dylint-libraries:\n", 1)[0]
    for target in lint.DYLINT_OS_TARGETS.values():
        assert f"--target {target}" in job
    assert "soldr lint rust --check --host-only" in job
    cargo = (lint.SCRIPT_DIR / "Cargo.toml").read_text(encoding="utf-8")
    assert '"--ci-extras"' in cargo
    extras = [" ".join(cmd) for _, cmd in lint.CI_EXTRAS]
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
    libs_job = workflow.split("\n  dylint-libraries:\n", 1)[1].split("\n  msrv:\n", 1)[0]
    assert "ci.lint --dylint-libraries-run" in libs_job
    assert "dylint-toolchain: nightly-2026-11-13" in libs_job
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


def test_ensure_dylint_aliases_copies_each_bare_library_once(monkeypatch, tmp_path):
    monkeypatch.setattr(lint, "SCRIPT_DIR", tmp_path)
    release = (
        tmp_path
        / "target"
        / "dylint"
        / "libraries"
        / lint.DYLINT_TOOLCHAIN
        / "release"
    )
    release.mkdir(parents=True)
    library = release / "libban_std_pathbuf.so"
    library.write_bytes(b"dylint fixture")

    assert lint.ensure_dylint_aliases()
    alias = release / f"libban_std_pathbuf@{lint.DYLINT_TOOLCHAIN}.so"
    assert alias.read_bytes() == b"dylint fixture"
    assert not lint.ensure_dylint_aliases()


def test_lint_dylint_only_uses_managed_fast_path_and_fails_closed(monkeypatch):
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "self_build_env", lambda: {"RUSTFLAGS": "-D warnings", "RUSTUP_TOOLCHAIN": "1.100.1"})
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
    assert calls[1][0] == ["soldr", "dylint", "--all", "--", "--workspace", "--lib", "--bins"]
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
            "soldr", "rustup", "target", "add",
            "--toolchain", lint.DYLINT_TOOLCHAIN,
            "x86_64-pc-windows-msvc", "aarch64-apple-darwin",
        ],
        [*workspace, "--target", "x86_64-pc-windows-msvc"],
    ]


@pytest.mark.parametrize("pass_name", ["all", "default", "product"])
def test_split_dylint_passes_preserve_every_os_and_product_check(monkeypatch, pass_name):
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    monkeypatch.setattr(lint.sys, "platform", "linux")
    calls = []
    product_targets = []

    def fake_run(command, **kwargs):
        calls.append(command)
        return SimpleNamespace(returncode=0)

    def product(env, targets):
        product_targets.extend(targets)
        return 7  # A product finding must propagate through either entry point.

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    monkeypatch.setattr(lint, "dylint_product_pass", product)
    assert lint.lint_dylint_only(pass_name) == (0 if pass_name == "default" else 7)
    analyses = [c for c in calls if "--all" in c and "list" not in c]
    targets = [c[c.index("--target") + 1] if "--target" in c else None for c in analyses]
    expected = [None, "x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
    assert targets == ([] if pass_name == "product" else expected)
    assert product_targets == ([] if pass_name == "default" else expected)
    assert (["soldr", "dylint", "list", "--all"] in calls) == (pass_name == "product")
    active_add = [
        "soldr", "rustup", "target", "add",
        "x86_64-pc-windows-msvc", "aarch64-apple-darwin",
    ]
    assert (active_add in calls) == (pass_name in ("all", "product"))


@pytest.mark.parametrize("pass_name", ["all", "default", "product", "cross"])
def test_dylint_cli_selects_the_requested_pass(monkeypatch, pass_name):
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setattr(lint.sys, "argv", ["lint", "--dylint-only", "--pass", pass_name])
    calls = []
    monkeypatch.setattr(lint, "lint_dylint_only", lambda selected: calls.append(selected) or 7)
    assert lint.main() == 7
    assert calls == [pass_name]


def test_dylint_command_keeps_the_plugin_subcommand(monkeypatch):
    executable = "/opt/dylint"
    monkeypatch.setattr(lint, "which", lambda _: executable)

    assert lint.dylint_command() == [
        executable,
        "dylint",
        "--all",
        "--workspace",
    ]


def test_ensure_dylint_aliases_honors_configured_target_dir(tmp_path, monkeypatch):
    release_dir = (
        tmp_path
        / "dylint"
        / "libraries"
        / "nightly-2026-03-26-x86_64-unknown-linux-gnu"
        / "release"
    )
    release_dir.mkdir(parents=True)
    library = release_dir / "libexample.so"
    library.write_bytes(b"dylint")
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path))

    assert lint.ensure_dylint_aliases()
    alias = release_dir / (
        "libexample@nightly-2026-03-26-x86_64-unknown-linux-gnu.so"
    )
    assert alias.read_bytes() == b"dylint"

    library.write_bytes(b"updated dylint")
    assert lint.ensure_dylint_aliases()
    assert alias.read_bytes() == b"updated dylint"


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


def test_lint_continues_to_cargo_when_the_dependency_guard_is_clean(monkeypatch):
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    # Hermetic: the ci/tests runner has no soldr on PATH, and cargo_command
    # resolves it before run_cmd would ever see the command.
    monkeypatch.setattr(lint, "cargo_command", lambda *args: ["cargo", *args])
    ran = []
    monkeypatch.setattr(
        lint, "run_cmd", lambda cmd: ran.append(cmd) or SimpleNamespace(returncode=0)
    )
    monkeypatch.setattr(lint.sys, "argv", ["lint", "--fix"])

    assert lint.main() == 0
    assert ran, "a clean guard must fall through to fmt and clippy"


def test_cross_pass_leaves_the_host_pass_to_soldr_lint(monkeypatch):
    """`soldr lint`'s built-in Dylint step runs the host pass; the extra
    covers only the other OSes, never the product ratchet."""
    monkeypatch.setattr(lint, "which", lambda _: "/tools/soldr")
    monkeypatch.setattr(lint, "self_build_env", lambda: {})
    monkeypatch.setattr(lint.sys, "platform", "linux")
    calls = []
    monkeypatch.setattr(
        lint.subprocess, "run", lambda c, **_: calls.append(c) or SimpleNamespace(returncode=0)
    )
    monkeypatch.setattr(lint, "dylint_product_pass", lambda *_: pytest.fail("product ran"))
    assert lint.lint_dylint_only("cross") == 0
    analyses = [c for c in calls if "--all" in c]
    assert [c[c.index("--target") + 1] for c in analyses] == [
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
    ]


def test_clippy_hosted_runs_hosted_features_and_spawn_ownership(monkeypatch):
    commands = []
    target_dirs = []
    monkeypatch.setattr(lint, "cargo_command", lambda *args: ["soldr", "cargo", *args])
    monkeypatch.setattr(lint, "self_build_env", lambda: {"CARGO_TARGET_DIR": "/base/target"})

    def fake_run(command, **kwargs):
        commands.append(command)
        target_dirs.append(kwargs["env"]["CARGO_TARGET_DIR"])
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_clippy_hosted() == 0
    assert sorted(c[1:] for c in commands) == sorted([
        [
            "cargo",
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
    ])
    assert len(set(target_dirs)) == 2
    assert "/base/target" in target_dirs
    assert any("lint-targets" in td and "clippy-hosted-spawn-ownership" in td for td in target_dirs)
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
    workflow = (lint.SCRIPT_DIR / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    start = workflow.split("\n  lint:\n", 1)[1]
    block = re.split(r"\n  \S", start, maxsplit=1)[0]
    assert "forge-ci/setup-soldr@8b802fd904bd0881985af22e9d19239249f3145e" in block
    assert "soldr lint rust --check --host-only" in block


@pytest.mark.parametrize(
    ("flag", "lanes"),
    [("--static-checks", [["--lane", "py-static", "--lane", "lint"]]), ("--docs", [["--lane", "docs"]])],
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
    monkeypatch.setattr(lint, "_resolve_rustfmt_command", lambda: ["/toolchain/bin/rustfmt"])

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
    monkeypatch.setattr(lint, "rust_tool_command", lambda tool, *args: ["soldr", tool, *args])
    assert lint._resolve_rustfmt_command() == ["soldr", "rustfmt"]


def test_dylint_product_pass_isolates_target_dirs_and_reuses_prebuilt(monkeypatch, tmp_path):
    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    prebuilt = tmp_path / "libs"
    prebuilt.mkdir()
    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    monkeypatch.setattr(lint, "_prebuilt_workspace_dylint_dir", lambda _env: prebuilt)
    monkeypatch.setenv("SOLDR_LINT_PARALLELISM", "3")

    calls = []

    def fake_run(command, **kwargs):
        calls.append((command, kwargs["env"]))
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    targets = [None, "x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
    assert lint.dylint_product_pass({"CARGO_TARGET_DIR": str(tmp_path / "target")}, targets) == 0
    # Each target runs with prebuilt DYLINT_LIBRARY_PATH and its own disjoint CARGO_TARGET_DIR.
    target_dirs = {env["CARGO_TARGET_DIR"] for _, env in calls}
    assert len(target_dirs) == 3
    assert all(env["DYLINT_LIBRARY_PATH"] == str(prebuilt) for _, env in calls)
    assert all("--no-metadata" in cmd for cmd, _ in calls)


def test_dylint_product_pass_loads_only_declared_libraries_from_shared_store(monkeypatch, tmp_path):
    """The prebuilt dir is soldr's shared store entry (soldr#4030), which can
    hold stale libraries another checkout built there. `--all` with
    `DYLINT_LIBRARY_PATH` would load every one of them, so a foreign lint
    (clud's ban_manual_slash_normalize) failed zccache's product baseline."""
    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    prebuilt = tmp_path / "libs"
    prebuilt.mkdir()
    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    monkeypatch.setattr(lint, "_prebuilt_workspace_dylint_dir", lambda _env: prebuilt)
    monkeypatch.setattr(lint, "dylint_library_names", lambda: ["ban_one", "ban_two"])

    calls = []

    def fake_run(command, **kwargs):
        calls.append(command)
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.dylint_product_pass({"CARGO_TARGET_DIR": str(tmp_path / "target")}, [None]) == 0
    assert calls
    for cmd in calls:
        assert "--all" not in cmd
        head = cmd[: cmd.index("--")]
        assert [head[i + 1] for i, arg in enumerate(head) if arg == "--lib"] == [
            "ban_one",
            "ban_two",
        ]


def test_dylint_library_names_reads_declared_package_names():
    names = lint.dylint_library_names()
    assert names == sorted(names)
    assert "ban_std_pathbuf" in names
    assert "ban_manual_slash_normalize" not in names


def test_prebuilt_dylint_dirs_support_per_library_hashed_layout(monkeypatch, tmp_path):
    """Dylint 6.6 / soldr 0.9.68 places each library in its own `<name>-<hash>/release` dir."""
    monkeypatch.setattr(lint, "dylint_library_names", lambda: ["ban_one", "ban_std_pathbuf"])
    libs_root = tmp_path / "dylint" / "libraries"
    dir_one = libs_root / "ban_one-aaaa1111" / "release"
    dir_two = libs_root / "ban_std_pathbuf-bbbb2222" / "release"
    dir_one.mkdir(parents=True)
    dir_two.mkdir(parents=True)
    triple = f"{lint.DYLINT_TOOLCHAIN}-x86_64-unknown-linux-gnu"
    (dir_one / f"libban_one@{triple}.so").write_bytes(b"one")
    (dir_two / f"libban_std_pathbuf@{triple}.so").write_bytes(b"two")

    env = {"CARGO_TARGET_DIR": str(tmp_path)}
    # Bare `.so` alongside `@<nightly>` must not trigger bogus `@<lib>-<hash>` aliases.
    (dir_one / "libban_one.so").write_bytes(b"one")
    ws_path = lint._prebuilt_workspace_dylint_dir(env)
    assert not (dir_one / "libban_one@ban_one-aaaa1111.so").exists()
    assert ws_path == os.pathsep.join([str(dir_one), str(dir_two)])
    assert lint._prebuilt_fixture_library_dir(env) == dir_two


def test_prebuilt_dir_requires_every_declared_library_not_a_count(monkeypatch, tmp_path):
    toolchain = f"{lint.DYLINT_TOOLCHAIN}-x86_64-unknown-linux-gnu"
    release = tmp_path / "target" / "dylint" / "libraries" / toolchain / "release"
    release.mkdir(parents=True)
    monkeypatch.setattr(lint, "ensure_dylint_aliases", lambda: None)
    monkeypatch.setattr(lint, "dylint_library_names", lambda: ["ban_one", "ban_two"])
    # Two foreign libraries reach the declared count but not the declared names.
    for name in ("ban_foreign_a", "ban_foreign_b", "ban_one"):
        (release / f"lib{name}@{toolchain}.so").write_bytes(b"")
    env = {"CARGO_TARGET_DIR": str(tmp_path / "target")}
    assert lint._prebuilt_workspace_dylint_dir(env) is None
    (release / f"libban_two@{toolchain}.so").write_bytes(b"")
    assert lint._prebuilt_workspace_dylint_dir(env) == release


def test_ci_extras_runs_all_waves_and_honors_skip_env(monkeypatch):
    real_lint_ci_extras = lint.lint_ci_extras
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setenv("ZCCACHE_LINT_SKIP_EXTRA", "1")
    monkeypatch.setattr(lint.sys, "argv", ["lint", "--ci-extras"])
    monkeypatch.setattr(lint, "lint_ci_extras", lambda: pytest.fail("should skip"))
    assert lint.main() == 0

    monkeypatch.setattr(lint, "lint_ci_extras", real_lint_ci_extras)
    monkeypatch.delenv("ZCCACHE_LINT_SKIP_EXTRA", raising=False)
    ran = []

    def fake_run(command, **kwargs):
        ran.append((command, kwargs["env"]))
        return SimpleNamespace(returncode=0, stdout="")

    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_ci_extras() == 0
    ran_cmds = [" ".join(cmd) for cmd, _ in ran]
    for expected in (
        "ci.lint --static-checks",
        "ci.lint --docs",
        "ci.lint --clippy-hosted",
        "ci.lint --dylint-only --pass product",
        "ci.lint --dylint-fixture",
    ):
        assert any(expected in cmd for cmd in ran_cmds), expected

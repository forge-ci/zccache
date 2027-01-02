import subprocess
from collections import Counter
from dataclasses import dataclass

from ci import lint
from ci.lint_records import FindingKey, ProductFindings


def _captured_envs(monkeypatch, configured: str | None) -> list[dict[str, str]]:
    envs: list[dict[str, str]] = []

    def fake_run(command, **kwargs):
        envs.append(kwargs["env"])
        return subprocess.CompletedProcess(command, 0)

    if configured is None:
        monkeypatch.delenv("SOLDR_DYLINT_CONFIGURED_TOOLCHAIN", raising=False)
    else:
        monkeypatch.setenv("SOLDR_DYLINT_CONFIGURED_TOOLCHAIN", configured)
    monkeypatch.setenv("SOLDR_DYLINT_TOOLCHAIN", "leaked-from-parent")
    monkeypatch.setattr(lint, "which", lambda name: f"/usr/bin/{name}")
    monkeypatch.setattr(lint, "dylint_cross_targets", lambda: [])
    monkeypatch.setattr(lint, "dylint_product_pass", lambda env, targets: 0)
    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_dylint_only() == 0
    assert envs
    return envs


def test_setup_soldr_run_leaves_the_dylint_scope_to_soldr(monkeypatch) -> None:
    """SOLDR_DYLINT_TOOLCHAIN marks a *nested* Dylint scope. Under setup-soldr it
    must be absent, or soldr never writes the success marker and setup-soldr
    skips the dylint-cache and dylint-output-cache saves."""
    for env in _captured_envs(monkeypatch, "nightly-2026-11-13"):
        assert "SOLDR_DYLINT_TOOLCHAIN" not in env


def test_local_run_still_pins_the_dylint_toolchain(monkeypatch) -> None:
    for env in _captured_envs(monkeypatch, None):
        assert env["SOLDR_DYLINT_TOOLCHAIN"] == lint.DYLINT_TOOLCHAIN


def test_parse_counts_located_warnings_and_ignores_summaries() -> None:
    output = (
        "warning: raw wait\n   --> crates/a/src/x.rs:1:2\n"
        "warning: `a` (lib) generated 2 warnings\n"
        " 88.1 warning: raw wait\n  --> crates/a/src/x.rs:9:2\n"
    )
    assert lint.parse_feature_findings(output) == {
        FindingKey("crates/a/src/x.rs", "raw wait"): 2
    }


def test_ratchet_rejects_new_findings_and_stale_entries() -> None:
    key = FindingKey("crates/a/src/x.rs", "raw wait")
    assert lint.compare_feature_findings(Counter({key: 1}), Counter({key: 1})) == []
    assert (
        "new" in lint.compare_feature_findings(Counter({key: 2}), Counter({key: 1}))[0]
    )
    assert "shrink" in lint.compare_feature_findings(Counter(), Counter({key: 1}))[0]


def _json_warning(path: str, message: str, code: str, line: int = 1) -> str:
    import json

    return json.dumps(
        {
            "reason": "compiler-message",
            "message": {
                "level": "warning",
                "message": message,
                "code": {"code": code},
                "rendered": "",
                "spans": [
                    {
                        "is_primary": True,
                        "file_name": path,
                        "line_start": line,
                        "column_start": 1,
                    }
                ],
            },
        }
    )


def test_product_pass_keeps_verdicts_and_reruns_only_on_a_silent_hit(
    monkeypatch, tmp_path
) -> None:
    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    envs = []

    def fake_run(command, **kwargs):
        envs.append(kwargs["env"])
        return subprocess.CompletedProcess(command, 0, stdout="")

    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.dylint_product_pass({}, [None]) == 0
    assert "SOLDR_VERDICTS" not in envs[0]
    assert envs[1]["SOLDR_VERDICTS"] == "off"
    assert len(envs) == 2


def test_parse_handles_ci_forced_color() -> None:
    output = (
        "\x1b[1m\x1b[33mwarning\x1b[0m\x1b[1m: raw wait\x1b[0m\n"
        "   \x1b[1m\x1b[94m--> \x1b[0mcrates/a/src/x.rs:1:2\n"
    )
    assert lint.parse_feature_findings(output) == {
        FindingKey("crates/a/src/x.rs", "raw wait"): 1
    }


def test_product_wait_lint_fails_from_the_single_capped_run(
    monkeypatch, tmp_path
) -> None:
    baseline = tmp_path / "baseline.txt"
    baseline.write_text("", encoding="utf-8")
    commands = []
    out = "\n".join(
        [_json_warning("crates/a/src/x.rs", "raw wait", "ban_unbounded_sync")]
    )

    def fake_run(command, **kwargs):
        commands.append(command)
        return subprocess.CompletedProcess(command, 0, stdout=out)

    monkeypatch.setattr(lint, "DYLINT_FEATURE_BASELINE", baseline)
    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.dylint_product_pass({}, [None, "x86_64-pc-windows-msvc"]) == 1
    assert len(commands) == 1
    assert "--message-format=json" in commands[0]
    assert not any("dylints/ban_unbounded_sync" in c for c in commands)


def test_json_findings_split_ratcheted_from_strict() -> None:
    out = "\n".join(
        [
            _json_warning(
                "crates/a/src/x.rs",
                "host-platform cfg selection",
                "enforce_platform_boundary",
            ),
            _json_warning(
                "crates/a/src/x.rs",
                "host-platform cfg selection",
                "enforce_platform_boundary",
            ),
            _json_warning(
                "crates/a/src/x.rs",
                "host-platform cfg selection",
                "enforce_platform_boundary",
                line=9,
            ),
            _json_warning("crates/b/src/y.rs", "guard", "ban_guard_across_await"),
            _json_warning("crates/c/src/z.rs", "use NormalizedPath", "ban_std_pathbuf"),
            "   Compiling a v0.1.0",
        ]
    )
    found = lint.parse_json_findings(out)
    assert found == ProductFindings(
        Counter({FindingKey("crates/a/src/x.rs", "host-platform cfg selection"): 2}),
        [
            "crates/b/src/y.rs: guard (ban_guard_across_await)",
            "crates/c/src/z.rs: use NormalizedPath (ban_std_pathbuf)",
        ],
        seen=True,
    )


def test_clippy_only_entrypoint_runs_both_feature_selections(monkeypatch) -> None:
    commands = []
    monkeypatch.setenv("PATH", "")
    monkeypatch.setattr(lint, "cargo_command", lambda *args: ["soldr", "cargo", *args])

    def capture(command):
        commands.append(command)
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(lint.sys, "argv", ["lint", "--clippy-only"])
    monkeypatch.setattr(lint, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(lint.check_kernal_api_baseline, "check", lambda: [])
    monkeypatch.setattr(lint, "lint_workspace", lambda: 99)
    monkeypatch.setattr(lint, "run_cmd", capture)
    assert lint.main() == 0
    assert len(commands) == 2
    assert all(
        "clippy" in command and "--all-targets" in command for command in commands
    )
    assert "--features" not in commands[0]
    assert ",".join(lint.CLIPPY_HOSTED_FEATURES) in commands[1]


@dataclass(frozen=True)
class _Run:
    command: list[str]
    driver_path: str | None
    dylint_home: str | None


def test_library_tests_use_soldrs_own_driver_directory(monkeypatch, tmp_path) -> None:
    """Soldr never fills a caller's directory (soldr#6026), so an inherited one
    must not reach `prepare`, and the tests must read soldr's."""
    drivers = tmp_path / "dylint" / "drivers" / "v6.8.0"
    runs: list[_Run] = []

    def fake_run(command, **kwargs):
        env = kwargs["env"]
        runs.append(
            _Run(command, env.get("DYLINT_DRIVER_PATH"), env.get("DYLINT_HOME"))
        )
        return subprocess.CompletedProcess(command, 0, stdout="", stderr="")

    inherited = {
        "SOLDR_CACHE_DIR": str(tmp_path),
        "DYLINT_DRIVER_PATH": "/caller",
        "DYLINT_HOME": "/caller",
    }
    monkeypatch.setattr(lint, "dylint_tool_env", lambda: dict(inherited))
    monkeypatch.setattr(lint, "_dylint_cargo_shim", lambda _env: None)
    monkeypatch.setattr(lint.subprocess, "run", fake_run)
    assert lint.lint_dylint_libraries() == 1, "a missing driver must fail"
    assert runs == [_Run(["soldr", "dylint", "prepare"], None, None)]

    driver = drivers / lint.DYLINT_TOOLCHAIN / "dylint-driver"
    driver.parent.mkdir(parents=True)
    driver.touch()
    assert lint.lint_dylint_libraries() == 0
    tests = [run.driver_path for run in runs if run.command[-2:] == ["cargo", "test"]]
    assert len(tests) == len(lint.dylint_manifests())
    assert set(tests) == {str(drivers)}

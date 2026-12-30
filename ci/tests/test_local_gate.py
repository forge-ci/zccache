"""Keep local gate proofs in step with the hosted jobs they cover."""

from __future__ import annotations

import re
import shlex
import tomllib
from pathlib import Path

import yaml

from ci import local_gate
from ci import typed_env as _env
from ci.env_keys import EnvKey

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
GATE_TESTS = ROOT / "ci" / "docker" / "gate" / "run_gate_tests.sh"


def _job_block(workflow: str, job: str) -> str:
    text = (WORKFLOWS / workflow).read_text(encoding="utf-8")
    start = text.index(f"\n  {job}:\n")
    following = re.search(r"\n  [a-z0-9-]+:\n", text[start + 1 :])
    end = start + 1 + following.start() if following else len(text)
    return text[start:end]


def test_ci_lint_pin_is_the_same_everywhere() -> None:
    ref = local_gate.CI_LINT_REF
    assert re.fullmatch(r"[0-9a-f]{40}", ref)
    config = tomllib.loads((ROOT / "ci.toml").read_text(encoding="utf-8"))
    assert config["linter"] == f"forge-ci/ci.yml@{ref}"
    trust = tomllib.loads((ROOT / "local-gate.toml").read_text())["gate"]["trust"]
    assert {"ci.toml", "push"} <= set(trust["surfaces"])
    for workflow, job in (
        ("ci.yml", "ci-mode"),
        ("ci.yml", "cache-janitor"),
        ("ci-linux.yml", "reuse-shadow"),
    ):
        steps = yaml.safe_load(_job_block(workflow, job))[job]["steps"]
        if job == "ci-mode":
            quick = next(s for s in steps if s.get("id") == "pr-history")
            assert quick["env"]["VERIFIER_SHA"] == ref
        assert [
            step["with"]["ref"]
            for step in steps
            if step.get("with", {}).get("repository") == "forge-ci/ci.yml"
        ] == [ref], (workflow, job)


def test_unified_lint_job_runs_soldr_lint_and_local_gate_lanes_are_wired() -> None:
    """#622 / #2433 / #775: single `lint` job runs `soldr lint`; local_gate lanes stay consistent."""
    block = _job_block("ci.yml", "lint")
    assert "soldr lint --check" in block
    assert block.index("soldr daemon start") < block.index("soldr lint --check")
    assert {c.lane for c in local_gate.checks()} == set(local_gate.LANES)
    py_checks = [c.argv for c in local_gate.checks() if c.lane == "py-static"]
    assert py_checks == [
        ("soldr", "lint", "python"),
        (
            "uv",
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--with",
            "pytest>=8.0",
            "--with",
            "PyYAML",
            "--with",
            "types-PyYAML",
            "--with",
            "pillow",
            "--with",
            "https://github.com/forge-ci/pyrighter/releases/download/v0.4.0/pyrighter-0.4.0-py3-none-any.whl",
            "pyrighter",
            "--threads",
            "4",
            "--baselinemode",
            "lock",
        ),
    ]


def test_lint_lane_builds_cli_core_with_only_download_client() -> None:
    """#2107: workspace feature unification hides this combination's breakage."""
    argvs = [c.argv for c in local_gate.checks() if c.lane == "lint"]
    assert (
        "soldr",
        "cargo",
        "check",
        "-p",
        "zccache-cli-core",
        "--no-default-features",
        "--features",
        "download-client",
    ) in argvs


def test_product_clippy_1967_rides_the_hosted_union() -> None:
    """One Clippy run over hosted+product features (soldr lint's
    `--clippy-hosted` extra) replaces the lint lane's duplicate passes."""
    from ci import lint

    assert set(lint.DYLINT_PRODUCT_FEATURES) <= set(lint.CLIPPY_HOSTED_FEATURES)
    argvs = [c.argv for c in local_gate.checks() if c.lane == "lint"]
    assert not any("--clippy-only" in argv for argv in argvs)
    assert not any("ci/check_log_audit_registry.py" in argv for argv in argvs)


def test_shared_target_dir_is_per_checkout_per_lane_and_off_on_ci(
    tmp_path: Path,
) -> None:
    env = {"SOLDR_HOME": "/s"}
    a, b = tmp_path / "zccache", tmp_path / "zccache2"
    dir_a = local_gate.shared_target_dir("lint", env, a)
    assert dir_a is not None and dir_a.startswith("/s/cargo-target/zccache-")
    assert dir_a.endswith("/lint")
    assert dir_a == local_gate.shared_target_dir("lint", env, a)
    assert dir_a != local_gate.shared_target_dir("lint", env, b)
    assert local_gate.shared_target_dir("docs", env, a) != dir_a
    assert local_gate.shared_target_dir("lint", {**env, "CI": "true"}) is None
    assert (
        local_gate.shared_target_dir("lint", {**env, "CARGO_TARGET_DIR": "/t"}) is None
    )


def test_dylint_library_tests_run_in_ci_never_skipped() -> None:
    metadata = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["metadata"]
    assert not any(
        "--dylint-libraries" in extra for extra in metadata["soldr"]["lint"]["extra"]
    )
    job = _job_block("ci.yml", "dylint-libraries")
    assert "ci.lint --dylint-libraries-run" in job
    assert "skip_dylint-libraries" not in job and "outputs.skip_" not in job
    assert any(
        check.lane == "dylint-libraries"
        and check.argv[-3:] == ("-m", "ci.lint", "--dylint-libraries-compile")
        for check in local_gate.checks()
    )
    assert any(
        check.lane == "lint" and check.argv[-1] == "--dylint-libraries-format"
        for check in local_gate.checks()
    )


def test_compile_targets_match_hosted_selections() -> None:
    unit = _job_block("ci-check.yml", "test")
    coverage = (WORKFLOWS / "coverage.yml").read_text()
    integration = yaml.safe_load((WORKFLOWS / "integration.yml").read_text())
    assert "soldr cargo test --workspace --lib --bins" in unit
    assert (
        "soldr cargo llvm-cov --no-rustc-wrapper --workspace --lib --bins" in coverage
    )
    checks = local_gate.compile_checks()
    assert all(check.argv[2] == "check" for check in checks)
    assert checks[0].argv[-1] == integration["env"]["ZCCACHE_INTEGRATION_FEATURES"]
    for target in local_gate.UNIT_CROSS_TARGETS:
        assert any(
            check.argv
            == (
                "soldr",
                "cargo",
                "check",
                "--profile",
                "test",
                "--workspace",
                "--lib",
                "--bins",
                "--target",
                target,
            )
            for check in checks
        )


def test_linux_check_lane_matches_hosted_commands(monkeypatch) -> None:
    monkeypatch.setattr(local_gate.platform, "system", lambda: "Linux")
    monkeypatch.setattr(local_gate.platform, "machine", lambda: "x86_64")
    native = _job_block("ci-check.yml", "check")
    cross = (ROOT / ".github/workflows/ci-check-cross.yml").read_text()
    linux = yaml.safe_load((ROOT / ".github/workflows/ci-linux.yml").read_text())
    targets = [
        job["with"]["target"]
        for job in linux["jobs"].values()
        if job.get("uses") == "./.github/workflows/ci-check-cross.yml"
    ]
    assert "soldr cargo check --workspace\n" in native
    assert "soldr cargo check --workspace --target ${{ inputs.target }}" in cross
    checks = [check for check in local_gate.checks() if check.lane == "linux-check"]
    command = ("soldr", "cargo", "check", "--workspace")
    assert {check.argv for check in checks} == {
        command,
        command + ("--target", "aarch64-unknown-linux-gnu"),
        *(command + ("--target", target) for target in targets),
    }
    assert all(dict(check.env)["RUSTFLAGS"] == "-D warnings" for check in checks)


def test_ci_mode_checks_out_only_what_the_gate_reads() -> None:
    """signal#363: CI mode has a 120 s budget on a shared forge-quick runner,
    so it must not materialize the whole tree. `ci-lint local-gate verify` reads
    root files (cone mode always includes them) and `.github`; history stays
    full for the base-commit policy and the merge-base diff."""
    mode = yaml.safe_load(_job_block("ci.yml", "ci-mode"))["ci-mode"]
    own = [
        step["with"]
        for step in mode["steps"]
        if step.get("uses", "").startswith("actions/checkout@")
        and "repository" not in step["with"]
    ]
    assert len(own) == 1, own
    assert own[0]["sparse-checkout"].split() == [".github"]
    assert own[0].get("sparse-checkout-cone-mode", True) is True
    assert own[0]["fetch-depth"] == 0
    assert own[0]["filter"] == "blob:none"
    assert own[0]["ref"] == "${{ github.event.pull_request.head.sha || github.sha }}"


def test_skippable_jobs_consume_their_ci_mode_decision() -> None:
    block = _job_block("ci.yml", "lint")
    assert "fromJSON(needs.ci-mode.outputs.plan || '{}').run_lint" in block
    assert "ci-mode" in block.split("if:", 1)[0]


def test_single_lint_job_requires_complete_soldr_and_py_static_attestations() -> None:
    policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text())
    trust = tomllib.loads((ROOT / "local-gate.toml").read_text())["gate"]["trust"]
    mode = yaml.safe_load(_job_block("ci.yml", "ci-mode"))["ci-mode"]
    key = "ci.yml:lint"
    assert trust["skip"] == [key]
    assert trust["covered-by"][key] == ["lint", "py-static"]
    gates = policy["jobs"][key]
    assert "rust/all/lint" in gates
    assert {
        "python/all/pyrighter",
        "python/all/ruff-check",
        "python/all/ruff-format",
    } <= set(gates)
    platforms = tomllib.loads((ROOT / "ci.toml").read_text())["platforms"]
    for platform in platforms.values():
        assert f"rust/{platform['target']}/clippy" in gates
        assert f"rust/{platform['target']}/dylint" in gates
    assert mode["outputs"]["plan"] == "${{ steps.plan.outputs.plan }}"
    assert mode["permissions"]["pull-requests"] == "read"
    verify = next(step for step in mode["steps"] if step.get("id") == "gate")
    assert verify["env"]["GITHUB_TOKEN"] == "${{ github.token }}"
    plan_step = next(step for step in mode["steps"] if step.get("id") == "plan")
    assert '--skip-lint "${{ steps.gate.outputs.skip_lint }}"' in plan_step["run"]


def test_legacy_harness_runs_every_integration_test_command() -> None:
    """Each `soldr cargo test|nextest` command of the Integration (Linux) job
    on pull requests, and the MSRV job's ignored test, runs in the lane."""
    lane = GATE_TESTS.read_text(encoding="utf-8").replace('"$FEATURES"', "FEATURES")
    integration = _job_block("integration.yml", "integration")
    # The ignored/stress suite runs only on schedule and dispatch.
    integration = integration.split(
        "- name: Test ignored integration and stress suite", 1
    )[0]
    msrv = _job_block("ci.yml", "msrv")
    commands = re.findall(
        r"soldr cargo (?:test|nextest run)[^\n|]*", integration + msrv
    )
    assert len(commands) >= 5, commands
    for command in commands:
        normalized = command.replace(
            '"$ZCCACHE_INTEGRATION_FEATURES"', "FEATURES"
        ).strip()
        normalized = re.sub(r"\s*2>&1$", "", normalized).rstrip('"').strip()
        assert normalized in lane, normalized


def test_termination_proof_reuses_the_integration_build_environment() -> None:
    workflow = yaml.safe_load(
        (WORKFLOWS / "integration.yml").read_text(encoding="utf-8")
    )
    steps = {
        step.get("name"): step for step in workflow["jobs"]["integration"]["steps"]
    }
    built = steps["Test (full workspace)"]["env"]
    proof = steps["Nextest per-test termination proof (#1971)"]
    for key in (
        "SOLDR_CACHE_DIR",
        "SOLDR_CACHE_LIFECYCLE",
        "SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS",
        "SOLDR_TARGET_BLOCK_FREE_GB",
        "CARGO_BUILD_JOBS",
        "SOLDR_JOBS",
    ):
        assert proof.get("env", {}).get(key) == built[key], key
    assert "unset ZCCACHE_CACHE_DIR" in proof["run"]


def test_rustc_argfile_regressions_run_in_hosted_ci() -> None:
    block = _job_block("ci.yml", "msrv")
    assert "name: Rust argfile execution regressions" in block
    assert "soldr rustup which rustc" in block
    assert (
        "soldr cargo test -p zccache --features test-support --test integration "
        "daemon_rustc_response_file_test:: -- --ignored --test-threads=1"
    ) in block


def test_integration_workflow_summary_handles_colored_nextest(tmp_path) -> None:
    import subprocess

    block = _job_block("integration.yml", "integration")
    script = block.split("          if [ $status -ne 0 ]; then", 1)[1].split(
        "          exit $status", 1
    )[0]
    (tmp_path / "test-output.txt").write_text(
        "\x1b[31;1m        FAIL\x1b[0m [0.3s] crate test_name\n"
    )
    summary = tmp_path / "summary"
    proc = subprocess.run(
        ["bash", "-c", "status=100\nif [ $status -ne 0 ]; then" + script],
        cwd=tmp_path,
        env=_env.child_env(values={EnvKey.GITHUB_STEP_SUMMARY: str(summary)}),
        timeout=10,
    )
    assert proc.returncode == 0
    assert "FAIL [0.3s] crate test_name" in " ".join(summary.read_text().split())


def test_integration_workflow_unknown_failure_is_explicit(tmp_path) -> None:
    import subprocess

    block = _job_block("integration.yml", "integration")
    script = block.split("          if [ $status -ne 0 ]; then", 1)[1].split(
        "          exit $status", 1
    )[0]
    (tmp_path / "test-output.txt").write_text("runner disappeared\n")
    summary = tmp_path / "summary"
    subprocess.run(
        ["bash", "-c", "status=137\nif [ $status -ne 0 ]; then" + script],
        cwd=tmp_path,
        env=_env.child_env(values={EnvKey.GITHUB_STEP_SUMMARY: str(summary)}),
        timeout=10,
        check=True,
    )
    assert "unknown failure (exit 137)" in summary.read_text()


def test_soldr_lint_covers_the_skipped_lint_jobs() -> None:
    """The single `ci.yml:lint` job runs `soldr lint`, so Cargo.toml metadata
    must declare all 7 shipped targets and every repo lint/docs/static extra."""
    metadata = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["metadata"]
    assert metadata["dylint"]["libraries"] == [{"path": "dylints/*"}]
    platforms = tomllib.loads((ROOT / "ci.toml").read_text())["platforms"]
    assert metadata["soldr"]["targets"] == [
        platform["target"] for platform in platforms.values()
    ]
    from ci import lint

    config = metadata["soldr"]["lint"]
    # zccache#2433 / forge-ci/ci.yml#775: built-in `fmt`, `python`, and `shell`
    # run first; built-in default-feature `clippy` and host-only `dylint` are
    # omitted so `soldr lint` does not duplicate `ci.lint --ci-extras`'s hosted
    # Clippy and 3-OS product Dylint passes.
    assert config["steps"] == ["fmt", "python", "shell"]
    assert config["dylint_targets"] == ["lib", "bins"]
    extras = [" ".join(extra) for extra in config["extra"]]
    assert any("ci/check_dylint_wiring.py" in extra for extra in extras), extras
    assert any("ci.lint --ci-extras" in extra for extra in extras), extras
    orchestrated = [shlex.join(cmd) for _, cmd in lint.CI_EXTRAS]
    for command in (
        "ci.lint --static-checks",
        "ci.lint --docs",
        "ci.lint --clippy-hosted",
        "ci.lint --dylint-only --pass product",
        "ci.lint --dylint-fixture",
    ):
        assert any(command in extra for extra in orchestrated), command
    assert _job_block("ci.yml", "lint")
    assert "clippy" not in _job_block("ci.yml", "msrv").lower().replace(
        "clippy.toml", ""
    )


def test_hosted_test_jobs_do_not_depend_on_local_attestations() -> None:
    gate = tomllib.loads((ROOT / "local-gate.toml").read_text())["gate"]
    attestations = yaml.safe_load((ROOT / "ci-attestations.yml").read_text())
    assert set(gate["lanes"]) == {"lint", "py-static"}
    assert gate["lanes"]["lint"]["run"] == [
        "soldr",
        "lint",
        "--check",
        "--skip",
        "py-policy",
    ]
    assert gate["lanes"]["py-static"]["run"] == ["soldr", "lint", "python"]
    assert {g["lane"] for g in attestations["gates"].values()} == {"lint", "py-static"}
    assert all("pytest" not in check.argv for check in local_gate.checks())
    assert all(check.argv[0] != "bosn" for check in local_gate.checks())
    assert all("bosn" not in lane["tools"] for lane in gate["lanes"].values())
    for workflow, job in (
        ("ci.yml", "msrv"),
        ("ci.yml", "linux"),
        ("integration.yml", "integration"),
    ):
        key = f"{workflow}:{job}"
        assert key not in gate["trust"]["skip"]
        assert key not in attestations["jobs"]
        assert f"skip_{job}" not in _job_block(workflow, job)


def test_gate_image_installs_the_latest_soldr() -> None:
    """A pinned soldr ages until it cannot parse Cargo.toml (#2487)."""
    dockerfile = (ROOT / "ci/docker/gate/Dockerfile").read_text(encoding="utf-8")
    instructions = "\n".join(
        line for line in dockerfile.splitlines() if not line.lstrip().startswith("#")
    )
    assert re.search(r"uv tool install [^&]*\bsoldr(?=\s|$)", instructions)
    pinned = r"SOLDR_(VERSION|SHA256)|\bsoldr\s*(\[[^]]*\])?\s*[=<>~!@]|soldr/releases/download"
    assert not re.search(pinned, instructions)


def test_compile_summary_counts_colored_prebuild_and_test(tmp_path: Path) -> None:
    import subprocess

    block = _job_block("ci-check.yml", "test")
    script = block.split("missing denominator as a perfect cache hit rate.", 1)[1]
    script = script.split("          if [ $status", 1)[0]
    (tmp_path / "test-output.txt").write_text("soldr: cache 1 HIT, 0 MISS\n")
    (tmp_path / "prebuild-output.txt").write_text(
        "soldr: cache \x1b[32m0 HIT\x1b[0m, \x1b[33m411 MISS\x1b[0m\n"
    )
    summary = tmp_path / "summary"
    subprocess.run(
        ["bash", "-c", script],
        cwd=tmp_path,
        env=_env.child_env(values={EnvKey.GITHUB_STEP_SUMMARY: str(summary)}),
        check=True,
        timeout=10,
    )
    assert "1 hits, 411 misses" in summary.read_text()
    assert "::warning::" in summary.read_text()
    assert "env.FORGE_NODE_CACHE != '1'" in block


def test_soldr_lint_checks_python_policy_against_the_repository_ratchet() -> None:
    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    extras = manifest["workspace"]["metadata"]["soldr"]["lint"]["extra"]
    baseline = "ci/py-lint-baseline.json"
    policy = [cmd for cmd in extras if baseline in cmd]
    assert len(policy) == 1
    assert policy[0][-7:] == [
        "ci-lint",
        "py",
        "lint",
        "--root",
        ".",
        "--baseline",
        baseline,
    ]
    assert (
        f"git+https://github.com/forge-ci/ci.yml@{local_gate.CI_LINT_REF}" in policy[0]
    )
    assert (ROOT / baseline).is_file()

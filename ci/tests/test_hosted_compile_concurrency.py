import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

_OVERRIDE = re.compile(
    (
        r"\b(?:CARGO_BUILD_JOBS|SOLDR_JOBS|RUST_TEST_THREADS|ZCCACHE_DISABLE|SOLDR_NO_CACHE|SOLDR_PARALLEL_FRONTEND|SOLDR_NATIVE_CACHE|SOLDR_CACHE_ENABLED|ZCCACHE_FRONTEND_JOBS)\b"
        r"|\bNEXTEST_TEST_THREADS\b\s*[:=]\s*[\"']?[-0-9]"
        r"|\bjobs\s*=\s*[-0-9]|\bbuild\.jobs\s*="
        r"|--jobs\b|(?<!\w)-j(?=\d|\s)|-Z\s*threads|--test-threads\b|--no-cache\b"
    )
)


def _step_block(workflow: str, name: str, next_name: str | None = None) -> str:
    block = workflow.split(f"      - name: {name}\n", 1)[1]
    if next_name is not None:
        block = block.split(f"      - name: {next_name}\n", 1)[0]
    return block


def test_hosted_daemon_core_and_workspace_test_compiles_use_soldr_defaults() -> None:
    """Every hosted lib-test/full-workspace compile inherits Soldr admission."""
    required_steps = {
        "integration.yml": (
            (
                "Test (full workspace)",
                "Remove build-harness journals before strict audit",
                "soldr cargo test --workspace",
            ),
            (
                "Test ignored integration and stress suite",
                "Remove ignored-suite harness journals before strict audit",
                "soldr cargo test --workspace",
            ),
        ),
        "ci-check.yml": (
            (
                "Test",
                "Stop isolated test cache",
                "soldr cargo test --workspace --lib --bins",
            ),
        ),
        "coverage.yml": (
            (
                "Generate coverage",
                "Stop isolated coverage cache",
                "soldr cargo llvm-cov --no-rustc-wrapper --workspace --lib --bins",
            ),
        ),
        "fs-matrix.yml": (
            (
                "Run capability and behavior matrix",
                "ReFS cluster-rounding acceptance",
                "soldr cargo test -p zccache-daemon-core",
            ),
            (
                "ReFS cluster-rounding acceptance",
                None,
                "soldr cargo test -p zccache-daemon-core",
            ),
            (
                "Run required >4 GiB COW acceptance",
                None,
                "soldr cargo test -p zccache-daemon-core",
            ),
        ),
        "perf-guard.yml": (
            (
                "Run COW materialization budget",
                "Build perf benchmark binary",
                "soldr cargo test -p zccache-daemon-core",
            ),
        ),
    }

    for workflow_name, steps in required_steps.items():
        workflow = (ROOT / ".github" / "workflows" / workflow_name).read_text(
            encoding="utf-8"
        )
        for name, next_name, command in steps:
            step = _step_block(workflow, name, next_name)
            environment = step.split("        run:", 1)[0]
            assert command in step
            assert "CARGO_BUILD_JOBS:" not in environment
            assert "SOLDR_JOBS:" not in environment


def test_integration_compile_only_prebuild_uses_all_runner_cores() -> None:
    """The `--no-run` prebuild runs no tests, so it must not be serialized."""
    workflow = (ROOT / ".github" / "workflows" / "integration.yml").read_text(
        encoding="utf-8"
    )
    step = _step_block(
        workflow,
        "Build integration test binaries",
        "Stop setup-soldr builder cache before tests",
    )
    environment = step.split("        run:", 1)[0]
    assert "--no-run" in step
    assert "CARGO_BUILD_JOBS:" not in environment
    assert "SOLDR_JOBS:" not in environment


def test_platform_test_compile_only_prebuild_is_not_serialized() -> None:
    """ci-check's `--no-run` prebuild runs no tests, so it must not be serialized."""
    workflow = (ROOT / ".github" / "workflows" / "ci-check.yml").read_text(
        encoding="utf-8"
    )
    step = _step_block(workflow, "Build test binaries", "Test")
    environment = step.split("        run:", 1)[0]
    assert "if: ${{ false }}" not in step
    assert "--no-run" in step
    assert "CARGO_BUILD_JOBS:" not in environment
    assert "SOLDR_JOBS:" not in environment


def test_soldr_defaults_across_launchers() -> None:
    """#2548 includes alternate builds, not only the primary Linux workflow."""
    paths = [
        *ROOT.glob(".github/**/*.y*ml"),
        *ROOT.glob("ci/local_pre_pr_steps/*.sh"),
        *ROOT.glob("ci/docker/**/*.sh"),
        *ROOT.glob("ci/docker/**/*Dockerfile*"),
        *ROOT.glob("Dockerfile.*"),
        ROOT / "action.yml",
        ROOT / ".cargo/config.toml",
        ROOT / "bosn.toml",
        *(
            ROOT / "ci" / name
            for name in (
                "test.py",
                "env.py",
                "lint.py",
                "benchmark_stats.py",
                "host_diag.py",
                "perf_local.py",
                "local_pre_pr.py",
                "perf.py",
                "perf_guard.py",
            )
        ),
    ]
    # Count exceptions so a second use in the same launcher also fails.
    allowed = {
        ("lint.py", "--no-cache"): 3,  # fingerprint CLI, independent of rustc
        ("host_diag.py", "--no-cache"): 6,  # explicit comparison switch
        ("perf_local.py", "--jobs"): 2,  # Docker fixture parser and validation
        ("soldr-builder.Dockerfile", "--no-cache"): 1,  # apk add
        **{
            (name, "--test-threads"): count
            for name, count in {
                "perf-guard.yml": 1,
                "perf.py": 1,
                "perf_guard.py": 1,
                "benchmark_stats.py": 1,
                "run_profile.sh": 1,
                "run_bosn_profile.sh": 6,
            }.items()
        },
    }
    for path in paths:
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            if line.lstrip().startswith("#"):
                continue
            for token in _OVERRIDE.findall(line):
                key = (path.name, token)
                assert allowed.get(key, 0) > 0, (
                    f"{path.relative_to(ROOT)}:{number}: {token}"
                )
                allowed[key] -= 1


def test_action_source_bootstrap_provisions_soldr_before_measurement() -> None:
    action = (ROOT / "action.yml").read_text(encoding="utf-8")
    benchmark = (ROOT / ".github/workflows/bench-action.yml").read_text(
        encoding="utf-8"
    )
    assert benchmark.count("zccache-version: source") == 2
    bootstrap, build = action.split(
        'soldr cargo build --release --target-dir "$BUILD_DIR"'
    )
    assert "uses: forge-ci/setup-soldr@" in bootstrap
    for mode in ("source", "local"):
        assert f"inputs.zccache-version == '{mode}'" in bootstrap
    assert 'save-cache: "false"' in bootstrap
    assert 'echo "ZCCACHE_CACHE_DIR=" >> "$GITHUB_ENV"' in bootstrap
    assert "RUSTC_WRAPPER=zccache" in build


def test_additional_scheduler_overrides_are_rejected() -> None:
    for setting in (
        "SOLDR_NATIVE_CACHE=0",
        "SOLDR_CACHE_ENABLED=0",
        "NEXTEST_TEST_THREADS=1",
        "NEXTEST_TEST_THREADS: '1'",
        "ZCCACHE_FRONTEND_JOBS=1",
        "jobs = 1",
        "build.jobs=2",
    ):
        assert _OVERRIDE.search(setting), setting


def test_bosn_targets_unified_integration_binary() -> None:
    commands = (ROOT / "bosn.toml").read_text(encoding="utf-8")
    for command in re.split(r"\n|&&", commands):
        if re.search(r"-p zccache\s", command):
            targets = re.findall(r"--test (\w+)", command)
            assert set(targets) <= {"integration"}, targets


def test_docker_self_builds_have_inputs_and_binary_features() -> None:
    for name in ("cc-test", "jobserver-test"):
        recipe = (ROOT / f"Dockerfile.{name}").read_text(encoding="utf-8")
        for source in re.findall(r"^COPY ([^-\s]\S*) ", recipe, re.MULTILINE):
            assert (ROOT / source).exists(), (name, source)
        assert "--features zccache-bin,daemon-bin" in recipe
        assert "COPY .cargo/config.toml" in recipe
        assert "RUN <<'SCRIPT'\n#!/bin/bash -eu" in recipe
        if name == "cc-test":
            assert ".daemon.cache_hits | numbers" in recipe
            assert ".daemon.cache_misses | numbers" in recipe
        else:
            assert "pgrep -xc rustc" in recipe
            assert "soldr rustc --print sysroot" in recipe

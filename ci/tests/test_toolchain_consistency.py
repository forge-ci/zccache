"""Lockstep tests for zccache's own Rust toolchain declarations (zccache#1365).

Two numbers are declared in many places: the nightly that builds, lints and
tests zccache, and the stable MSRV the published crate promises. This module
keeps each in lockstep. The nightly must equal every ``dylints/*`` pin, because
Clippy and Dylint share compiled dependencies only on one compiler
(forge-ci/soldr#5277). The legacy version may remain only in fixtures that
intentionally model another compiler.
"""

from __future__ import annotations

import re
import subprocess
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

EXPECTED = "nightly-2026-11-13"
MSRV = "1.100.1"
LEGACY = "1.95.0"

# Files that build, lint, or document zccache's own toolchain. Each must
# declare EXPECTED and must not mention LEGACY.
MUST_PIN: tuple[str, ...] = (
    "rust-toolchain.toml",
    "CLAUDE.md",
    ".github/actions/build-target/action.yml",
    ".github/workflows/bench-action.yml",
    ".github/workflows/bench-fingerprint.yml",
    ".github/workflows/broker-stress.yml",
    ".github/workflows/ci-check-cross.yml",
    ".github/workflows/ci-check.yml",
    ".github/workflows/ci.yml",
    ".github/workflows/coverage.yml",
    ".github/workflows/fs-matrix.yml",
    ".github/workflows/integration.yml",
    ".github/workflows/auto-release.yml",
    # test-action.yml is deliberately absent: setup-soldr reads the pin from
    # rust-toolchain.toml, so the workflow no longer restates the version.
    "ci/docker/zccache-builder.Dockerfile",
    "ci/docker/standalone-perf.Dockerfile",
    "ci/docker/profile/Dockerfile.perf-linux",
)

# Files that declare the MSRV. The runner image and the rollout fixtures it
# compiles stay on it together, so a benchmark never downloads a toolchain
# (#1283, #1474); soldr-builder compiles soldr, not zccache.
MUST_DECLARE_MSRV: tuple[str, ...] = (
    "Cargo.toml",  # workspace rust-version
    ".clippy.toml",
    "crates/zccache-daemon-core/clippy.toml",
    "CLAUDE.md",
    "docs/ROADMAP.md",
    ".github/workflows/ci.yml",  # the `msrv` job
    "ci/docker/runner.Dockerfile",
    "ci/docker/soldr-builder.Dockerfile",
    "perf/fixtures/medium/rust-toolchain.toml",
    "perf/fixtures/sqlite-link/rust-toolchain.toml",
)

# Files that intentionally keep LEGACY: audit/plan fixtures with arbitrary
# compiler identity strings, historical docs, and this checker itself (which
# spells LEGACY out).
#
# The rollout fixtures under perf/fixtures/ are deliberately NOT here. #1283
# ties their channel to the runner image so the perf container never downloads
# a second toolchain mid-benchmark; leaving them on LEGACY after the MSRV bump
# cost 75s + 570MB per run with network and failed outright without it (#1474).
INTENTIONAL_LEGACY: tuple[str, ...] = (
    "ci/cache_cleanup_plan.js",
    "ci/tests/data/zccache_caches_2026-10-26.json",
    "ci/tests/fixtures/cache_cleanup_shapes.json",
    "ci/tests/fixtures/cache_inventory_integration_1885.json",
    "ci/tests/fixtures/cache_inventory_live_1858.json",
    "ci/tests/fixtures/cache_inventory_live_release_saves.json",
    "ci/tests/fixtures/cache_inventory_live_soldr_generation.json",
    "ci/tests/fixtures/cache_lock_transition_1758.json",
    "ci/tests/integration_cache_plan.js",
    "ci/tests/test_cache_cleanup_workflow.py",
    "ci/tests/test_cache_pre_prune_dylint_1858.py",
    "ci/tests/test_cache_pre_prune_live_9490.py",
    "ci/tests/test_cache_pre_prune_retire_first.py",
    "ci/tests/test_cache_pre_prune_v3_keys.py",
    "ci/tests/test_cache_pre_prune_workflow.py",
    "ci/tests/test_perf_embedded.py",
    "ci/tests/test_toolchain_consistency.py",
    "crates/zccache-daemon-core/src/daemon/server/rustc/library_inputs_tests.rs",
    "crates/zccache-daemon-core/src/daemon/server/tests/compiler_probe_diagnostics.rs",
    "crates/zccache-daemon-core/src/embedded/termination.rs",
    "docs/architecture/kernal-api-migration.toml",
    "docs/architecture/kernal-api-phase-0-baseline.md",
    "docs/evidence/kernal-api-migration/phase-0/windows-x86_64/20260826T194847Z/README.md",
    "docs/evidence/kernal-api-migration/phase-0/windows-x86_64/20260826T194847Z/clean-build-timing.html",
    "docs/evidence/kernal-api-migration/phase-0/windows-x86_64/20260826T194847Z/incremental-build-timing.html",
    "tasks/todo.md",
)


def _read(relative: str) -> str:
    return (ROOT / relative).read_text(encoding="utf-8", errors="replace")


def _tracked_files_with_legacy() -> set[str]:
    result = subprocess.run(
        # -F: LEGACY is a literal, and as a regex its dots are wildcards --
        # which matched the substring "1394014" inside a Cargo.lock checksum
        # and made two lockfiles look like toolchain declarations.
        ["git", "grep", "-l", "-I", "-F", LEGACY],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    )
    return {line.replace("\\", "/") for line in result.stdout.splitlines()}


def test_zccache_own_toolchain_declarations_pin_expected() -> None:
    for relative in MUST_PIN:
        text = _read(relative)
        assert EXPECTED in text, f"{relative} must declare {EXPECTED}"
        assert LEGACY not in text, f"{relative} still declares {LEGACY}"


def test_root_and_dylint_share_one_nightly() -> None:
    pins = {
        path.relative_to(ROOT).as_posix(): tomllib.loads(
            path.read_text(encoding="utf-8")
        )["toolchain"]["channel"]
        for path in (
            ROOT / "rust-toolchain.toml",
            *ROOT.glob("dylints/*/rust-toolchain.toml"),
        )
    }
    assert len(pins) > 1
    assert set(pins.values()) == {EXPECTED}, pins


def test_workspace_crates_may_not_use_unstable_features() -> None:
    """A nightly root must not leak `#![feature]` into the published crate.

    The `msrv` job's stable compiler rejects it. soldr's `allow_features` key
    would not add to that: it passes `-Zallow-features`, which stable refuses.
    """
    manifest = tomllib.loads(_read("Cargo.toml"))
    assert "allow_features" not in manifest["workspace"]["metadata"]["soldr"]
    msrv_job = re.split(
        r"\n  (?=[a-z])",
        _read(".github/workflows/ci.yml").split("\n  msrv:\n", 1)[1],
        maxsplit=1,
    )[0]
    assert "run: soldr cargo check --workspace\n" in msrv_job


def test_msrv_is_declared_in_lockstep() -> None:
    for relative in MUST_DECLARE_MSRV:
        assert MSRV in _read(relative), f"{relative} must declare the MSRV {MSRV}"


def test_only_the_msrv_job_runs_the_msrv_compiler() -> None:
    """One stable job proves the promise; a second pin would split the caches."""
    field = re.compile(rf"(?:toolchain|RUSTUP_TOOLCHAIN): [\"']?{re.escape(MSRV)}")
    for workflow in sorted((ROOT / ".github").rglob("*.yml")):
        text = workflow.read_text(encoding="utf-8")
        if workflow.name == "ci.yml":
            head, job = text.split("\n  msrv:\n", 1)
            job, tail = re.split(r"(?m)^(?=  [a-z][a-z0-9-]*:$)", job, maxsplit=1)
            assert field.search(job), "the msrv job must run the MSRV compiler"
            text = head + tail
        assert not field.search(text), f"{workflow.name} runs {MSRV}"


def test_legacy_toolchain_remains_only_in_intentional_fixtures() -> None:
    actual = _tracked_files_with_legacy()
    expected = set(INTENTIONAL_LEGACY)
    missing = expected - actual
    unexpected = actual - expected
    assert not missing, (
        f"intentional LEGACY files no longer mention it: {sorted(missing)}"
    )
    assert not unexpected, f"unexpected files mentioning {LEGACY}: {sorted(unexpected)}"

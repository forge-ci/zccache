from __future__ import annotations

import argparse
import csv
import io
import os
import re
import subprocess
import zipfile
from pathlib import Path

import pytest

from ci import release_workflow
from ci.release_workflow import (
    assert_installed_wheel_scripts_executable,
    assert_wheel_script_metadata,
)


def _write_wheel(
    path: Path,
    *,
    create_system: int,
    mode: int,
    include_dist_info: bool = False,
) -> None:
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as whl:
        info = zipfile.ZipInfo("zccache-1.2.3.data/scripts/zccache")
        info.create_system = create_system
        info.external_attr = mode << 16
        info.compress_type = zipfile.ZIP_DEFLATED
        whl.writestr(info, b"#!/bin/sh\n")
        if include_dist_info:
            metadata = b"Metadata-Version: 2.1\nName: zccache\nVersion: 1.2.3\n"
            wheel = (
                b"Wheel-Version: 1.0\n"
                b"Generator: zccache-test\n"
                b"Root-Is-Purelib: false\n"
                b"Tag: py3-none-any\n"
            )
            whl.writestr("zccache-1.2.3.dist-info/METADATA", metadata)
            whl.writestr("zccache-1.2.3.dist-info/WHEEL", wheel)
            record = io.StringIO()
            writer = csv.writer(record, lineterminator="\n")
            writer.writerow(("zccache-1.2.3.data/scripts/zccache", "", ""))
            writer.writerow(("zccache-1.2.3.dist-info/METADATA", "", ""))
            writer.writerow(("zccache-1.2.3.dist-info/WHEEL", "", ""))
            writer.writerow(("zccache-1.2.3.dist-info/RECORD", "", ""))
            whl.writestr("zccache-1.2.3.dist-info/RECORD", record.getvalue())


def test_assert_wheel_script_metadata_accepts_executable_unix_entries(
    tmp_path: Path,
) -> None:
    wheel_path = tmp_path / "zccache-1.2.3-py3-none-manylinux_2_17_x86_64.whl"
    _write_wheel(wheel_path, create_system=3, mode=0o100755)

    assert_wheel_script_metadata(wheel_path)


def test_assert_wheel_script_metadata_rejects_bad_script_metadata(
    tmp_path: Path,
) -> None:
    wheel_path = tmp_path / "zccache-1.2.3-py3-none-manylinux_2_17_x86_64.whl"
    _write_wheel(wheel_path, create_system=0, mode=0o100644)

    with pytest.raises(
        SystemExit,
        match=(
            r"invalid wheel script metadata for "
            r"zccache-1\.2\.3-py3-none-manylinux_2_17_x86_64\.whl:"
            r"zccache-1\.2\.3\.data/scripts/zccache "
            r"\(create_system=0, mode=0o100644, "
            r"is_regular_file=True, has_exec_bit=False\)"
        ),
    ):
        assert_wheel_script_metadata(wheel_path)


@pytest.mark.skipif(
    os.name == "nt",
    reason="Windows install targets do not expose POSIX execute bits",
)
def test_assert_installed_wheel_scripts_executable_accepts_pip_target_install(
    tmp_path: Path,
) -> None:
    wheel_path = tmp_path / "zccache-1.2.3-py3-none-any.whl"
    _write_wheel(
        wheel_path,
        create_system=3,
        mode=0o100755,
        include_dist_info=True,
    )

    assert_installed_wheel_scripts_executable(wheel_path)


def test_can_smoke_install_wheel_on_host_rejects_cross_arch_linux_wheel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(release_workflow.os, "name", "posix")
    monkeypatch.setattr(release_workflow.sys, "platform", "linux")
    monkeypatch.setattr(release_workflow.platform_module, "machine", lambda: "x86_64")

    assert release_workflow._can_smoke_install_wheel_on_host(
        Path("zccache-1.2.3-py3-none-manylinux_2_17_x86_64.whl")
    )
    assert not release_workflow._can_smoke_install_wheel_on_host(
        Path("zccache-1.2.3-py3-none-manylinux_2_17_aarch64.whl")
    )


def test_can_smoke_install_wheel_on_host_accepts_pure_python_wheel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(release_workflow.os, "name", "posix")

    assert release_workflow._can_smoke_install_wheel_on_host(
        Path("zccache-1.2.3-py3-none-any.whl")
    )


def test_check_crates_versions_reports_all_existing_crates(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(
        release_workflow, "RUST_PUBLISH_ORDER", ["zccache-a", "zccache-b"]
    )
    monkeypatch.setattr(
        release_workflow, "crate_version_exists", lambda _name, _version: True
    )

    assert release_workflow.check_crates_versions("1.2.3") == {
        "zccache-a",
        "zccache-b",
    }


def test_command_check_registries_writes_registry_completion_outputs(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    monkeypatch.setattr(
        release_workflow, "RUST_PUBLISH_ORDER", ["zccache-a", "zccache-b"]
    )
    monkeypatch.setattr(
        release_workflow, "crate_version_exists", lambda _name, _version: True
    )
    monkeypatch.setattr(
        release_workflow,
        "read_project_meta",
        lambda: release_workflow.ProjectMeta("zccache", "1.2.3", "", ">=3.9", ""),
    )
    expected_wheels = release_workflow.expected_pypi_filenames("zccache", "1.2.3")
    monkeypatch.setattr(
        release_workflow,
        "check_pypi_version",
        lambda _name, _version: expected_wheels,
    )
    output_path = tmp_path / "github-output"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output_path))

    release_workflow.command_check_registries(argparse.Namespace())

    assert output_path.read_text(encoding="utf-8") == (
        "pypi_complete=true\ncrates_complete=true\n"
    )


def _release_workflow_job(job: str) -> str:
    """Return the YAML text of one top-level job in `auto-release.yml`.

    Text slicing rather than PyYAML: the repo does not carry a YAML runtime
    dependency for CI tests, and the surrounding tests parse workflows the
    same way.
    """
    path = (
        Path(__file__).resolve().parents[2]
        / ".github"
        / "workflows"
        / "auto-release.yml"
    )
    text = path.read_text(encoding="utf-8")
    marker = f"\n  {job}:\n"
    start = text.index(marker) + 1
    match = re.search(r"\n  [a-z][a-z0-9-]*:\n", text[start + 1 :])
    end = len(text) if match is None else start + 1 + match.start()
    return text[start:end]


def test_release_bootstrap_uses_managed_compiler_cache() -> None:
    job = _release_workflow_job("bootstrap-zccache")
    assert "uses: forge-ci/setup-soldr@" in job
    assert "dtolnay/rust-toolchain" not in job
    assert 'cache: "false"' in job
    assert "ZCCACHE_DISABLE" not in job
    assert "unset RUSTC_WRAPPER" not in job
    assert "soldr cargo build --release --target x86_64-unknown-linux-gnu" in job
    assert "CARGO: cargo" not in job


def test_release_metadata_uses_soldr(monkeypatch: pytest.MonkeyPatch) -> None:
    from ci import release_checks

    commands: list[list[str]] = []
    monkeypatch.setattr("ci.soldr.soldr_executable", lambda: "/managed/soldr")

    def run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
        commands.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, stdout='{"packages": []}')

    monkeypatch.setattr(release_checks.subprocess, "run", run)
    assert release_checks.read_workspace_metadata() == []
    assert commands == [
        ["/managed/soldr", "cargo", "metadata", "--no-deps", "--format-version", "1"]
    ]
    assert "uses: forge-ci/setup-soldr@" in _release_workflow_job("preflight")


def test_release_crate_commands_use_soldr(monkeypatch: pytest.MonkeyPatch) -> None:
    commands: list[list[str]] = []
    monkeypatch.setattr(release_workflow, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(release_workflow, "stamp_internal_dependency_versions", list)
    monkeypatch.setattr(
        release_workflow, "prepare_zccache_crate_for_publish", lambda _root: None
    )
    monkeypatch.setattr(release_workflow, "RUST_PUBLISH_ORDER", ["crate-a", "crate-b"])
    monkeypatch.setattr(release_workflow, "verify_crate_visible", lambda *_args: None)
    monkeypatch.setattr("ci.soldr.soldr_executable", lambda: "/managed/soldr")
    monkeypatch.setattr(
        release_workflow, "run", lambda cmd, **_kwargs: commands.append(cmd)
    )

    release_workflow.publish_rust_crates("1.2.3", {"crate-a"})

    assert commands == [
        ["/managed/soldr", "cargo", "package", "--allow-dirty", "-p", "crate-a"],
        ["/managed/soldr", "cargo", "package", "--allow-dirty", "-p", "crate-b"],
        ["/managed/soldr", "cargo", "publish", "--allow-dirty", "-p", "crate-b"],
    ]
    assert "uses: forge-ci/setup-soldr@" in _release_workflow_job("publish-crates")


def _smoke_legs() -> list[str]:
    """Every `wheel_plat` leg across both smoke jobs, in file order.

    #1535 split the smoke matrix in two: `test-wheels` gates the publish
    chain, `test-wheels-ungated` carries families whose runner cannot be
    relied on to schedule and which therefore must not sit on a `needs:`
    edge. Coverage is a property of the union -- checking only the gating job
    would let a family lose its smoke test simply by being moved.
    """
    return [
        tag
        for job in ("test-wheels", "test-wheels-ungated")
        for tag in re.findall(
            r"^\s+wheel_plat:\s*(\S+)$", _release_workflow_job(job), re.M
        )
    ]


def test_wheel_smoke_matrix_covers_exactly_the_built_wheel_families() -> None:
    """Every smoke leg must name a wheel family `build-wheels` produces.

    A leg for an unbuilt family (once: musllinux) can never pass, because
    `pip --no-index --find-links dist/wheels` finds no candidate. That failure
    is not cosmetic: `publish-pypi` needs `test-wheels`, so a stray leg blocks
    every release. A missing leg is the opposite hole -- a family ships to
    PyPI without ever being installed.
    """
    smoke_tags = set(_smoke_legs())
    built_tags = {
        ".".join(plat_tags) for plat_tags in release_workflow.PLATFORMS.values()
    }

    assert smoke_tags == built_tags, (
        "auto-release.yml test-wheels matrix drifted from "
        f"ci/release_workflow.py PLATFORMS: unbuilt legs {sorted(smoke_tags - built_tags)}, "
        f"untested wheels {sorted(built_tags - smoke_tags)}"
    )


def test_wheel_smoke_matrix_has_one_leg_per_wheel() -> None:
    """No duplicate legs: a repeated family hides a missing one behind a
    passing job name, which is how the musllinux legs stayed unnoticed."""
    smoke_tags = _smoke_legs()

    assert len(smoke_tags) == len(set(smoke_tags)), (
        f"duplicate wheel_plat legs in auto-release.yml test-wheels: {sorted(smoke_tags)}"
    )


def test_no_job_depends_on_the_ungated_wheel_smoke() -> None:
    """`test-wheels-ungated` must not sit on any `needs:` edge.

    This is the entire point of #1535 and it is one word away from being
    undone. `continue-on-error` was the first attempt and does not help: it
    neutralizes a job that runs and fails, while the observed failure is a
    job that never starts, which has no result for `needs:` to evaluate and
    so blocks until the 24h queue limit. Taking it off the dependency edge is
    what makes it non-blocking, so the edge is what has to be guarded.
    """
    path = (
        Path(__file__).resolve().parents[2]
        / ".github"
        / "workflows"
        / "auto-release.yml"
    )
    text = path.read_text(encoding="utf-8")

    offenders = [
        line.strip()
        for line in text.splitlines()
        if re.match(r"^\s+needs:", line) and "test-wheels-ungated" in line
    ]

    assert not offenders, (
        "a job now needs test-wheels-ungated, which restores the #1535 "
        f"deadlock -- an unschedulable runner blocks the release again: {offenders}"
    )


@pytest.mark.parametrize(
    "stdout,returncode,exists",
    [
        ('{"message":"Not Found","status":"404"}', 1, "false"),
        ("", 0, "false"),
        (" \n\t", 0, "false"),
        ("gh: Not Found (HTTP 404)", 1, "false"),
        ("not json", 0, "false"),
        ("[]", 0, "false"),
        ('{"published_at":"2026-11-05T00:00:00Z"}', 0, "true"),
        ('{"published_at":null}', 0, "false"),
    ],
)
def test_resolve_release_lookup(monkeypatch, tmp_path, stdout, returncode, exists):
    monkeypatch.setattr(release_workflow, "read_workspace_version", lambda: "1.2.3")
    monkeypatch.setenv("GITHUB_EVENT_NAME", "workflow_dispatch")
    monkeypatch.setenv("GITHUB_SHA", "selected-revision")
    monkeypatch.setenv("GITHUB_REPOSITORY", "forge-ci/zccache")
    monkeypatch.delenv("RAW_TAG", raising=False)
    monkeypatch.delenv("GITHUB_REF_TYPE", raising=False)
    output = tmp_path / "outputs"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    calls = []

    def lookup(cmd, **kwargs):
        calls.append(cmd)
        return subprocess.CompletedProcess(cmd, returncode, stdout, "")

    monkeypatch.setattr(release_workflow.subprocess, "run", lookup)
    args = release_workflow.build_parser().parse_args(["resolve-release"])
    args.func(args)
    assert output.read_text() == (
        "checkout_ref=selected-revision\nrelease_tag=1.2.3\nversion=1.2.3\n"
        f"github_release_exists={exists}\n"
    )
    assert calls[0] == ["gh", "api", "repos/forge-ci/zccache/releases/tags/1.2.3"]
    assert len(calls) == (1 if exists == "true" else 2)


def test_resolve_release_rejects_mismatched_tag(monkeypatch, tmp_path, capsys):
    monkeypatch.setattr(release_workflow, "read_workspace_version", lambda: "1.2.3")
    monkeypatch.setenv("RAW_TAG", "v9.9.9")
    monkeypatch.setenv("GITHUB_REF_TYPE", "branch")
    output = tmp_path / "outputs"
    monkeypatch.setenv("GITHUB_OUTPUT", str(output))
    with pytest.raises(SystemExit, match="1"):
        args = release_workflow.build_parser().parse_args(["resolve-release"])
        args.func(args)
    assert "does not match workspace version 1.2.3" in capsys.readouterr().err
    assert not output.exists()


def test_built_wheel_installs_only_the_zccache_package(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """#2579: `python/tests` used to install as a top-level `tests` package."""
    binaries = tmp_path / "dist" / "linux-x86_64"
    binaries.mkdir(parents=True)
    (binaries / "zccache").write_bytes(b"#!/bin/sh\n")
    for name in (
        "zccache/__init__.py",
        "zccache/cpp_lint/__init__.py",
        "zccache/__pycache__/__init__.cpython-313.pyc",
        "tests/test_public_api.py",
    ):
        path = tmp_path / "python" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"")
    monkeypatch.setattr(release_workflow, "ROOT", tmp_path)
    monkeypatch.setattr(release_workflow, "DIST_DIR", tmp_path / "dist")
    monkeypatch.setattr(release_workflow, "WHEEL_DIR", tmp_path / "wheels")
    monkeypatch.setattr(
        release_workflow, "assert_installed_wheel_scripts_executable", lambda _: None
    )

    wheel = release_workflow.build_wheel(
        release_workflow.ProjectMeta("zccache", "1.2.3", "", ">=3.10", ""),
        "linux-x86_64",
        ["manylinux_2_17_x86_64"],
    )

    assert wheel is not None
    with zipfile.ZipFile(wheel) as archive:
        names = archive.namelist()
    assert {name.split("/")[0] for name in names} == {
        "zccache",
        "zccache-1.2.3.data",
        "zccache-1.2.3.dist-info",
    }
    assert [name for name in names if name.startswith("zccache/")] == [
        "zccache/__init__.py",
        "zccache/cpp_lint/__init__.py",
    ]

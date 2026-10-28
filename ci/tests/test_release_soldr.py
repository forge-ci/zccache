"""Release metadata, bootstrap and publishing must use the managed toolchain."""

import json
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
import yaml

from ci import release_checks, release_workflow


def test_metadata_uses_soldr(monkeypatch):
    calls = []
    monkeypatch.setattr(
        release_checks.subprocess,
        "run",
        lambda args, **kwargs: (
            calls.append((args, kwargs)) or SimpleNamespace(stdout=json.dumps({}))
        ),
    )
    assert release_checks.read_workspace_metadata() == {}
    assert calls[0][0][:3] == ["soldr", "cargo", "metadata"]
    assert calls[0][1]["check"] is True


@pytest.mark.parametrize(
    "error", [FileNotFoundError("soldr"), subprocess.CalledProcessError(1, ["soldr"])]
)
def test_metadata_propagates_tool_failures(monkeypatch, error):
    def fail(*args, **kwargs):
        raise error

    monkeypatch.setattr(release_checks.subprocess, "run", fail)
    with pytest.raises(type(error)):
        release_checks.read_workspace_metadata()


def test_package_uses_soldr(monkeypatch):
    calls = []
    monkeypatch.setattr(release_workflow, "RUST_PUBLISH_ORDER", ["one"])
    monkeypatch.setattr(release_workflow, "validate_release_metadata", lambda: None)
    monkeypatch.setattr(release_workflow, "stamp_internal_dependency_versions", list)
    monkeypatch.setattr(
        release_workflow, "prepare_zccache_crate_for_publish", lambda root: None
    )
    monkeypatch.setattr(
        release_workflow, "run", lambda command, **kwargs: calls.append(command)
    )
    release_workflow.verify_rust_crates_locally()
    assert calls == [["soldr", "cargo", "package", "--allow-dirty", "-p", "one"]]


def test_publish_uses_soldr_and_stops_on_error(monkeypatch):
    calls = []
    monkeypatch.setattr(release_workflow, "RUST_PUBLISH_ORDER", ["one", "two"])
    monkeypatch.setattr(release_workflow, "verify_rust_crates_locally", lambda: None)
    monkeypatch.setattr(release_workflow, "verify_crate_visible", lambda *args: None)

    def fail(command, **kwargs):
        calls.append(command)
        raise RuntimeError("publish failed")

    monkeypatch.setattr(release_workflow, "run", fail)
    try:
        release_workflow.publish_rust_crates("1.0.0")
    except RuntimeError:
        pass
    else:
        raise AssertionError("publish failure was swallowed")
    assert calls == [["soldr", "cargo", "publish", "--allow-dirty", "-p", "one"]]


def test_release_jobs_install_soldr_before_rust_commands():
    workflow = yaml.safe_load(
        (
            Path(__file__).resolve().parents[2] / ".github/workflows/release-auto.yml"
        ).read_text()
    )
    for name in ("preflight", "bootstrap-zccache", "publish-crates"):
        steps = workflow["jobs"][name]["steps"]
        setup = next(
            i
            for i, step in enumerate(steps)
            if "setup-soldr@" in str(step.get("uses", ""))
        )
        assert steps[setup]["with"]["cache"] is False
        assert steps[setup]["with"]["prebuild-deps"] == "none"
        if name == "bootstrap-zccache":
            build = next(
                i
                for i, step in enumerate(steps)
                if step.get("name")
                == "Build bootstrap zccache without a compiler wrapper"
            )
            assert setup < build
            assert "soldr cargo build" in steps[build]["run"]
            assert steps[build]["env"]["SOLDR_RUSTC_WRAPPER"] == "none"


def test_packaging_action_routes_toolchain_and_smoke_through_soldr():
    action = (
        Path(__file__).resolve().parents[2] / ".github/actions/build-target/action.yml"
    ).read_text()
    assert 'info="$(soldr rustup run "$RELEASE_RUST_TOOLCHAIN" rustc -vV)"' in action
    assert (
        'HOST_TARGET=$(soldr rustup run "$RELEASE_RUST_TOOLCHAIN" rustc -vV' in action
    )
    assert (
        'cargo_build=(rustup run "$RELEASE_RUST_TOOLCHAIN" cargo build)' not in action
    )
    assert (
        'probe="$(staging/zccache${{ inputs.binary_ext }} "$rustc_bin" -vV)"'
        not in action
    )
    assert (
        'export ZCCACHE_SMOKE_BINARY="$GITHUB_WORKSPACE/staging/zccache${{ inputs.binary_ext }}"'
        in action
    )
    assert 'SOLDR_RUSTC_WRAPPER="$smoke_root/wrapper"' in action
    assert 'soldr cargo check --manifest-path "$smoke_root/Cargo.toml"' in action

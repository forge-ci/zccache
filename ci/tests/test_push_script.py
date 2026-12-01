"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import importlib.util
import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def _push_gate():
    spec = importlib.util.spec_from_file_location(
        "zccache_push_gate", ROOT / "ci" / "push_gate.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(ROOT / "ci"))
    spec.loader.exec_module(module)
    return module


def test_push_execs_prooft_from_one_pin() -> None:
    assert os.access(ROOT / "push", os.X_OK)
    text = (ROOT / "push").read_text(encoding="utf-8")
    pins = re.findall(r"git\+https://github\.com/forge-ci/prooft@[0-9a-f]{40}", text)
    assert len(pins) == 1
    assert '"prooft", "--push", *forwarded' in text


def test_push_runs_no_tests_and_no_bypass() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    for flag in ("--test", "--no-lint", "--no-proof", "--no-attest"):
        assert flag not in text, flag


def test_lint_lane_runs_the_local_gate_at_the_ci_toml_pin() -> None:
    gate = _push_gate()
    argv = gate.gate_argv()
    assert argv[-3:] == ["ci-lint", "local-gate", "run"]
    assert any(gate.CI_LINT_REF in part for part in argv)
    text = (ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    assert "ci/push_gate.py]" in text
    assert "  lint:\n    stage: lint" in text


def test_lint_lane_drops_only_its_own_records_for_prooft() -> None:
    gate = _push_gate()
    fmt = 'Ci-Attestation: {"gate":"rust/all/fmt","lane":"lint"}'
    doc = 'Ci-Attestation: {"gate":"rust/x86_64-unknown-linux-gnu/doc","lane":"docs"}'
    message = f"subject\n\nLocal-Gate: v1 tree=abc\n{doc}\n{fmt}\n"
    trimmed = gate.without_lane(message)
    assert fmt not in trimmed
    assert doc in trimmed and "Local-Gate: v1 tree=abc" in trimmed


def test_no_test_lane_is_attested() -> None:
    text = (ROOT / "local-gate.toml").read_text(encoding="utf-8")
    assert "py-tests" not in text
    assert "python/all/test" not in (ROOT / "ci-attestations.yml").read_text(
        encoding="utf-8"
    )

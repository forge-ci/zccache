"""./push delegates to the prooft runner (ci.yml GATE-014/GATE-017, soldr#4278)."""

from pathlib import Path

from ci import push_gate
from ci.local_gate import CI_LINT_REF

ROOT = Path(__file__).resolve().parents[2]


def test_push_execs_prooft_push():
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert '"prooft", "--push"' in text
    assert "--no-lint" not in text


def test_push_pins_prooft_by_sha():
    text = (ROOT / "push").read_text(encoding="utf-8")
    sha = text.split("forge-ci/prooft@", 1)[1].split('"', 1)[0]
    assert len(sha) == 40 and all(c in "0123456789abcdef" for c in sha)


def test_gate_lane_uses_the_ci_lint_pin():
    assert any(CI_LINT_REF in part for part in push_gate.CI_LINT)
    assert push_gate.CI_LINT[-1] == "ci-lint"

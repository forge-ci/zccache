"""Guards the release recovery contract documented in CLAUDE.md § Publishing.

Release validation and recovery rest on three properties of `auto-release.yml`
and its typed Stage-1 gate evaluator `.github/scripts/release_plan.py`:

1. every publish job requires `result == 'success'` from its artifact prerequisites;
   crates.io remains independent of PyPI publication success;
2. `dry-run` defaults to true, so an operator who accepts the defaults
   rehearses rather than ships;
3. publishing is skipped for registries a version already reached, so a
   partially published release resumes instead of republishing.

Each is one edit away from silently becoming false -- deleting a prerequisite
check or flipping the default still produces a workflow that runs. These tests
verify BOTH the workflow wiring and the typed gate evaluator behavior.
"""

from __future__ import annotations

import importlib.util
import json
import re
import sys
from pathlib import Path
from types import ModuleType

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "auto-release.yml"
PLANNER = ROOT / ".github" / "scripts" / "release_plan.py"

JOB_RE = re.compile(r"^  [a-z][a-z0-9_-]*:$")

# Publish jobs -> (stage-1 gate job, gate plan boolean field, required upstreams).
PUBLISH_GATES: dict[str, tuple[str, str, tuple[str, ...]]] = {
    "publish-release": (
        "pre-publish-gate",
        "allow_publish_release",
        (
            "preflight",
            "build",
            "macos-release-gate",
            "windows-release-gate",
            "windows-arm-release-gate",
            "lint-release-gate",
        ),
    ),
    "publish-pypi": (
        "publish-pypi-gate",
        "allow_publish_pypi",
        ("preflight", "publish-release", "build-wheels", "test-wheels", "build-sdist"),
    ),
    "publish-crates": (
        "publish-crates-gate",
        "allow_publish_crates",
        ("preflight", "publish-release"),
    ),
}


def _load_release_plan() -> ModuleType:
    name = "_zccache_release_plan_gating"
    existing = sys.modules.get(name)
    if existing is not None:
        return existing
    spec = importlib.util.spec_from_file_location(name, PLANNER)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


def _job_block(name: str) -> str:
    """The YAML text of one job, from its key to the next job at that indent."""
    lines = WORKFLOW.read_text(encoding="utf-8").splitlines()
    start = next(i for i, line in enumerate(lines) if line == f"  {name}:")
    body: list[str] = []
    for line in lines[start + 1 :]:
        if JOB_RE.match(line):
            break
        body.append(line)
    assert body, f"no body found for job {name}"
    return "\n".join(body)


def _if_condition(name: str) -> str:
    """The job-level `if:` block, normalized to one line."""
    block = _job_block(name)
    match = re.search(r"^    if: \|\n((?:      .*\n?)+)", block, re.MULTILINE)
    if match:
        return " ".join(match.group(1).split())
    match = re.search(r"^    if: (.+)$", block, re.MULTILINE)
    assert match, f"job {name} has no if: condition"
    return match.group(1).strip()


def test_every_publish_job_requires_its_upstreams_to_have_succeeded() -> None:
    """Every publish job consumes its Stage-1 gate job, and failing any required
    upstream flips that gate's allow flag to False."""
    mod = _load_release_plan()
    live_plan = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.PUSH,
            ref="refs/heads/main",
            dry_run=False,
            checkout_ref="abc",
            release_tag="1.2.3",
            version="1.2.3",
            pypi_complete=False,
            crates_complete=False,
        )
    )
    evaluators = {
        "publish-release": mod.evaluate_pre_publish_gate,
        "publish-pypi": mod.evaluate_publish_pypi_gate,
        "publish-crates": mod.evaluate_publish_crates_gate,
    }
    all_ok = {
        "preflight": {"result": "success"},
        "build": {"result": "success"},
        "macos-release-gate": {"result": "success"},
        "windows-release-gate": {"result": "success"},
        "windows-arm-release-gate": {"result": "success"},
        "lint-release-gate": {"result": "success"},
        "build-sdist": {"result": "success"},
        "publish-release": {"result": "success"},
        "build-wheels": {"result": "success"},
        "test-wheels": {"result": "success"},
        "publish-pypi": {"result": "success"},
    }

    for job, (gate_job, flag, upstreams) in PUBLISH_GATES.items():
        condition = _if_condition(job)
        assert f"needs.{gate_job}.result == 'success'" in condition, job
        assert f"fromJSON(needs.{gate_job}.outputs.plan || '{{}}').{flag}" in condition
        gate_block = _job_block(gate_job)
        for upstream in upstreams:
            assert upstream in gate_block, f"{gate_job} no longer depends on {upstream}"
            broken = {**all_ok, upstream: {"result": "failure"}}
            verdict = evaluators[job](
                mod.parse_needs_json(json.dumps(broken)), live_plan
            )
            assert getattr(verdict, flag) is False, (
                f"{job} allowed when {upstream} failed"
            )


def test_a_dry_run_publishes_nothing() -> None:
    """Including the GitHub Release, which is gated at the step rather than the
    job -- the job runs during a rehearsal, only its publishing step does not."""
    mod = _load_release_plan()
    dry_plan = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.WORKFLOW_DISPATCH,
            ref="refs/heads/main",
            dry_run=True,
            checkout_ref="abc",
            release_tag="1.2.3",
            version="1.2.3",
            pypi_complete=False,
            crates_complete=False,
        )
    )
    assert dry_plan.should_publish_github_release is False
    assert dry_plan.should_publish_pypi is False
    assert dry_plan.should_publish_crates is False

    release = _job_block("publish-release")
    assert "softprops/action-gh-release" in release, (
        "release step moved; re-check its guard"
    )
    step = release[release.index("Publish or update release") :]
    assert (
        "fromJSON(needs.pre-publish-gate.outputs.plan || '{}').should_publish_github_release"
        in step[:400]
    ), "the GitHub Release step is no longer dry-run gated"


def test_dry_run_defaults_to_rehearsing() -> None:
    """An operator who accepts the defaults must not ship by accident."""
    text = WORKFLOW.read_text(encoding="utf-8")
    dry_run = text[text.index("      dry-run:") :][:400]

    assert re.search(r"^        default: true$", dry_run, re.MULTILINE), (
        "dry-run no longer defaults to true"
    )


def test_a_partially_published_version_resumes_instead_of_republishing() -> None:
    """Recovery after a mid-publish failure depends on preflight reporting what
    each registry already has into `ReleasePlan`, and on the publish gates honouring it."""
    preflight = _job_block("preflight")
    assert (
        '--pypi-complete "${{ steps.registries.outputs.pypi_complete }}"' in preflight
    )
    assert (
        '--crates-complete "${{ steps.registries.outputs.crates_complete }}"'
        in preflight
    )

    mod = _load_release_plan()
    pypi_done = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.WORKFLOW_DISPATCH,
            ref="refs/heads/main",
            dry_run=False,
            checkout_ref="abc",
            release_tag="1.2.3",
            version="1.2.3",
            pypi_complete=True,
            crates_complete=False,
        )
    )
    assert pypi_done.run_pypi_packaging is False
    assert pypi_done.should_publish_pypi is False
    assert pypi_done.should_publish_crates is True

    crates_done = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.WORKFLOW_DISPATCH,
            ref="refs/heads/main",
            dry_run=False,
            checkout_ref="abc",
            release_tag="1.2.3",
            version="1.2.3",
            pypi_complete=False,
            crates_complete=True,
        )
    )
    assert crates_done.should_publish_pypi is True
    assert crates_done.should_publish_crates is False


def test_crates_publish_is_independent_of_pypi_success() -> None:
    """A PyPI quota failure must not block the independent Rust artifact."""
    gate_block = _job_block("publish-crates-gate")
    # Keep ordering without making the earlier registry's result a gate.
    assert "needs: [preflight, publish-release, publish-pypi]" in gate_block
    assert "always()" in _if_condition("publish-crates-gate")

    mod = _load_release_plan()
    live_plan = mod.compute_release_plan(
        mod.ReleasePlanInput(
            event=mod.ReleaseEventKind.WORKFLOW_DISPATCH,
            ref="refs/heads/main",
            dry_run=False,
            checkout_ref="abc",
            release_tag="1.2.3",
            version="1.2.3",
            pypi_complete=False,
            crates_complete=False,
        )
    )
    pypi_failed = mod.parse_needs_json(
        json.dumps(
            {
                "preflight": {"result": "success"},
                "publish-release": {"result": "success"},
                "publish-pypi": {"result": "failure"},
            }
        )
    )
    assert (
        mod.evaluate_publish_crates_gate(pypi_failed, live_plan).allow_publish_crates
        is True
    )


def test_manual_dispatch_proceeds_even_when_the_release_already_exists() -> None:
    """Recovery is always a manual dispatch, so detect-bump must not skip it on
    the grounds that the tag/release from the failed attempt is already there."""
    detect = _job_block("detect-bump")
    dispatch_arm = detect[detect.index('if [ "$EVENT_NAME" = "workflow_dispatch" ]') :][
        :300
    ]

    assert "should_release=true" in dispatch_arm
    # It has to short-circuit before the "release already exists" check below it.
    assert dispatch_arm.index("should_release=true") < dispatch_arm.index("exit 0") + 40


def test_release_lints_the_exact_release_commit_with_soldr_lint() -> None:
    """Attested PRs skip lint, so a release re-runs it for real."""
    block = _job_block("lint-release-gate")
    assert (
        "ref: ${{ fromJSON(needs.preflight.outputs.plan || '{}').checkout_ref }}"
        in block
    )
    assert "run: soldr lint --check --skip py-policy" in block
    assert not re.search(r"^    if:", block, re.MULTILINE)
    assert "continue-on-error" not in block
    assert "local-gate" not in block and "skip_lint" not in block

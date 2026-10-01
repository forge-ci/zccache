"""Select a reusable workflow's declarative contract for Soldr's shared gate."""

from __future__ import annotations

import argparse
import json
import os
import runpy
import subprocess
from pathlib import Path


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workflow", required=True)
    parser.add_argument("--shared-root", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    adapters = json.loads(
        Path(__file__).with_name("fleet-workflow-contracts.json").read_text()
    )
    contract = adapters["workflows"][args.workflow]
    coverage = runpy.run_path(
        str(args.shared_root / ".github/scripts/ci_full_coverage.py")
    )
    checkout_sha = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], text=True
    ).strip()
    failures = coverage["coverage_failures"](
        contract,
        json.loads(os.environ["CI_NEEDS_JSON"]),
        expected_sha=os.environ.get("EXPECTED_SHA", ""),
        selected_sha=checkout_sha,
    )
    report = {
        "schema": "fleet-ci-coverage/v1",
        "workflow": args.workflow,
        "candidate_sha": checkout_sha,
        "required_jobs": sorted(coverage["required_jobs"](contract)),
        "failures": failures,
        "success": not failures,
    }
    args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())

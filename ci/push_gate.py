"""prooft's `py-tests` test lane: the full local gate (`ci-lint local-gate run`).

The gate amends HEAD's message with the tree-bound `Local-Gate:` trailer and
the per-gate `Ci-Attestation:` trailers that CI's ci-mode job verifies
(GATE-003/GATE-010); prooft accepts a message-only amend. The ci-lint pin is
ci.toml's `linter` (ci/local_gate.py's CI_LINT_REF), the same one CI checks out.
Set CI_LINT_GATE_REMOTE to run the lanes on a fleet host.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from local_gate import CI_LINT_REF  # noqa: E402  # pylint: disable=wrong-import-position

CI_LINT = [
    "uvx",
    "--with",
    "pyyaml",
    "--from",
    f"git+https://github.com/zackees/ci.yml@{CI_LINT_REF}",
    "ci-lint",
]


def main() -> None:
    os.execvp(CI_LINT[0], [*CI_LINT, "local-gate", "run", *sys.argv[1:]])


if __name__ == "__main__":
    main()

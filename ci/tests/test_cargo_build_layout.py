"""Cargo 1.100 keeps intermediates under ``target/<profile>/build/``.

``target/<profile>/deps`` and ``target/<profile>/.fingerprint`` no longer exist,
so a script that reads them finds nothing and, under ``pipefail``, fails
(#2440, #2441).
"""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RETIRED = re.compile(r"(target|release|debug)/(release/|debug/)?(deps|\.fingerprint)\b")


def test_no_ci_script_reads_the_retired_cargo_layout() -> None:
    files = [
        *sorted((ROOT / ".github" / "workflows").glob("*.yml")),
        *sorted((ROOT / "ci").rglob("*.sh")),
    ]
    offenders = [
        f"{path.relative_to(ROOT).as_posix()}:{number}: {line.strip()}"
        for path in files
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if RETIRED.search(line)
    ]
    assert offenders == []

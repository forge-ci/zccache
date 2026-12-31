"""Runner-aware ``save-cache`` decision for the zccache GitHub Action (#1783).

``save-cache`` accepts ``auto`` (default), ``true`` and ``false``:

* ``true`` / ``false``: unchanged, always / never save.
* ``auto`` on a GitHub-hosted runner: skip on ``pull_request`` (a PR entry is
  scoped to ``refs/pull/N/merge`` and burns the repository's 10 GB budget),
  save otherwise.
* ``auto`` on a local runner: always save. Local runners (act/bosn) have an
  unscoped, unbudgeted cache server, and fleet CI runs there as
  ``pull_request`` on purpose.

Local-runner definition (mirrors zackees/setup-soldr#537, so the two actions
agree): ``ACT == "true"``, or ``ACTIONS_CACHE_URL`` / ``ACTIONS_RESULTS_URL``
whose host is a loopback, private or link-local address.

CLI (used by ``action.yml``): reads ``INPUT_SAVE_CACHE``, ``GITHUB_EVENT_NAME``
and the runner env, logs one ``save-policy:`` line to stderr and prints the
resolved ``true`` or ``false`` to stdout.
"""

from __future__ import annotations

import ipaddress
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Mapping
from urllib.parse import urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env

CACHE_URL_VARS = ("ACTIONS_CACHE_URL", "ACTIONS_RESULTS_URL")


# `auto` does not save for these GitHub events.
UNSAVED_EVENTS = frozenset({"pull_request"})


class SaveMode(Enum):
    AUTO = "auto"
    ALWAYS = "true"
    NEVER = "false"


# action.yml runs this file with whatever python3 the user's runner has, so it
# avoids `match` and `slots=True` (Python 3.10).
@dataclass(frozen=True)
class SaveDecision:
    save: bool
    log_line: str


def parse_mode(raw: str | None) -> SaveMode:
    value = (raw or "").strip().lower()
    if not value or value == "auto":
        return SaveMode.AUTO
    if _env.is_truthy(value):
        return SaveMode.ALWAYS
    if _env.is_off(value):
        return SaveMode.NEVER
    raise ValueError(f"save-cache must be one of auto, true, false (got {raw!r})")


def is_local_host(url: str) -> bool:
    """True when the URL's host is loopback, private or link-local."""
    try:
        host = urlsplit(url.strip()).hostname
    except ValueError:
        return False
    if not host:
        return False
    if host.lower() == "localhost":
        return True
    try:
        addr = ipaddress.ip_address(host)
    except ValueError:
        return False
    return addr.is_loopback or addr.is_private or addr.is_link_local


def local_runner_reason(env: Mapping[str, str]) -> str | None:
    """Why this is a local runner, or ``None`` on a GitHub-hosted one."""
    if env.get("ACT", "").strip().lower() == "true":
        return "ACT=true"
    for var in CACHE_URL_VARS:
        if is_local_host(env.get(var, "")):
            return f"{var} is a local address"
    return None


def decide(mode: SaveMode, event: str, env: Mapping[str, str]) -> SaveDecision:
    if mode is SaveMode.ALWAYS:
        return SaveDecision(True, "save-policy: mode=true → save")
    if mode is SaveMode.NEVER:
        return SaveDecision(False, "save-policy: mode=false → skip")
    return _decide_auto(event.strip(), env)


def _decide_auto(event: str, env: Mapping[str, str]) -> SaveDecision:
    why = local_runner_reason(env)
    if why is not None:
        return SaveDecision(True, f"save-policy: runner=local ({why}) mode=auto → save")
    save = event not in UNSAVED_EVENTS
    return SaveDecision(
        save,
        f"save-policy: runner=github event={event or 'unknown'} mode=auto → "
        + ("save" if save else "skip"),
    )


def main(env: Mapping[str, str] | None = None) -> int:
    env = _env.snapshot() if env is None else env
    try:
        mode = parse_mode(env.get("INPUT_SAVE_CACHE"))
    except ValueError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 2
    decision = decide(mode, env.get("GITHUB_EVENT_NAME", ""), env)
    print(decision.log_line, file=sys.stderr)
    print("true" if decision.save else "false")
    return 0


if __name__ == "__main__":
    # The log line contains a non-ASCII arrow; Windows consoles default to cp1252.
    reconfigure = getattr(sys.stderr, "reconfigure", None)
    if callable(reconfigure):
        reconfigure(encoding="utf-8")
    raise SystemExit(main())

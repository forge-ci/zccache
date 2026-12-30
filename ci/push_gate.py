"""prooft's `lint` lane for `./push` (forge-ci/soldr#4531, forge-ci/ci.yml#594/#622/#775).

Runs ONLY `soldr lint` (`soldr lint --check`) so one planner owns Rust fmt,
pinned Python lint (ruff + pyrighter), zccache warm reuse, paired-worker
routing, and Cargo.toml's `[workspace.metadata.soldr.lint]` extras (static
policy checks, docs, all-platform Clippy and product Dylint, and Dylint fixture
proof). No `ci-lint local-gate run` wrapper or multi-lane fan-out.

On a clean tree, writes the tree-bound `Local-Gate: v1` compatibility trailer
required by `gh-runner/scripts/remote-gate.py` (`verifier: local_gate`) and
`ci.yml:ci-mode` (`ci-lint local-gate verify --trust`) and drops stale
`Ci-Attestation:` trailers so `prooft` stamps a fresh, duplicate-free set of
`Ci-Attestation:` trailers for every gate of the `lint` lane.
"""

from __future__ import annotations

import shlex
import subprocess
import sys
import time
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env

ROOT = Path(__file__).resolve().parents[1]
PROOFT_LANE = "lint"
CI_ATTESTATION_PREFIX = "Ci-Attestation:"
SOLDR_LINT_ARGV: tuple[str, ...] = (
    "soldr",
    "lint",
    "--check",
)


@dataclass(frozen=True, slots=True)
class EnvEntry:
    """Single environment key/value pair."""

    key: str
    value: str


@dataclass(frozen=True, slots=True)
class LintEnv:
    """Subprocess environment for `soldr lint` with porcelain mode stripped."""

    entries: tuple[EnvEntry, ...]

    @classmethod
    def from_environ(cls, base: Mapping[str, str] | None = None) -> LintEnv:
        source = _env.snapshot() if base is None else base
        return cls(
            entries=tuple(
                EnvEntry(key=key, value=value)
                for key, value in source.items()
                if key not in {"SOLDR_PORCELAIN", "ZCCACHE_LINT_SKIP_EXTRA"}
            )
        )

    def as_dict(self) -> dict[str, str]:
        return {entry.key: entry.value for entry in self.entries}


def lint_argv() -> list[str]:
    """Return the single `soldr lint` attestation command."""
    return list(SOLDR_LINT_ARGV)


def local_gate_trailer(tree: str, secs: int, lane: str = PROOFT_LANE) -> str:
    """Format the tree-bound `Local-Gate:` trailer for `ci-mode` and `remote-gate`."""
    return f"Local-Gate: v1 tree={tree} secs={max(0, secs)} lanes={lane}:run"


def strip_ci_attestations(message: str) -> str:
    """Remove existing `Ci-Attestation:` trailers so `prooft` stamps fresh ones."""
    kept = [
        line
        for line in message.splitlines()
        if not line.startswith(CI_ATTESTATION_PREFIX)
    ]
    return "\n".join(kept) + "\n"


def _git(
    *args: str,
    cwd: Path = ROOT,
    input_text: str | None = None,
) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=cwd,
        input=input_text,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=True,
        check=True,
    )
    return proc.stdout


def _is_clean(cwd: Path = ROOT) -> bool:
    return not _git("status", "--porcelain", "--untracked-files=no", cwd=cwd).strip()


def stamp_local_gate(cwd: Path, tree: str, secs: int) -> None:
    """Amend HEAD's message with `Local-Gate: v1` and strip stale `Ci-Attestation:` lines."""
    message = strip_ci_attestations(_git("log", "-1", "--format=%B", "HEAD", cwd=cwd))
    updated = _git(
        "interpret-trailers",
        "--if-exists",
        "replace",
        "--trailer",
        local_gate_trailer(tree, secs),
        cwd=cwd,
        input_text=message,
    )
    _git(
        "commit",
        "--amend",
        "--allow-empty",
        "--no-verify",
        "--quiet",
        "-F",
        "-",
        cwd=cwd,
        input_text=updated,
    )


def main(cwd: Path = ROOT) -> int:
    clean_before = _is_clean(cwd)
    head_before = _git("rev-parse", "HEAD", cwd=cwd).strip() if clean_before else ""
    tree_before = (
        _git("rev-parse", "HEAD^{tree}", cwd=cwd).strip() if clean_before else ""
    )

    argv = lint_argv()
    env = LintEnv.from_environ().as_dict()
    print(f"soldr lint: starting ({shlex.join(argv)})", flush=True)
    started_ns = time.monotonic_ns()
    code = subprocess.run(
        argv, cwd=cwd, env=_env.child_env(env), check=False
    ).returncode
    elapsed_ns = time.monotonic_ns() - started_ns
    secs = round(elapsed_ns / 1_000_000_000)
    print(f"soldr lint: exit {code} in {secs}s", flush=True)
    if code != 0:
        return code

    if not clean_before:
        return 0

    head_after = _git("rev-parse", "HEAD", cwd=cwd).strip()
    tree_after = _git("rev-parse", "HEAD^{tree}", cwd=cwd).strip()
    if not _is_clean(cwd) or head_after != head_before or tree_after != tree_before:
        print(
            "push_gate: soldr lint modified tracked files or moved HEAD; nothing was attested",
            file=sys.stderr,
        )
        return 1

    stamp_local_gate(cwd, tree_before, secs)
    if env.get("SOLDR_REMOTE_GATE") != "1":
        try:
            sample = cwd / ".cache" / "attest-client-ns"
            sample.parent.mkdir(exist_ok=True)
            sample.write_text(str(elapsed_ns), encoding="ascii")
        except OSError:
            pass  # Route timing is never evidence for a gate.
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

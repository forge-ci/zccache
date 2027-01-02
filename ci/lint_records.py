"""Typed records and closed value sets shared by the `ci.lint` passes."""

from collections import Counter
from dataclasses import dataclass
from enum import Enum


@dataclass(frozen=True, slots=True, order=True)
class FindingKey:
    """One ratcheted Dylint finding: source file, then lint message."""

    path: str
    message: str


@dataclass(frozen=True, slots=True)
class ProductFindings:
    """One `--message-format=json` stream, split by policy.

    `seen` says whether any compiler message appeared at all, so a silent
    verdict hit cannot be read as a clean run.
    """

    findings: Counter[FindingKey]
    strict: list[str]
    seen: bool


@dataclass(frozen=True, slots=True)
class CommandOutput:
    """A finished child: exit code and combined stdout/stderr."""

    rc: int
    output: str


@dataclass(frozen=True, slots=True)
class DylintTargetOutcome:
    rc: int
    findings: Counter[FindingKey]
    strict: list[str]
    output: str


@dataclass(frozen=True, slots=True)
class LintCommand:
    """A labelled command line."""

    label: str
    argv: tuple[str, ...]


@dataclass(frozen=True, slots=True)
class LintStep:
    """One command of a wave and the target directory settings it runs under."""

    command: LintCommand
    target_dir: str | None = None


@dataclass(frozen=True, slots=True)
class LintWave:
    """Steps that run in order; separate waves run concurrently."""

    name: str
    steps: tuple[LintStep, ...]


@dataclass(frozen=True, slots=True)
class WaveOutcome:
    label: str
    rc: int
    secs: float
    output: str


@dataclass(frozen=True, slots=True)
class EditionSources:
    """Repo-relative Rust sources of the Dylint crates on one edition."""

    edition: str
    files: tuple[str, ...]


class DylintPass(Enum):
    """`--dylint-only --pass` selections."""

    ALL = "all"
    DEFAULT = "default"
    PRODUCT = "product"
    CROSS = "cross"
    COMBINED = "combined"


@dataclass(frozen=True, slots=True)
class DylintPassPlan:
    """What one `DylintPass` runs."""

    host_default: bool
    cross_default: bool
    warm_libraries: bool
    product_ratchet: bool
    combined: bool = False


def plan_dylint_pass(selected: DylintPass) -> DylintPassPlan:
    match selected:
        case DylintPass.ALL:
            return DylintPassPlan(
                host_default=True,
                cross_default=True,
                warm_libraries=False,
                product_ratchet=True,
            )
        case DylintPass.DEFAULT:
            return DylintPassPlan(
                host_default=True,
                cross_default=True,
                warm_libraries=False,
                product_ratchet=False,
            )
        case DylintPass.PRODUCT:
            # Populate the shared library store before any read-only analysis.
            return DylintPassPlan(
                host_default=False,
                cross_default=False,
                warm_libraries=True,
                product_ratchet=True,
            )
        case DylintPass.COMBINED:
            # Clippy and Dylint in one compiler run per OS.
            return DylintPassPlan(
                host_default=False,
                cross_default=False,
                warm_libraries=True,
                product_ratchet=False,
                combined=True,
            )
        case DylintPass.CROSS:
            # `soldr lint`'s built-in Dylint step already ran the host pass.
            return DylintPassPlan(
                host_default=False,
                cross_default=True,
                warm_libraries=False,
                product_ratchet=False,
            )

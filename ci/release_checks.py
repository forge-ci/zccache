"""Shared release metadata validation for lint, test, and publish."""

from __future__ import annotations

import json
import re
import subprocess
import tomllib
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ci.soldr import cargo_command

ROOT = Path(__file__).parent.parent.resolve()
RUST_PUBLISH_ORDER = [
    "zccache",
]
DYNAMIC_VERSION_PYPROJECTS = (
    ROOT / "pyproject.toml",
    ROOT / "crates" / "zccache-watcher" / "pyproject.toml",
    ROOT / "crates" / "zccache-fingerprint" / "pyproject.toml",
)
# Names whose workspace dep entries the release flow stamps with the
# exact `=<workspace.package.version>` pin before `cargo publish`. After
# the Wave 7 monocrate rename (`zccache-monocrate` -> `zccache`) the umbrella
# crate name no longer matches the previous `startswith("zccache-")` filter,
# so the publish flow silently skipped stamping `zccache` and crates.io
# rejected the resulting path-only dep with
# "all dependencies must have a version requirement specified". The set is
# sourced from RUST_PUBLISH_ORDER so it only includes crates that are still
# published to crates.io; split-out engine crates and PyPI extension crates
# remain publish=false.
INTERNAL_CRATE_NAMES = frozenset(RUST_PUBLISH_ORDER)
# Matches `<name> = { <body> }` where `<name>` is the umbrella `zccache`
# *or* any `zccache-<suffix>` workspace member. Same rationale as the set
# above: the umbrella crate is no longer hyphen-suffixed and was being
# excluded by the previous regex.
WORKSPACE_DEPENDENCY_RE = re.compile(
    r"^(?P<name>zccache(?:-[A-Za-z0-9_-]+)?)\s*=\s*\{\s*(?P<body>[^{}\n]*)\s*\}\s*$",
    re.MULTILINE,
)


class ReleaseCheckError(RuntimeError):
    """Raised when release metadata is inconsistent."""


@dataclass(frozen=True, slots=True)
class InternalDependency:
    """A `[workspace.dependencies]` path entry for a published crate."""

    name: str
    version: str | None


@dataclass(frozen=True, slots=True)
class WorkspaceManifest:
    version: str
    internal_dependencies: tuple[InternalDependency, ...]


@dataclass(frozen=True, slots=True)
class ProjectVersion:
    """How a `pyproject.toml` declares its version."""

    version: str | None
    dynamic: bool


class DependencyKind(Enum):
    """`kind` in `cargo metadata`, which reports a normal dependency as null."""

    NORMAL = "normal"
    BUILD = "build"
    DEV = "dev"


@dataclass(frozen=True, slots=True)
class PackageDependency:
    name: str
    has_path: bool
    kind: DependencyKind


@dataclass(frozen=True, slots=True)
class WorkspacePackage:
    name: str
    publishable: bool
    dependencies: tuple[PackageDependency, ...]


def parse_workspace_manifest(path: Path) -> WorkspaceManifest:
    workspace = tomllib.loads(path.read_text(encoding="utf-8"))["workspace"]
    return WorkspaceManifest(
        version=workspace["package"]["version"],
        internal_dependencies=tuple(
            InternalDependency(name, spec.get("version"))
            for name, spec in workspace.get("dependencies", {}).items()
            if name in INTERNAL_CRATE_NAMES
            and isinstance(spec, dict)
            and "path" in spec
        ),
    )


def parse_project_version(path: Path) -> ProjectVersion:
    project = tomllib.loads(path.read_text(encoding="utf-8"))["project"]
    return ProjectVersion(
        project.get("version"), "version" in project.get("dynamic", [])
    )


def parse_workspace_packages(metadata: str) -> list[WorkspacePackage]:
    """Parse `cargo metadata` JSON."""
    return [
        WorkspacePackage(
            name=package["name"],
            publishable=package.get("publish") != [],
            dependencies=tuple(
                PackageDependency(
                    name=dependency["name"],
                    has_path=bool(dependency.get("path")),
                    kind=DependencyKind(dependency.get("kind") or "normal"),
                )
                for dependency in package.get("dependencies", [])
            ),
        )
        for package in json.loads(metadata).get("packages", [])
    ]


def read_workspace_version() -> str:
    return parse_workspace_manifest(ROOT / "Cargo.toml").version


def read_workspace_metadata() -> list[WorkspacePackage]:
    result = subprocess.run(
        cargo_command("metadata", "--no-deps", "--format-version", "1"),
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    )
    return parse_workspace_packages(result.stdout)


def stamp_internal_dependency_versions(manifest_path: Path | None = None) -> list[str]:
    """Add exact internal dependency pins for crates.io publishing.

    Cargo cannot inherit `[workspace.package].version` inside dependency specs.
    The checked-in manifest omits those copied literals; release publishing calls
    this helper in its disposable checkout before `cargo package`/`publish`.
    """

    manifest_path = manifest_path or ROOT / "Cargo.toml"
    manifest = parse_workspace_manifest(manifest_path)
    expected_dependency_version = f"={manifest.version}"
    internal_deps = {dep.name for dep in manifest.internal_dependencies}
    pending = set(internal_deps)

    def stamp_line(match: re.Match[str]) -> str:
        name = match.group("name")
        if name not in internal_deps:
            return match.group(0)
        pending.discard(name)
        body = match.group("body").strip()
        if re.search(r"\bversion\s*=", body):
            body = re.sub(
                r'\bversion\s*=\s*"[^"]*"',
                f'version = "{expected_dependency_version}"',
                body,
                count=1,
            )
        else:
            body = f'version = "{expected_dependency_version}", {body}'
        return f"{name} = {{ {body} }}"

    text = manifest_path.read_text(encoding="utf-8")
    text = WORKSPACE_DEPENDENCY_RE.sub(stamp_line, text)
    if pending:
        raise ReleaseCheckError(
            "Could not stamp internal dependency version(s): "
            + ", ".join(sorted(pending))
        )

    manifest_path.write_text(text, encoding="utf-8")

    errors = []
    for dep in parse_workspace_manifest(manifest_path).internal_dependencies:
        if dep.version != expected_dependency_version:
            errors.append(
                (
                    f"workspace dependency {dep.name} has version {dep.version}, "
                    f"expected {expected_dependency_version}"
                )
            )

    if errors:
        raise ReleaseCheckError(
            "Stamped dependency version checks failed:\n  - " + "\n  - ".join(errors)
        )
    return sorted(internal_deps)


def validate_release_versions() -> None:
    manifest = parse_workspace_manifest(ROOT / "Cargo.toml")
    errors: list[str] = []

    for path in DYNAMIC_VERSION_PYPROJECTS:
        project = parse_project_version(path)
        if project.version is not None:
            # Hardcoded version — must match workspace
            if project.version != manifest.version:
                rel_path = path.relative_to(ROOT)
                errors.append(
                    f"{rel_path} has version {project.version}, expected {manifest.version}"
                )
        elif not project.dynamic:
            rel_path = path.relative_to(ROOT)
            errors.append(
                f"{rel_path} has no version and does not declare it as dynamic"
            )

    for dep in manifest.internal_dependencies:
        if dep.version is not None:
            errors.append(
                (
                    f"workspace dependency {dep.name} duplicates version {dep.version}; "
                    "omit it and let the release publish flow stamp exact pins"
                )
            )

    if errors:
        raise ReleaseCheckError(
            "Release version checks failed:\n  - " + "\n  - ".join(errors)
        )


def validate_rust_publish_order() -> None:
    packages = read_workspace_metadata()
    package_by_name = {pkg.name: pkg for pkg in packages}
    publishable = {pkg.name for pkg in packages if pkg.publishable}
    configured = set(RUST_PUBLISH_ORDER)

    missing = sorted(publishable - configured)
    extra = sorted(configured - publishable)
    errors: list[str] = []
    if missing:
        errors.append(
            f"RUST_PUBLISH_ORDER is missing publishable crates: {', '.join(missing)}"
        )
    if extra:
        errors.append(
            f"RUST_PUBLISH_ORDER contains non-publishable crates: {', '.join(extra)}"
        )

    if not errors:
        order_index = {crate: i for i, crate in enumerate(RUST_PUBLISH_ORDER)}
        # Build a set of mutual (circular) dependency pairs to allow them
        mutual_deps: set[frozenset[str]] = set()
        for crate in RUST_PUBLISH_ORDER:
            for dep in package_by_name[crate].dependencies:
                if dep.name not in publishable or not dep.has_path:
                    continue
                dep_pkg = package_by_name.get(dep.name)
                if dep_pkg and any(
                    d.name == crate and d.has_path for d in dep_pkg.dependencies
                ):
                    mutual_deps.add(frozenset({crate, dep.name}))

        for crate in RUST_PUBLISH_ORDER:
            for dep in package_by_name[crate].dependencies:
                if dep.name not in publishable:
                    continue
                if not dep.has_path:
                    continue
                if dep.kind is DependencyKind.DEV:
                    continue
                if frozenset({crate, dep.name}) in mutual_deps:
                    continue  # circular deps are OK (prior version on crates.io)
                if order_index[dep.name] >= order_index[crate]:
                    errors.append(
                        f"RUST_PUBLISH_ORDER schedules {crate} before its dependency {dep.name}"
                    )

    if errors:
        raise ReleaseCheckError(
            "Rust publish-order checks failed:\n  - " + "\n  - ".join(errors)
        )


def validate_release_metadata() -> None:
    validate_release_versions()
    validate_rust_publish_order()

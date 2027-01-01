#!/usr/bin/env python3
"""Debug-symbol sidecars for release binaries (forge-ci/ci.yml REL-009).

Two subcommands, both run by ``.github/actions/build-target``:

``split``
    Linux post-link carve-out. The release profile builds Linux targets with
    ``split-debuginfo = "off"`` so the linked binary carries ALL of its DWARF,
    including the precompiled std and ``cc``-built C dependencies that rustc's
    ``"packed"`` mode never splits (soldr#3038 measured ~49 MiB of that left
    in the binary beside a ``.dwp``). For each binary this runs::

        objcopy --only-keep-debug <bin> <debug-dir>/<name>.debug
        strip --strip-debug <bin>
        objcopy --add-gnu-debuglink=<debug-dir>/<name>.debug <bin>

    ``--strip-debug`` keeps the function-name symbol table profilers read.

``package``
    Writes one ``<name>-v<version>-<triple>-symbols.tar.zst`` per shipped
    binary from the collected sidecars (Linux ``.debug``, macOS packed
    ``.dSYM/``, Windows ``.pdb``). A missing sidecar is an error: a release
    must never ship a binary whose crash cannot be symbolized.

See ``docs/DEBUG_SIDECARS.md``.
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path


@dataclass(frozen=True)
class Binutils:
    """The ``objcopy`` and ``strip`` able to rewrite one target's ELF files."""

    objcopy: str
    strip: str


def normalize_version(version: str) -> str:
    return version if version.startswith("v") else f"v{version}"


class TargetOs(Enum):
    WINDOWS = "windows"
    MACOS = "macos"
    LINUX = "linux"


def parse_target_os(target: str) -> TargetOs:
    if "windows" in target:
        return TargetOs.WINDOWS
    if "apple-darwin" in target:
        return TargetOs.MACOS
    return TargetOs.LINUX


def sidecar_name(binary: str, target: str) -> str:
    """The sidecar file the toolchain (or ``split``) writes for ``binary``.

    rustc's MSVC linker names a hyphenated bin's PDB after the underscored
    crate name (zccache#276): ``zccache-fp.exe`` -> ``zccache_fp.pdb``.
    """
    match parse_target_os(target):
        case TargetOs.WINDOWS:
            return f"{binary.replace('-', '_')}.pdb"
        case TargetOs.MACOS:
            return f"{binary}.dSYM"
        case TargetOs.LINUX:
            return f"{binary}.debug"


def symbols_archive_name(binary: str, version: str, target: str) -> str:
    return f"{binary}-{normalize_version(version)}-{target}-symbols.tar.zst"


def objcopy_beside(strip_tool: str) -> str:
    """Derive the objcopy that matches a resolved strip.

    ``llvm-strip`` -> ``llvm-objcopy``, ``aarch64-linux-gnu-strip`` ->
    ``aarch64-linux-gnu-objcopy``, ``strip`` -> ``objcopy``. Keeping the pair
    from one toolchain matters: a host ``objcopy`` cannot read aarch64 ELF.
    """
    path = Path(strip_tool)
    name = path.name
    index = name.rfind("strip")
    if index < 0:
        raise ValueError(f"cannot derive objcopy from strip tool {strip_tool!r}")
    derived = name[:index] + "objcopy" + name[index + len("strip") :]
    return str(path.with_name(derived)) if path.parent != Path() else derived


def split_commands(
    binary: Path, debug_file: Path, tools: Binutils
) -> tuple[tuple[str, ...], ...]:
    return (
        (tools.objcopy, "--only-keep-debug", str(binary), str(debug_file)),
        (tools.strip, "--strip-debug", str(binary)),
        (tools.objcopy, f"--add-gnu-debuglink={debug_file}", str(binary)),
    )


def split_binary(binary: Path, debug_dir: Path, tools: Binutils) -> Path:
    debug_dir.mkdir(parents=True, exist_ok=True)
    debug_file = debug_dir / f"{binary.name}.debug"
    for command in split_commands(binary, debug_file, tools):
        subprocess.run(command, check=True)
    if not debug_file.is_file() or debug_file.stat().st_size == 0:
        raise RuntimeError(f"objcopy produced no debug file for {binary}")
    return debug_file


class MissingSidecarError(RuntimeError):
    pass


SIDECAR_SUFFIXES = (".pdb", ".dwp", ".debug", ".dsym")
SKIPPED_DIRS = frozenset({".git", "target", "node_modules", ".venv"})


def is_sidecar_member(name: str) -> bool:
    """True when an archive member or path is (inside) a debug sidecar."""
    parts = [part for part in name.replace("\\", "/").split("/") if part]
    return any(part.lower().endswith(SIDECAR_SUFFIXES) for part in parts)


def distribution_members(path: Path) -> tuple[str, ...]:
    """Member names of a wheel/zip/sdist/crate, or files under a directory."""
    import tarfile
    import zipfile

    if path.is_dir():
        members: list[str] = []
        for child in sorted(path.rglob("*")):
            relative = child.relative_to(path)
            if SKIPPED_DIRS.intersection(relative.parts):
                continue
            members.append(relative.as_posix())
        return tuple(members)
    if zipfile.is_zipfile(path):
        with zipfile.ZipFile(path) as archive:
            return tuple(archive.namelist())
    with tarfile.open(path) as archive:
        return tuple(archive.getnames())


def sidecars_in_distributions(paths: tuple[Path, ...]) -> tuple[str, ...]:
    """REL-009: symbols ship only as release sidecars, never in a package."""
    return tuple(
        f"{path}: {member}"
        for path in paths
        for member in distribution_members(path)
        if is_sidecar_member(member)
    )


def write_symbols_archives(
    binaries: tuple[str, ...],
    version: str,
    target: str,
    debug_dir: Path,
    output_dir: Path,
) -> tuple[Path, ...]:
    """Package one ``-symbols.tar.zst`` per binary; fail on any missing sidecar."""
    missing = [
        sidecar_name(name, target)
        for name in binaries
        if not (debug_dir / sidecar_name(name, target)).exists()
    ]
    if missing:
        raise MissingSidecarError(
            f"missing debug sidecars for {target} in {debug_dir}: {', '.join(missing)}"
        )
    output_dir.mkdir(parents=True, exist_ok=True)
    archives: list[Path] = []
    for name in binaries:
        archive = output_dir / symbols_archive_name(name, version, target)
        root = archive.name.removesuffix(".tar.zst")
        source = debug_dir / sidecar_name(name, target)
        with tempfile.TemporaryDirectory() as scratch:
            stage = Path(scratch) / root
            stage.mkdir()
            if source.is_dir():
                shutil.copytree(source, stage / source.name, symlinks=False)
            else:
                shutil.copy2(source, stage / source.name)
            archive.unlink(missing_ok=True)
            subprocess.run(
                ["tar", "--zstd", "-cf", str(archive), "-C", scratch, root], check=True
            )
        archives.append(archive)
    return tuple(archives)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = parser.add_subparsers(dest="command", required=True)

    split = sub.add_parser("split", help="Carve Linux DWARF out of linked binaries")
    split.add_argument(
        "--strip-tool",
        required=True,
        help="Target-matching strip; objcopy is derived beside it",
    )
    split.add_argument("--objcopy", default=None, help="Override the derived objcopy")
    split.add_argument("--debug-dir", type=Path, required=True)
    split.add_argument("binaries", nargs="+", type=Path)

    package = sub.add_parser(
        "package", help="Write per-binary -symbols.tar.zst archives"
    )
    package.add_argument("--version", required=True)
    package.add_argument("--target", required=True)
    package.add_argument("--debug-dir", type=Path, required=True)
    package.add_argument("--output-dir", type=Path, required=True)
    package.add_argument("--binary", action="append", required=True, dest="binaries")

    check = sub.add_parser(
        "check-dist",
        help="Fail if a wheel/sdist/crate (or source dir) carries debug sidecars",
    )
    check.add_argument("paths", nargs="+", type=Path)
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.command == "split":
        tools = Binutils(
            objcopy=args.objcopy or objcopy_beside(args.strip_tool),
            strip=args.strip_tool,
        )
        for binary in args.binaries:
            print(split_binary(binary, args.debug_dir, tools))
        return 0
    if args.command == "check-dist":
        found = sidecars_in_distributions(tuple(args.paths))
        for entry in found:
            print(
                f"::error::debug sidecar inside a distribution: {entry}",
                file=sys.stderr,
            )
        return 1 if found else 0
    try:
        archives = write_symbols_archives(
            tuple(args.binaries),
            args.version,
            args.target,
            args.debug_dir,
            args.output_dir,
        )
    except MissingSidecarError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1
    for archive in archives:
        print(f"{archive} ({archive.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

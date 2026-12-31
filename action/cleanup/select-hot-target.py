#!/usr/bin/env python3
from __future__ import annotations

# Legacy action-only hot target selector.
#
# This module supports `action/cleanup/prepare-target-snapshot.sh` for
# `cache-target: true` workflows. New soldr/setup-soldr target artifact behavior
# belongs in `zccache rust-plan`; see docs/architecture/target-cache.md.

import argparse
import json
import os
from dataclasses import asdict, dataclass
from pathlib import Path


MUST_KEEP_NAMES = {
    "CACHEDIR.TAG",
    ".rustc_info.json",
    # Sidecar manifest written by `zccache snapshot-fp-record`. Must ride
    # the tar so `snapshot-fp-validate` on the restore side can read it.
    ".zccache-fp-manifest.json",
}
MUST_KEEP_SUFFIXES = {".d", ".rmeta"}
BUILD_METADATA_NAMES = {"output", "invoked.timestamp", "root-output"}


# Runs under whatever `python` the runner provides, so no `slots=True` (3.10+).
@dataclass(frozen=True)
class FileId:
    """Identity of a file on disk; hard links share one."""

    device: int
    inode: int


@dataclass(frozen=True)
class HotStats:
    """Walk counters. Field names are the keys of the printed JSON."""

    visited_files: int
    selected_files: int
    selected_bytes: int
    skipped_files: int
    skipped_bytes: int
    metadata_files: int
    hot_files: int


@dataclass(frozen=True)
class HotSelection:
    """Files to snapshot, relative to the target directory, and their counts."""

    files: tuple[str, ...]
    stats: HotStats


def _is_incremental(path: Path) -> bool:
    return "incremental" in path.parts


def _is_build_out(path: Path) -> bool:
    return "build" in path.parts and "out" in path.parts


def _is_cargo_metadata(path: Path) -> bool:
    if path.name in MUST_KEEP_NAMES:
        return True
    if path.suffix in MUST_KEEP_SUFFIXES:
        return True
    if ".fingerprint" in path.parts:
        return True
    return "build" in path.parts and path.name in BUILD_METADATA_NAMES


def select_hot_files(
    target: Path,
    marker_epoch: float,
    prune_build_script_out: bool,
) -> HotSelection:
    selected: list[str] = []
    seen_inodes: set[FileId] = set()
    visited_files = 0
    selected_bytes = 0
    skipped_files = 0
    skipped_bytes = 0
    metadata_files = 0
    hot_files = 0

    for file_path in target.rglob("*"):
        if not file_path.is_file():
            continue
        rel = file_path.relative_to(target)
        visited_files += 1
        try:
            stat = file_path.stat()
        except OSError:
            skipped_files += 1
            continue

        inode_key = FileId(device=stat.st_dev, inode=stat.st_ino)
        size = 0 if inode_key in seen_inodes else stat.st_size
        seen_inodes.add(inode_key)

        if _is_incremental(rel) or (prune_build_script_out and _is_build_out(rel)):
            skipped_files += 1
            skipped_bytes += size
            continue

        metadata = _is_cargo_metadata(rel)
        hot = marker_epoch > 0 and (
            stat.st_mtime >= marker_epoch or stat.st_atime >= marker_epoch
        )
        if not metadata and not hot:
            skipped_files += 1
            skipped_bytes += size
            continue

        selected.append(rel.as_posix())
        selected_bytes += size
        if metadata:
            metadata_files += 1
        if hot:
            hot_files += 1

    return HotSelection(
        files=tuple(selected),
        stats=HotStats(
            visited_files=visited_files,
            selected_files=len(selected),
            selected_bytes=selected_bytes,
            skipped_files=skipped_files,
            skipped_bytes=skipped_bytes,
            metadata_files=metadata_files,
            hot_files=hot_files,
        ),
    )


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", required=True)
    parser.add_argument("--marker-epoch", type=float, default=0)
    parser.add_argument("--prune-build-script-out", action="store_true")
    parser.add_argument("--list-file", required=True)
    args = parser.parse_args()

    selection = select_hot_files(
        target=Path(args.target),
        marker_epoch=args.marker_epoch,
        prune_build_script_out=args.prune_build_script_out,
    )
    list_file = Path(args.list_file)
    list_file.parent.mkdir(parents=True, exist_ok=True)
    with open(list_file, "wb") as fh:
        for item in selection.files:
            fh.write(os.fsencode(item))
            fh.write(b"\0")
    print(json.dumps(asdict(selection.stats), sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

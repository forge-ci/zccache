#!/usr/bin/env python3
"""Append the zccache release marker footer to built binaries."""

import argparse
from dataclasses import dataclass
from pathlib import Path

MARKER_MAGIC = b"ZCCSYMv1"


@dataclass(frozen=True)
class MarkerLayout:
    """Binary footer shared with crates/zccache-symbols/src/marker.rs."""

    size: int = 128

    offset_sha: int = 0
    offset_version: int = 40
    offset_triple: int = 56
    offset_timestamp: int = 88
    offset_magic: int = 120

    sha_len: int = 40
    version_len: int = 16
    triple_len: int = 32


MARKER = MarkerLayout()


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--triple", required=True)
    parser.add_argument("--timestamp", type=int, required=True)
    return parser.parse_args()


def _write_nul_padded(
    out: bytearray, offset: int, size: int, value: str, field: str
) -> None:
    encoded = value.encode("utf-8")
    if len(encoded) > size:
        raise ValueError(f"{field}: {len(encoded)} bytes exceeds slot size {size}")
    out[offset : offset + len(encoded)] = encoded


def encode_marker(
    *, git_sha: str, version: str, triple: str, build_timestamp: int
) -> bytes:
    if build_timestamp < 0:
        raise ValueError("timestamp must be non-negative")

    out = bytearray(MARKER.size)
    _write_nul_padded(out, MARKER.offset_sha, MARKER.sha_len, git_sha, "git_sha")
    _write_nul_padded(
        out, MARKER.offset_version, MARKER.version_len, version, "version"
    )
    _write_nul_padded(out, MARKER.offset_triple, MARKER.triple_len, triple, "triple")
    out[MARKER.offset_timestamp : MARKER.offset_timestamp + 8] = (
        build_timestamp.to_bytes(8, "little")
    )
    out[MARKER.offset_magic : MARKER.offset_magic + len(MARKER_MAGIC)] = MARKER_MAGIC
    return bytes(out)


def append_marker(binary: Path, marker: bytes) -> None:
    with binary.open("ab") as fh:
        fh.write(marker)
        fh.flush()


def main() -> None:
    args = parse_args()
    marker = encode_marker(
        git_sha=args.sha,
        version=args.version,
        triple=args.triple,
        build_timestamp=args.timestamp,
    )
    append_marker(args.binary, marker)
    print(f"stamped {args.binary} ({len(marker)} bytes appended)")


if __name__ == "__main__":
    main()

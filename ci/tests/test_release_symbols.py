"""REL-009 debug-symbol sidecars (forge-ci/zccache#2266)."""

from __future__ import annotations

import importlib.util
import shutil
import subprocess
import sys
import tarfile
import tomllib
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]


def _load():
    spec = importlib.util.spec_from_file_location(
        "release_symbols", ROOT / "ci" / "release_symbols.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


rs = _load()


def _read_tar_zst(archive: Path) -> set[str]:
    out = archive.with_suffix("")  # .tar
    subprocess.run(["zstd", "-q", "-d", "-f", str(archive), "-o", str(out)], check=True)
    with tarfile.open(out) as tf:
        return {member.name for member in tf.getmembers()}


def test_sidecar_names_per_platform() -> None:
    assert (
        rs.sidecar_name("zccache-fp", "x86_64-unknown-linux-musl") == "zccache-fp.debug"
    )
    assert rs.sidecar_name("zccache-fp", "aarch64-apple-darwin") == "zccache-fp.dSYM"
    assert rs.sidecar_name("zccache-fp", "x86_64-pc-windows-msvc") == "zccache_fp.pdb"


def test_symbols_archive_name_matches_contract() -> None:
    assert (
        rs.symbols_archive_name("zccache", "1.15.23", "x86_64-unknown-linux-gnu")
        == "zccache-v1.15.23-x86_64-unknown-linux-gnu-symbols.tar.zst"
    )


@pytest.mark.parametrize(
    ("strip", "objcopy"),
    [
        ("strip", "objcopy"),
        ("/usr/bin/llvm-strip-18", "/usr/bin/llvm-objcopy-18"),
        ("/opt/x/bin/aarch64-linux-gnu-strip", "/opt/x/bin/aarch64-linux-gnu-objcopy"),
    ],
)
def test_objcopy_derived_from_matching_strip(strip: str, objcopy: str) -> None:
    assert rs.objcopy_beside(strip) == objcopy


def test_split_commands_keep_debug_strip_then_debuglink(tmp_path: Path) -> None:
    tools = rs.Binutils(objcopy="objcopy", strip="strip")
    binary, debug = tmp_path / "zccache", tmp_path / "dbg" / "zccache.debug"
    assert rs.split_commands(binary, debug, tools) == (
        ("objcopy", "--only-keep-debug", str(binary), str(debug)),
        ("strip", "--strip-debug", str(binary)),
        ("objcopy", f"--add-gnu-debuglink={debug}", str(binary)),
    )


def test_package_fails_when_a_sidecar_is_missing(tmp_path: Path) -> None:
    debug_dir = tmp_path / "staging-debug"
    debug_dir.mkdir()
    (debug_dir / "zccache.debug").write_bytes(b"dwarf")
    with pytest.raises(rs.MissingSidecarError, match="zccache-fp.debug"):
        rs.write_symbols_archives(
            ("zccache", "zccache-fp"),
            "1.0.0",
            "x86_64-unknown-linux-musl",
            debug_dir,
            tmp_path / "out",
        )
    assert (
        rs.main(
            [
                "package",
                "--version",
                "1.0.0",
                "--target",
                "x86_64-unknown-linux-musl",
                "--debug-dir",
                str(debug_dir),
                "--output-dir",
                str(tmp_path / "out"),
                "--binary",
                "zccache",
                "--binary",
                "zccache-fp",
            ]
        )
        == 1
    )


@pytest.mark.skipif(shutil.which("zstd") is None, reason="needs zstd")
def test_package_writes_one_archive_per_binary(tmp_path: Path) -> None:
    debug_dir = tmp_path / "staging-debug"
    (debug_dir / "zccache.dSYM" / "Contents" / "Resources" / "DWARF").mkdir(
        parents=True
    )
    (
        debug_dir / "zccache.dSYM" / "Contents" / "Resources" / "DWARF" / "zccache"
    ).write_bytes(b"dwarf")
    (debug_dir / "zccache-fp.dSYM").mkdir()
    archives = rs.write_symbols_archives(
        ("zccache", "zccache-fp"),
        "1.0.0",
        "aarch64-apple-darwin",
        debug_dir,
        tmp_path / "out",
    )
    assert [a.name for a in archives] == [
        "zccache-v1.0.0-aarch64-apple-darwin-symbols.tar.zst",
        "zccache-fp-v1.0.0-aarch64-apple-darwin-symbols.tar.zst",
    ]
    members = _read_tar_zst(archives[0])
    assert (
        "zccache-v1.0.0-aarch64-apple-darwin-symbols/zccache.dSYM/Contents/Resources/DWARF/zccache"
        in members
    )


@pytest.mark.skipif(
    not all(shutil.which(t) for t in ("cc", "objcopy", "strip", "readelf")),
    reason="needs cc and binutils",
)
def test_split_moves_dwarf_into_sidecar_and_links_it(tmp_path: Path) -> None:
    source = tmp_path / "main.c"
    source.write_text(
        "int answer(void) { return 42; }\nint main(void) { return answer() - 42; }\n"
    )
    binary = tmp_path / "zccache"
    subprocess.run(["cc", "-g", "-o", str(binary), str(source)], check=True)

    debug = rs.split_binary(
        binary, tmp_path / "staging-debug", rs.Binutils("objcopy", "strip")
    )

    def sections(path: Path) -> str:
        out = tmp_path / f"{path.name}.sections"
        with out.open("w") as handle:
            subprocess.run(["readelf", "-SW", str(path)], check=True, stdout=handle)
        return out.read_text()

    assert ".debug_info" not in sections(binary)
    assert ".gnu_debuglink" in sections(binary)
    assert ".debug_info" in sections(debug)
    assert ".symtab" in sections(binary), "--strip-debug must keep the symbol table"
    assert subprocess.run([str(binary)], check=False).returncode == 0


def test_release_profile_keeps_line_tables_and_no_build_strip() -> None:
    profile = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))[
        "profile"
    ]["release"]
    assert profile["debug"] in ("line-tables-only", "limited", "full", 1, 2, True)
    assert profile.get("strip", "none") in ("none", False)


def test_build_target_action_wires_rel_009() -> None:
    action = (ROOT / ".github" / "actions" / "build-target" / "action.yml").read_text(
        encoding="utf-8"
    )
    # Linux turns rustc's packed split off and carves DWARF after the link.
    assert 'echo "CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=off" >> "$GITHUB_ENV"' in action
    assert "python ci/release_symbols.py split" in action
    assert "Repair missing Linux debug sidecars" not in action
    assert 'require=("zccache.debug" "zccache-fp.debug")' in action
    # One symbols archive per binary + target, packaged beside the binary.
    assert "python ci/release_symbols.py package" in action
    assert "--binary zccache --binary zccache-fp" in action


def test_release_uploads_symbols_archives_into_sha256sums() -> None:
    workflow = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    assert "*-symbols.tar.zst" in workflow


def _matrix_block(workflow: str, target: str) -> str:
    start = workflow.index(f"- target: {target}\n")
    ends = [
        i
        for i in (workflow.find("- target:", start + 1), workflow.find("\n\n", start))
        if i >= 0
    ]
    return workflow[start : min(ends, default=len(workflow))]


def test_release_requires_sidecars_on_every_target() -> None:
    # #2266: aarch64-pc-windows-msvc no longer opts out of REL-009.
    workflow = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    assert 'require_debug_sidecars: "false"' not in workflow
    assert "matrix.require_debug_sidecars" not in workflow
    assert 'require_debug_sidecars: "true"' in workflow
    assert "require_debug_sidecars" not in _matrix_block(
        workflow, "aarch64-pc-windows-msvc"
    )


def test_legacy_debug_archive_renamed_to_symbols_archives() -> None:
    # The per-target `-debug` archive is replaced by the per-binary
    # `-symbols.tar.zst` assets; `zccache symbols install` still reads both.
    action = (ROOT / ".github" / "actions" / "build-target" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "--debug-input-dir" not in action


@pytest.mark.parametrize(
    ("member", "flagged"),
    [
        ("zccache/_native.abi3.so", False),
        ("zccache-1.0.0/src/lib.rs", False),
        ("zccache/_native.pdb", True),
        ("zccache/bin/zccache.debug", True),
        ("zccache.dSYM/Contents/Info.plist", True),
        ("pkg/zccache-fp.dwp", True),
    ],
)
def test_is_sidecar_member(member: str, flagged: bool) -> None:
    assert rs.is_sidecar_member(member) is flagged


def test_check_dist_rejects_wheel_carrying_sidecar(tmp_path: Path) -> None:
    import zipfile

    clean = tmp_path / "clean-1.0-py3-none-any.whl"
    with zipfile.ZipFile(clean, "w") as archive:
        archive.writestr("zccache/__init__.py", "")
    dirty = tmp_path / "dirty-1.0.tar.gz"
    src = tmp_path / "src" / "dirty-1.0"
    src.mkdir(parents=True)
    (src / "zccache.pdb").write_bytes(b"pdb")
    with tarfile.open(dirty, "w:gz") as archive:
        archive.add(src, arcname="dirty-1.0")
    assert rs.main(["check-dist", str(clean)]) == 0
    assert rs.main(["check-dist", str(clean), str(dirty)]) == 1
    assert rs.sidecars_in_distributions((dirty,)) == (
        f"{dirty}: dirty-1.0/zccache.pdb",
    )


def test_check_dist_walks_crate_sources_skipping_target(tmp_path: Path) -> None:
    (tmp_path / "target" / "release").mkdir(parents=True)
    (tmp_path / "target" / "release" / "zccache.dwp").write_bytes(b"x")
    (tmp_path / "src").mkdir()
    (tmp_path / "src" / "lib.rs").write_text("")
    assert rs.main(["check-dist", str(tmp_path)]) == 0
    (tmp_path / "src" / "stray.debug").write_bytes(b"x")
    assert rs.main(["check-dist", str(tmp_path)]) == 1


def test_release_checks_distributions_for_sidecars() -> None:
    workflow = (ROOT / ".github" / "workflows" / "auto-release.yml").read_text(
        encoding="utf-8"
    )
    assert "python ci/release_symbols.py check-dist dist/wheels/*.whl" in workflow
    assert "python ci/release_symbols.py check-dist dist/sdist/*.tar.gz" in workflow
    assert (
        "python ci/release_symbols.py check-dist crates/zccache crates/*/src"
        in workflow
    )


def test_no_debug_sidecars_are_tracked_in_the_repository(tmp_path: Path) -> None:
    # Committed MSVC .pdb files under crates/*/python would ride into the
    # PyPI wheel/sdist; sidecars ship only as *-symbols.tar.zst assets.
    listing = tmp_path / "ls-files.txt"
    with listing.open("wb") as out:
        subprocess.run(
            ["git", "-C", str(ROOT), "ls-files", "-z"], check=True, stdout=out
        )
    tracked = listing.read_bytes().decode().split("\0")
    assert [path for path in tracked if path and rs.is_sidecar_member(path)] == []

#!/usr/bin/env python3
# DOCUMENTED COPY of forge-ci/soldr .github/scripts/node_cache_domain.py
# (soldr main @ 517c8e18). Keep in sync with the source;
# zccache-only edits: none. Ported for the Lint jobs (see soldr#4649).
"""Back the host CI cache domain with a forge node-local cache (gh-runner#405).

Self-hosted forge Dells export ``FORGE_NODE_CACHE=1`` and mount tool caches
into the job container. With all four tool directories provided (gh-runner#412),
the per-slot zccache mount backs the CI cache domain. A PR job's private,
writable zccache clone does too when its other mounts are read-only
(soldr#4618). Acquire the slot
before setup-soldr can replace the runner's cache variables, then select it
after setup. The daemon opens the real directory ``<slot>/host-ci``.

The Dylint trees are linked separately:
* ``target/dylint/{libraries,target}``      -> ``<slot>/dylint-trees/...``

Cold slots are seeded by the actions/cache restore steps. A successful job
records the Dylint inventory, so an intact slot can skip those restores. Saves are only
needed when the job has no persistent slot.

Older runners that only provide the shared Soldr root still need leases.
``acquire`` leases the first free slot directory (``mkdir`` is atomic) and
``release`` drops it. A lease older than ``STALE_SECS`` is reclaimed. When no
slot is free the job uses actions/cache with a workspace-backed domain.
Release removes that domain after the final cache save and log upload.

Usage:
  node_cache_domain.py acquire --target T --runner-temp DIR --workspace DIR
  node_cache_domain.py select --target T --runner-temp DIR
  node_cache_domain.py attach-dylint --runner-temp DIR --workspace DIR
  node_cache_domain.py release --runner-temp DIR
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import sys
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from uuid import uuid4

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import typed_env as _env
from ci.env_keys import EnvKey

SLOTS = 4
STALE_SECS = 6 * 3600
LEASE = ".lease"
WARM = ".warm"
STATE_FILE = "forge-node-cache-slot"
FALLBACK_STATE_FILE = "forge-host-ci-fallback"
# Mount types that keep file data in memory, so nothing persists there.
RAM_FILESYSTEMS = frozenset({"tmpfs", "ramfs"})
DYLINT_ATTACHED = "forge-node-cache-dylint-attached"
DYLINT_TREES = ("libraries", "target")
# soldr#4442: workspace-relative staging root so @actions/cache hashes one
# identical path string on both Dell and GitHub-hosted runners.
ACTIONS_CACHE_STAGE_ROOT = ".soldr-actions-cache"


@dataclass(frozen=True)
class StageMapping:
    stage_rel: str
    cache_rel: str


ACTIONS_CACHE_LAYERS: dict[str, tuple[StageMapping, ...]] = {
    "tier-2": (StageMapping("zccache-daemon-state", "cache/zccache/daemon-state"),),
    "dylint-driver": (
        StageMapping("dylint/drivers", "dylint/drivers"),
        StageMapping("dylint/prepared", "dylint/prepared"),
    ),
}
RUNNER_CACHE_DIRS = (
    "SOLDR_CACHE_DIR",
    "ZCCACHE_CACHE_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
)


def enabled(env: dict[str, str]) -> bool:
    return env.get("FORGE_NODE_CACHE") == "1" and bool(env.get("SOLDR_CACHE_DIR"))


def zccache_mount_only(env: dict[str, str]) -> bool:
    """soldr#4618: a PR job's writable zccache clone backs the domain alone.

    A same-repo PR job is classed ``internal``: the runner hook mounts a
    private copy-on-write clone of the base ref's zccache snapshot and leaves
    the ``soldr``, ``cargo`` and ``rustup`` mounts read-only, so it never
    exports ``FORGE_NODE_CACHE=1``. The clone is private to the job and its
    writes are discarded, so using it cannot leak into a trusted generation.
    """
    if env.get("FORGE_NODE_CACHE_TRUST") not in ("trusted", "internal"):
        return False
    mount = env.get("ZCCACHE_CACHE_DIR")
    if not mount:
        return False
    path = Path(mount)
    return path.is_dir() and os.access(path, os.W_OK | os.X_OK)


def _try_lease(slot: Path, owner: str, now: float) -> bool:
    lease = slot / LEASE
    slot.mkdir(parents=True, exist_ok=True)
    try:
        lease.mkdir()
    except FileExistsError:
        try:
            age = now - lease.stat().st_mtime
        except FileNotFoundError:
            return False
        if age < STALE_SECS:
            return False
        shutil.rmtree(lease, ignore_errors=True)
        try:
            lease.mkdir()
        except FileExistsError:
            return False
    (lease / "owner").write_text(owner + "\n", encoding="utf-8")
    return True


def _link(link: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.is_file():
        link.unlink()
    elif link.exists():
        shutil.rmtree(link)
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(dest, target_is_directory=True)


def acquire(
    env: dict[str, str], target: str, runner_temp: Path, workspace: Path
) -> Path | None:
    cache_enabled = enabled(env)
    runner_slot = (
        cache_enabled and all(env.get(name) for name in RUNNER_CACHE_DIRS)
    ) or (zccache_mount_only(env))
    github_env = env.get("GITHUB_ENV")
    if not (cache_enabled or runner_slot):
        print("node cache: persistent cache unavailable -- using actions/cache")
        return None
    mount = Path(env["ZCCACHE_CACHE_DIR"] if runner_slot else env["SOLDR_CACHE_DIR"])
    root = mount.resolve() / "soldr-host-ci" / target
    if root.is_relative_to(runner_temp.resolve()):
        print(f"node cache: ignoring temporary cache root {root}")
        return None
    slot: Path | None
    if runner_slot:
        # The Soldr mount is shared. Keep daemon state in the isolated mount.
        slot = root
        print(f"node cache: using runner slot {slot}")
    else:
        owner = f"{env.get('GITHUB_RUN_ID', '?')}/{env.get('GITHUB_JOB', '?')}"
        now = time.time()
        slot = next(
            (
                root / f"slot-{i}"
                for i in range(SLOTS)
                if _try_lease(root / f"slot-{i}", owner, now)
            ),
            None,
        )
        if slot is None:
            print(
                f"node cache: all {SLOTS} slots under {root} busy -- using actions/cache"
            )
            return None
        print(f"node cache: leased {slot}")
    runner_temp.mkdir(parents=True, exist_ok=True)
    (runner_temp / DYLINT_ATTACHED).unlink(missing_ok=True)
    (runner_temp / STATE_FILE).write_text(str(slot), encoding="utf-8")
    warm = _reuse_dylint(slot, runner_temp, workspace)
    if github_env:
        with Path(github_env).open("a", encoding="utf-8") as output:
            output.write("FORGE_NODE_CACHE_HELD=1\n")
            if warm:
                output.write("FORGE_NODE_CACHE_WARM=1\n")
    return slot


def _mount_fstype(path: Path) -> str | None:
    try:
        mountinfo = Path("/proc/self/mountinfo").read_text(
            encoding="utf-8", errors="surrogateescape"
        )
    except OSError:
        return None
    path = path.resolve()
    best_depth = 0
    fstype = None
    for line in mountinfo.split("\n"):
        mount, separator, filesystem = line.partition(" - ")
        fields = mount.split()
        if not separator or len(fields) < 5 or not filesystem:
            continue
        mountpoint = Path(
            re.sub(r"\\([0-7]{3})", lambda match: chr(int(match[1], 8)), fields[4])
        )
        depth = len(mountpoint.parts)
        if depth >= best_depth and path.is_relative_to(mountpoint):
            best_depth = depth
            fstype = filesystem.split()[0]
    return fstype


def _workspace_domain(
    env: dict[str, str], target: str, runner_temp: Path
) -> Path | None:
    candidates = []
    if runner_workspace := env.get("RUNNER_WORKSPACE"):
        candidates.append(Path(runner_workspace))
    if workspace := env.get("GITHUB_WORKSPACE"):
        candidates.append(Path(workspace).parent)
    for base in dict.fromkeys(candidates):
        domain = base.resolve() / ".soldr-host-ci" / target
        fstype = _mount_fstype(domain)
        if fstype in RAM_FILESYSTEMS:
            print(f"node cache: skipping {domain} on {fstype}")
            continue
        if domain.is_symlink() or domain.parent.is_symlink():
            raise ValueError(f"host CI cache root uses a symlink: {domain}")
        try:
            domain.mkdir(parents=True, exist_ok=True)
        except OSError as exc:
            print(f"node cache: cannot use {domain}: {exc}")
            continue
        runner_temp.mkdir(parents=True, exist_ok=True)
        (runner_temp / FALLBACK_STATE_FILE).write_text(str(domain), encoding="utf-8")
        print(
            (
                f"node cache: selected {domain} "
                f"(workspace fallback, {fstype or 'filesystem type unavailable'})"
            )
        )
        return domain
    return None


def select(env: dict[str, str], target: str, runner_temp: Path) -> None:
    state = runner_temp / STATE_FILE
    if state.is_file():
        slot = Path(state.read_text(encoding="utf-8").strip())
        domain = slot / "host-ci"
        print(f"node cache: selected {domain} (persistent node cache slot)")
    else:
        domain = _workspace_domain(env, target, runner_temp)
        if domain is None:
            domain = runner_temp / "soldr-host-ci" / target
            print(
                f"node cache: selected {domain} (last resort: no usable workspace fallback)"
            )
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    domain.mkdir(parents=True, exist_ok=True)
    with Path(env["GITHUB_ENV"]).open("a", encoding="utf-8") as output:
        output.write(f"SOLDR_CACHE_DIR={domain}\n")
        output.write(f"ZCCACHE_CACHE_DIR={domain / 'cache' / 'zccache'}\n")


def _retry_read_only_cleanup(
    remove: Callable[[str], object],
    path: str,
    error: BaseException,
) -> None:
    if not isinstance(error, PermissionError) or remove not in (os.unlink, os.rmdir):
        raise error
    entry = Path(path)
    parent = entry.parent
    # On Unix, unlink needs write access to the containing directory.
    # Leave object file modes alone since they may have other hard links.
    parent.chmod(parent.stat().st_mode | stat.S_IWUSR)
    if os.name == "nt" and remove is os.unlink and not entry.is_symlink():
        entry.chmod(entry.stat().st_mode | stat.S_IWUSR)
    remove(path)


def _discard_tree(path: Path) -> None:
    try:
        if path.is_symlink():
            path.unlink()
        else:
            # onerror also works with the runner's older system Python.
            # pylint: disable-next=deprecated-argument
            shutil.rmtree(
                path,
                onerror=lambda remove, entry, error: _retry_read_only_cleanup(
                    remove, entry, error[1]
                ),
            )
    except FileNotFoundError:
        pass
    except OSError as exc:
        print(f"::warning::node cache: could not remove {path}: {exc}")


def _dylint_inventory(slot: Path) -> str:
    """Fingerprint the path, type and size of every entry without reading payloads."""
    root = slot / "dylint-trees"
    digest = hashlib.sha256()

    def visit(path: Path) -> None:
        info = path.lstat()
        mode = info.st_mode
        value: str | int = 0
        if stat.S_ISLNK(mode):
            value = os.readlink(path)
        elif stat.S_ISREG(mode):
            value = info.st_size
        record = (path.relative_to(root).as_posix(), stat.S_IFMT(mode), value)
        digest.update(json.dumps(record).encode("utf-8") + b"\n")
        if stat.S_ISDIR(mode):
            for child in sorted(path.iterdir()):
                visit(child)

    for name in DYLINT_TREES:
        tree = root / name
        if tree.is_symlink() or not tree.is_dir():
            raise FileNotFoundError(tree)
        visit(tree)
    return f"dylint-inventory-v1 {digest.hexdigest()}\n"


def _dylint_cache_hit(slot: Path) -> bool:
    try:
        return (slot / WARM).read_text(encoding="utf-8") == _dylint_inventory(slot)
    except (OSError, UnicodeError):
        return False


def _reuse_dylint(slot: Path, runner_temp: Path, workspace: Path) -> bool:
    warm = _dylint_cache_hit(slot)
    # A build can modify the trees. Only successful jobs may seal them again.
    (slot / WARM).unlink(missing_ok=True)
    if warm and attach_dylint(runner_temp, workspace, reuse=True):
        return True
    for tree in DYLINT_TREES:
        path = workspace / "target" / "dylint" / tree
        if path.is_symlink():
            path.unlink()
    return False


def _replace_dylint_tree(source: Path | None, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    # Same-parent renames also work when we cannot modify the old tree's "..".
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        if source is None:
            incoming.mkdir()
        else:
            shutil.copytree(source, incoming, symlinks=True)
        if dest.is_symlink() or dest.exists():
            dest.rename(previous)
            keep_previous = True
        try:
            incoming.rename(dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                previous.rename(dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming)
        if keep_previous:
            print(f"::warning::node cache: previous Dylint tree retained at {previous}")
        else:
            _discard_tree(previous)


def attach_dylint(runner_temp: Path, workspace: Path, *, reuse: bool = False) -> bool:
    try:
        state = runner_temp / STATE_FILE
        if not state.is_file():
            return False
        slot = Path(state.read_text(encoding="utf-8").strip())
        for tree in DYLINT_TREES:
            path = workspace / "target" / "dylint" / tree
            dest = slot / "dylint-trees" / tree
            # Tar can replace a symlink at an archive root. Adopt the restored
            # tree before linking the workspace back to the slot.
            if not reuse:
                if path.is_symlink():
                    path.unlink()
                restored = path if path.is_dir() else None
                _replace_dylint_tree(restored, dest)
            _link(path, dest)
        (runner_temp / DYLINT_ATTACHED).touch()
        return True
    except KeyboardInterrupt:
        raise
    # Cache population is optional, including on unexpected failures.
    # pylint: disable-next=broad-exception-caught
    except Exception as exc:
        print(f"::warning::node cache: could not attach Dylint trees: {exc}")
        return False


def _adopt_directory(source: Path, dest: Path) -> None:
    """Atomically replace ``dest`` with ``source``, keeping ``dest`` a real dir."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        try:
            source.rename(incoming)
        except OSError:
            shutil.copytree(source, incoming, symlinks=True)
            _discard_tree(source)
        if dest.is_symlink() or dest.exists():
            dest.rename(previous)
            keep_previous = True
        try:
            incoming.rename(dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                previous.rename(dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming)
        if not keep_previous:
            _discard_tree(previous)


def attach_restored(workspace: Path, soldr_cache_dir: Path, layer: str) -> bool:
    """Adopt workspace-relative Actions cache payload into ``SOLDR_CACHE_DIR``.

    soldr#4442: ``@actions/cache`` hashes the literal ``path`` into the entry
    version. Restoring into a workspace-relative directory guarantees identical
    versions across Dell and hosted runners, while moving the payload into
    ``SOLDR_CACHE_DIR`` keeps ``SOLDR_CACHE_DIR`` a non-symlink directory
    (soldr#4420) and leaves the workspace clean for ``git status``.
    """
    if soldr_cache_dir.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {soldr_cache_dir}")
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    moved = False
    for mapping in ACTIONS_CACHE_LAYERS[layer]:
        src = stage_root / mapping.stage_rel
        dst = soldr_cache_dir / mapping.cache_rel
        if src.is_dir() and not src.is_symlink():
            _adopt_directory(src, dst)
            moved = True
    cleanup_stage(workspace)
    return moved


def stage_save(workspace: Path, soldr_cache_dir: Path, layer: str) -> bool:
    """Stage a ``SOLDR_CACHE_DIR`` subtree at its workspace-relative path for save."""
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    staged = False
    for mapping in ACTIONS_CACHE_LAYERS[layer]:
        src = soldr_cache_dir / mapping.cache_rel
        dst = stage_root / mapping.stage_rel
        if not src.is_dir():
            continue
        _discard_tree(dst)
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(src, dst, symlinks=True)
        staged = True
    return staged


def cleanup_stage(workspace: Path) -> None:
    """Remove the temporary workspace-relative Actions cache staging directory."""
    stage_root = workspace / ACTIONS_CACHE_STAGE_ROOT
    if stage_root.exists() or stage_root.is_symlink():
        _discard_tree(stage_root)


def release(runner_temp: Path, *, success: bool = False) -> None:
    fallback = runner_temp / FALLBACK_STATE_FILE
    if fallback.is_file():
        domain = Path(fallback.read_text(encoding="utf-8").strip())
        if domain.is_absolute() and domain.parent.name == ".soldr-host-ci":
            _discard_tree(domain)
        if not domain.exists():
            fallback.unlink()
    state = runner_temp / STATE_FILE
    if not state.is_file():
        return
    slot = Path(state.read_text(encoding="utf-8").strip())
    attached = runner_temp / DYLINT_ATTACHED
    try:
        if success and attached.is_file():
            try:
                inventory = _dylint_inventory(slot)
            except OSError as exc:
                print(f"::warning::node cache: could not seal Dylint trees: {exc}")
            else:
                pending = slot / f".warm-{uuid4().hex}.incoming"
                try:
                    pending.write_text(inventory, encoding="utf-8")
                    pending.replace(slot / WARM)
                finally:
                    pending.unlink(missing_ok=True)
    finally:
        shutil.rmtree(slot / LEASE, ignore_errors=True)
        attached.unlink(missing_ok=True)
        state.unlink()
    print(f"node cache: finished {slot}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "action",
        choices=(
            "acquire",
            "select",
            "attach-dylint",
            "attach-restored",
            "stage-save",
            "cleanup-stage",
            "release",
        ),
    )
    parser.add_argument("--target")
    parser.add_argument("--layer", choices=tuple(ACTIONS_CACHE_LAYERS))
    parser.add_argument("--soldr-cache-dir", type=Path)
    parser.add_argument("--runner-temp", type=Path, required=True)
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)
    if args.action == "release":
        release(
            args.runner_temp,
            success=_env.get(EnvKey.FORGE_NODE_CACHE_JOB_STATUS) == "success",
        )
        return 0
    if args.action == "attach-dylint":
        attach_dylint(args.runner_temp, args.workspace)
        return 0
    if args.action == "cleanup-stage":
        cleanup_stage(args.workspace)
        return 0
    if args.action in ("attach-restored", "stage-save"):
        if not args.layer:
            parser.error(f"{args.action} needs --layer")
        cache_dir = args.soldr_cache_dir or (
            Path(_env.require(EnvKey.SOLDR_CACHE_DIR))
            if _env.get(EnvKey.SOLDR_CACHE_DIR)
            else None
        )
        if cache_dir is None:
            parser.error(f"{args.action} needs --soldr-cache-dir or SOLDR_CACHE_DIR")
        if args.action == "attach-restored":
            attach_restored(args.workspace, cache_dir, args.layer)
        else:
            stage_save(args.workspace, cache_dir, args.layer)
        return 0
    if not args.target:
        parser.error(f"{args.action} needs --target")
    if args.action == "select":
        select(_env.snapshot(), args.target, args.runner_temp)
    else:
        acquire(_env.snapshot(), args.target, args.runner_temp, args.workspace)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

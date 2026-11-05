"""Resolve the release preflight outputs without trusting GitHub error bodies."""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Callable

from ci.release_checks import read_workspace_version


def resolve_release(
    *, version: str, ref_type: str, ref_name: str, event_name: str,
    raw_tag: str, sha: str, tag_exists: Callable[[str], bool],
    release_body: Callable[[str], str],
) -> dict[str, str]:
    """Preserve tag/ref selection and ignore absent or malformed releases."""
    if ref_type == "tag":
        tag = ref_name.removeprefix("refs/tags/")
        checkout_ref = tag
    else:
        tag = raw_tag.removeprefix("refs/tags/")
        if tag:
            checkout_ref = tag if tag_exists(tag) else sha
        elif event_name == "workflow_dispatch":
            # Recovery builds the selected revision, even if an old tag exists.
            tag, checkout_ref = version, sha
        elif tag_exists(version):
            tag = checkout_ref = version
        elif tag_exists(f"v{version}"):
            tag = checkout_ref = f"v{version}"
        else:
            tag, checkout_ref = version, sha

    normalized_tag = tag.removeprefix("v")
    if normalized_tag != version:
        raise ValueError(f"Tag {tag} does not match workspace version {version}")

    exists = False
    for candidate in dict.fromkeys((tag, normalized_tag, f"v{normalized_tag}")):
        try:
            data = json.loads(release_body(candidate))
        except json.JSONDecodeError:
            continue
        if not isinstance(data, dict) or "message" in data:
            continue
        if data.get("published_at"):
            exists = True
            print(f"Release {candidate} is already published at {data['published_at']}; "
                  "release job will update it")
            break

    return {"checkout_ref": checkout_ref, "release_tag": tag, "version": version,
            "github_release_exists": str(exists).lower()}


def main() -> None:
    def tag_exists(tag: str) -> bool:
        return subprocess.run(
            ["git", "rev-parse", "-q", "--verify", f"refs/tags/{tag}"],
            stdout=subprocess.DEVNULL, check=False, timeout=30,
        ).returncode == 0

    def release_body(tag: str) -> str:
        # gh writes error bodies to stdout even when its exit code is nonzero.
        return subprocess.run(
            ["gh", "api", f"repos/{os.environ['GITHUB_REPOSITORY']}/releases/tags/{tag}"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
            check=False, timeout=60,
        ).stdout

    outputs = resolve_release(
        version=read_workspace_version(), ref_type=os.environ["GITHUB_REF_TYPE"],
        ref_name=os.environ["GITHUB_REF_NAME"], event_name=os.environ["GITHUB_EVENT_NAME"],
        raw_tag=os.environ.get("RAW_TAG", ""), sha=os.environ["GITHUB_SHA"],
        tag_exists=tag_exists, release_body=release_body,
    )
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        for key, value in outputs.items():
            output.write(f"{key}={value}\n")


if __name__ == "__main__":
    main()

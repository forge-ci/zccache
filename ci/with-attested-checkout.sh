#!/usr/bin/env bash
# Run in the runner's private snapshot at the original build path when warm.
set -euo pipefail

case "${FORGE_ATTEST_MODE:-cold}" in
  exact-tree|branch-ancestor)
    workspace=$(pwd -P)
    work=${FORGE_ATTEST_WORK:?runner reported a warm attestation without a checkout}
    if [[ "$work" != "/opt/forge-work/${GITHUB_REPOSITORY,,}" || ! -d "$work/.git" ]]; then
      echo "Invalid attested checkout: $work" >&2
      exit 1
    fi
    head=$(git -C "$workspace" rev-parse HEAD)
    if [[ "$(git -C "$work" rev-parse HEAD)" != "$head" ]]; then
      git -C "$work" fetch --no-tags --no-recurse-submodules --update-shallow "$workspace" HEAD
      git -C "$work" checkout --detach "$head"
    fi
    echo "Using attested checkout ($FORGE_ATTEST_MODE) at $work"
    (cd "$work" && exec "$@")
    ;;
  *)
    echo "Using Actions checkout (no warm attested base)"
    exec "$@"
    ;;
esac

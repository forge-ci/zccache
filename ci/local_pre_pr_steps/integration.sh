#!/usr/bin/env bash
set -euo pipefail
features="zccache/zccache-bin,zccache/daemon-bin,zccache/download-bin,zccache/download-daemon-bin,zccache/fingerprint-bin,zccache/stamp-bin,zccache/ci-bin,zccache/crash-tools,zccache/tokio-console,zccache/test-support,zccache/heap-profile"
soldr cargo test --workspace --features "$features" --no-fail-fast --no-run
soldr cargo test --workspace --features "$features" --no-fail-fast

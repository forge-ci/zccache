#!/usr/bin/env bash
set -euo pipefail
export RUSTUP_TOOLCHAIN="$(sed -nE 's/^channel[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' /src/rust-toolchain.toml | head -n1)"
fixture_dir="$(python3 /src/ci/rust_test_fixture.py)"
export ZCCACHE_TEST_RUSTC="${fixture_dir}/rustc"
export ZCCACHE_TEST_CARGO="${fixture_dir}/cargo"
features="zccache/zccache-bin,zccache/daemon-bin,zccache/download-bin,zccache/download-daemon-bin,zccache/fingerprint-bin,zccache/stamp-bin,zccache/ci-bin,zccache/crash-tools,zccache/tokio-console,zccache/test-support,zccache/heap-profile"
soldr cargo test --workspace --features "$features" --no-fail-fast --no-run
soldr cargo test --workspace --features "$features" --no-fail-fast -- --test-threads=1

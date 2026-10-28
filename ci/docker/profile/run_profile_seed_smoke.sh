#!/usr/bin/env bash
set -euo pipefail

source /work/ci/docker/profile/seed_bosn_toolchain.sh
seed_soldr_home
first_cargo="$CARGO_HOME"
first_rustup="$RUSTUP_HOME"
seed_soldr_home
if [[ "$CARGO_HOME" != "$first_cargo" || "$RUSTUP_HOME" != "$first_rustup" ]]; then
    echo "ERROR: warm profile seed changed homes" >&2
    exit 1
fi
export RUSTUP_TOOLCHAIN="$RUST_VERSION"
export SOLDR_TRUST_INHERITED_ENV=1
cd /tmp
fixture_dir="$(python3 /work/ci/rust_test_fixture.py)"
if [[ ! -x "$fixture_dir/rustc" || ! -x "$fixture_dir/cargo" ]]; then
    echo "ERROR: managed Rust fixture shims were not created" >&2
    exit 1
fi
printf 'profile seed and managed Rust fixtures verified\n'

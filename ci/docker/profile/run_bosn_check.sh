#!/usr/bin/env bash

# Run repository lint and unit-test contracts in Bosn's Linux toolchain.
# The checkout is bind-mounted from the host and may contain Windows-local
# .cargo/.rustup homes, so every Rust command runs outside it with the seeded
# Linux homes explicitly preserved.
set -euo pipefail

MODE="${1:-}"
case "${MODE}" in
    lint|test)
        ;;
    *)
        echo "usage: run_bosn_check.sh {lint|test}" >&2
        exit 2
        ;;
esac

PREBUILD_BIN_FEATURES="zccache-bin,daemon-bin,download-bin,download-daemon-bin,fingerprint-bin,stamp-bin,ci-bin,crash-tools,tokio-console,test-support"

source /work/ci/docker/profile/seed_bosn_toolchain.sh

run_soldr() {
    cd /tmp
    soldr --trust-inherited-soldr-env "$@"
}

seed_soldr_home
case "${MODE}" in
    lint)
        run_soldr cargo fmt --manifest-path /work/Cargo.toml --all -- --check
        run_soldr cargo clippy --manifest-path /work/Cargo.toml --workspace --all-targets -- -D warnings
        ;;
    test)
        export RUSTUP_TOOLCHAIN="${RUST_VERSION}"
        export SOLDR_TRUST_INHERITED_ENV=1
        cd /tmp
        fixture_dir="$(python3 /work/ci/rust_test_fixture.py)"
        export ZCCACHE_TEST_RUSTC="${fixture_dir}/rustc"
        export ZCCACHE_TEST_CARGO="${fixture_dir}/cargo"
        # Mirror ci/test.py's required-bin prebuild and serial unit-test path
        # without letting its /work subprocess rediscover host toolchain homes.
        run_soldr cargo build --manifest-path /work/Cargo.toml -p zccache --bins --features "${PREBUILD_BIN_FEATURES}"
        run_soldr cargo test --manifest-path /work/Cargo.toml --workspace -- --test-threads=1
        ;;
esac

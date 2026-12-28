#!/usr/bin/env bash
# The local gate's `tests` lane, inside the isolated bosn container
# (bosn.toml [task.gate-test]; zackees/ci.yml#168 GATE-005).
#
# Runs exactly the test commands of the remote Integration (Linux) job
# (.github/workflows/integration.yml) plus the MSRV job's nested Dylint
# cache contract (.github/workflows/ci.yml), so an attested head may skip
# them (local-gate.toml [gate.trust], ci-attestations.yml). Keep the two in
# step: a command added there and not here is a command the gate never ran.
set -euo pipefail

cd "$(dirname "$0")/../../.."

# zackees/ci.yml#196 (GATE-009): prove this container sees the worktree the
# gate is attesting. The gate wrote a fresh nonce to .gate-nonce and fails
# the lane unless this line echoes it back.
echo "gate-nonce: $(cat .gate-nonce 2>/dev/null || echo missing)"

# Leave no soldr broker or daemon running in the warm container once the
# lane ends; a later run starts its own.
trap 'soldr daemon stop >/dev/null 2>&1 || true; soldr broker stop >/dev/null 2>&1 || true' EXIT

export CARGO_TARGET_DIR=/target
export CARGO_TERM_COLOR=always
# integration.yml / ci.yml workflow env.
export RUSTFLAGS="-D warnings"
FEATURES="zccache/zccache-bin,zccache/daemon-bin,zccache/download-bin,zccache/download-daemon-bin,zccache/fingerprint-bin,zccache/stamp-bin,zccache/ci-bin,zccache/crash-tools,zccache/tokio-console,zccache/test-support,zccache/heap-profile"

step() { echo "::: $*"; }

# integration.yml "Build integration test binaries".
step "build integration test binaries"
soldr cargo test --workspace --features "$FEATURES" --no-fail-fast --no-run
soldr cargo build -p zccache --features ci-bin --bin zccache-ci

# The Actions replay installs clang 21 for these focused regressions.
step "strict PCH regressions"
soldr cargo nextest run --workspace --profile ci --features "$FEATURES" --no-fail-fast -E 'test(/daemon_pch_strict_replay_test|pch_inputs::|pch_provenance::/)'

# integration.yml "Test (full workspace)": nextest, then the doctests.
step "test (full workspace, nextest)"
soldr cargo nextest run --workspace --profile ci --features "$FEATURES" --no-fail-fast
step "doctests"
soldr cargo test --workspace --features "$FEATURES" --no-fail-fast --doc

# integration.yml "Nextest per-test termination proof (#1971)".
step "nextest per-test termination proof"
python3 ci/check_nextest_termination.py --features "$FEATURES"

# integration.yml "Wrapper daemon-unavailable contract (exit 125)".
step "wrapper daemon-unavailable contract"
soldr cargo test -p zccache --features "$FEATURES" --test integration -- cli_wrapper_failure_boundaries:: cli_daemon_start::stop_ --ignored --test-threads=1

# integration.yml "Strict artifact-layout validation".
step "strict artifact-layout validation"
ZCCACHE_DISABLE=1 soldr cargo test -p zccache-daemon-core --test legacy_path_validation -- --ignored --test-threads=1

# ci.yml msrv "Verify nested Dylint cache contract".
step "nested Dylint cache contract"
soldr cargo test -p zccache --test integration daemon_dylint_cache_test:: -- --ignored

# ci.yml msrv "Verify ignored Cargo cache regressions (#2002/#2117)".
step "ignored Cargo cache regressions"
soldr cargo test -p zccache --features zccache-bin --test integration -- false_green_check:: check_from_build:: cow_readonly_cargo:: native_archive:: out_dir_external_target:: uncached_passthrough_remap:: --ignored --test-threads=1

# #2202: ordinary regressions moved from Dylint into MSRV.
step "Rust argfile execution regressions"
native_compiler_dir="$(dirname "$(soldr rustup which rustc)")"
export PATH="${native_compiler_dir}:${PATH}"
test -x "${native_compiler_dir}/rustc"
soldr cargo test -p zccache --features test-support --test integration daemon_rustc_response_file_test:: -- --ignored --test-threads=1
step "Fetch-lock expiry regression"
soldr cargo test -p zccache-cli-core --features download-client --lib -- download_client::artifact::lock::

step "gate tests passed"

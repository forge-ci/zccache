#!/usr/bin/env bash
set -euo pipefail

export CARGO_TARGET_DIR=/target
log_dir="/target/fixture-smoke-logs"
mkdir -p "$log_dir"
export RUSTUP_TOOLCHAIN="$(sed -nE 's/^channel[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' rust-toolchain.toml | head -n1)"
fixture_dir="$(python3 ci/rust_test_fixture.py)"
export ZCCACHE_TEST_RUSTC="${fixture_dir}/rustc"
export ZCCACHE_TEST_CARGO="${fixture_dir}/cargo"

run_case() {
    local name="$1"
    local log="${log_dir}/${name}-${BASHPID}-$(date +%s%N).log"
    (set -o noclobber; : > "$log")
    local -a command=(soldr cargo)
    if [[ "$name" == rust_fixture_tests ]]; then
        command=(python3 ci/rust_test_fixture.py --exec-cargo "+${RUSTUP_TOOLCHAIN}")
    fi
    if "${command[@]}" test --quiet --locked -p zccache-daemon-core --features test-support --lib "$name" -- --nocapture > "$log" 2>&1; then
        if ! python3 - "$log" <<'PYTESTLOG'
import re
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text(encoding="utf-8", errors="replace")
if not re.search(r"test result: ok\.\s+[1-9][0-9]* passed", text) or re.search(r"\bSKIP\b", text):
    sys.exit(1)
PYTESTLOG
        then
            tail -c 5000 "$log"
            printf '\nFAIL %s (no executed test or fixture skip; log: %s)\n' "$name" "$log" >&2
            return 1
        fi
        printf 'PASS %s (log: %s)\n' "$name" "$log"
    else
        local status=$?
        tail -c 5000 "$log"
        printf '\nFAIL %s (exit %s; log: %s)\n' "$name" "$status" "$log" >&2
        return "$status"
    fi
}

run_case rust_fixture_tests
run_case concurrent_real_cache_hits_leave_embedded_control_plane_responsive
run_case a_hit_is_delivered_by_the_resolved_mode
run_case read_cargo_env_never_shares_an_artifact_and_unread_env_always_does
run_case a_sibling_worktree_never_receives_a_crate_embedding_the_first_manifest_dir

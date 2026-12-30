#!/usr/bin/env bash
set -euo pipefail
export SOLDR_CACHE_LIFECYCLE=command
export SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS=30
SOLDR_CACHE_DIR="$(mktemp -d)"
export SOLDR_CACHE_DIR
export ZCCACHE_CACHE_DIR="$SOLDR_CACHE_DIR/cache/zccache"
export SOLDR_RUSTC_WRAPPER=/target/debug/zccache
tmp="$(mktemp -d)"
mkdir "$tmp/hello"
cat > "$tmp/hello/Cargo.toml" <<'EOF'
[package]
name = "hello"
version = "0.1.0"
edition = "2021"
[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
EOF
mkdir "$tmp/hello/src"
printf 'use serde::Serialize;\n#[derive(Serialize)] struct Hello { value: u8 }\nfn main() { println!("{}", serde_json::to_string(&Hello { value: 1 }).unwrap()); }\n' > "$tmp/hello/src/main.rs"
cp rust-toolchain.toml "$tmp/hello/"
cd "$tmp/hello"
soldr --trust-inherited-soldr-env cargo build -vv 2>&1 | tee build.log
# Require a compile from the wrapper under test, not just a cache directory.
find "$ZCCACHE_CACHE_DIR" -name compile_journal.jsonl -size +0c | grep -q .
/target/debug/zccache stop >/dev/null 2>&1 || true

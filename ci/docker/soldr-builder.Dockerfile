# syntax=docker/dockerfile:1.7
#
# Persistent build environment for soldr-cli (static, host-native Linux musl).
#
# This image is NOT a one-shot builder — it carries the rust toolchain + musl
# headers + git, but the actual source mount and target/ cache come from
# host-side volumes at run time. That makes source-only changes a cargo
# recompile (seconds) instead of a Docker layer-cache miss (minutes).
#
# The orchestrator (ci/perf_local.py) runs this image like:
#
#   docker run --rm \
#     -v <repo>/.perf-local/soldr-src:/src:ro \
#     -v <repo>/.perf-local/target/soldr:/target \
#     -v <repo>/.perf-local/binaries/soldr:/out \
#     zccache-perf-soldr-builder
#
# Why musl: the resulting binary is static, so it runs on the (glibc) runner
# image without any libc compatibility worry.

FROM rust:1.95.0-alpine@sha256:606fd313a0f49743ee2a7bd49a0914bab7deedb12791f3a846a34a4711db7ed2

# musl-dev: musl libc headers (the `+crt-static` target needs them).
# git: cargo's git-dep resolution + Cargo.lock fetch.
# ca-certificates: HTTPS to crates.io.
RUN apk add --no-cache musl-dev git ca-certificates curl zstd clang lld cmake ninja make

# Bootstrap from the immutable official musl archive; the source build below
# is intentionally a separate output from this verified intermediate binary.
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl; digest=4e37eb83c1541867de4ed199ec3d4c19055e29e87c84a27b98deeb4972f91567 ;; \
      arm64) target=aarch64-unknown-linux-musl; digest=bd2b4d33fa8e285b229317bdc401b54b495376ae566ae4089615d5d7b6ad8319 ;; \
      *) echo "unsupported bootstrap architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && curl -fsSL -o /opt/soldr-bootstrap.tar.zst "https://github.com/forge-ci/soldr/releases/download/v0.9.41/soldr-v0.9.41-${target}.tar.zst" \
 && echo "${digest}  /opt/soldr-bootstrap.tar.zst" | sha256sum -c - \
 && zstd -dc /opt/soldr-bootstrap.tar.zst | tar -xf - -C /usr/local/bin

# Add the musl target once at image-build time so per-run cargo invocations
# don't pay the download cost.
RUN case "$TARGETARCH" in amd64) target=x86_64-unknown-linux-musl ;; arm64) target=aarch64-unknown-linux-musl ;; *) exit 1 ;; esac \
 && SOLDR_BROKER_AUTOSPAWN=0 soldr rustup target add "$target"

# The orchestrator mounts a persistent /target so cargo incremental wins
# across runs. CARGO_TARGET_DIR redirects all build output there without
# requiring `cargo build --target-dir=...` plumbing.
ENV CARGO_TARGET_DIR=/target

# Same trick for cargo's registry / git checkouts — keep them in a volume
# so a fresh container reuses last run's downloaded crates.
ENV CARGO_HOME=/cargo-home

WORKDIR /src

# Entrypoint: build soldr-cli for musl, then publish the static binary
# to /out/soldr where the runner image can volume-mount it.
#
# Exit non-zero if /src is not bind-mounted (the image is useless without
# a source mount, so the failure mode should be loud).
COPY <<'EOF' /usr/local/bin/build.sh
#!/bin/sh
set -eu
# Bosn supplies a command to keep the managed container alive. Only run the
# image's default build when the caller did not supply a command.
if [ "$#" -gt 0 ]; then
    exec "$@"
fi
if [ ! -f /src/Cargo.toml ]; then
    echo "ERROR: /src is not bind-mounted (no Cargo.toml found)" >&2
    echo "       Mount soldr source as: -v <soldr-checkout>:/src:ro" >&2
    exit 2
fi
mkdir -p /out
case "$(uname -m)" in
    x86_64) target=x86_64-unknown-linux-musl ;;
    aarch64) target=aarch64-unknown-linux-musl ;;
    *) echo "unsupported build architecture" >&2; exit 1 ;;
esac
SOLDR_RUSTC_WRAPPER=none soldr cargo build --release --target "$target" -p soldr-cli
cp "${CARGO_TARGET_DIR}/${target}/release/soldr" /out/soldr
echo "wrote /out/soldr  ($(stat -c %s /out/soldr) bytes)"
EOF
RUN chmod +x /usr/local/bin/build.sh

ENTRYPOINT ["/usr/local/bin/build.sh"]

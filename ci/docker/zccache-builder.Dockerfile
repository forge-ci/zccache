# syntax=docker/dockerfile:1.7
#
# Persistent build environment for the shipped zccache pair
# (zccache, zccache-fp) targeting glibc x86_64.
#
# Same shape as soldr-builder.Dockerfile (volume-mounted source +
# persistent target/) but on bookworm-slim because:
#   1. We want a glibc binary so the runner image (also bookworm) has
#      no dynamic-link surprises when soldr invokes zccache's self-deployed daemon.
#   2. bookworm is the same OS family as the catthehacker/ubuntu act-24.04
#      image, so binary behaviour matches the local performance runner
#      as closely as we can without literally booting the same image.
#
# Run via ci/perf_local.py:
#
#   docker run --rm \
#     -v <repo>:/src:ro \
#     -v <repo>/.perf-local/target/zccache:/target \
#     -v <repo>/.perf-local/binaries/zccache:/out \
#     zccache-perf-zccache-builder

FROM rust:1.95.0-slim-bookworm@sha256:d7482085ff5b415f84dba5647ae71606650bdef00db7aeb69f4b3d170c3e4082

# Build deps for any cc-rs / pkg-config / C-FFI crates that show up in
# zccache's transitive graph. Notable consumers:
#   - libssl-dev: openssl-sys
#   - pkg-config: every -sys crate that uses it for system-lib discovery
#   - build-essential: cc-rs link step for mimalloc and other -sys crates
# (autoconf was here for tikv-jemalloc-sys' autogen.sh; dropped now that
# mimalloc — pure C, no autotools — is the sole allocator.)
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
        libssl-dev \
        ca-certificates \
        curl \
        git \
        python3 \
        zstd

# Pin the official bootstrap archive before executing Rust tools.
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu; digest=a8cee120efe4a4e102c9d08240847734e30cacfd23128c50942ab848c1191591 ;; \
      arm64) target=aarch64-unknown-linux-gnu; digest=8bf26e271a08ac0e0cf2b7a16339e26ac6ba8dd78b0bf872ae9cab15cc2a6520 ;; \
      *) echo "unsupported bootstrap architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && curl -fsSL -o /opt/soldr-bootstrap.tar.zst "https://github.com/forge-ci/soldr/releases/download/v0.9.41/soldr-v0.9.41-${target}.tar.zst" \
 && echo "${digest}  /opt/soldr-bootstrap.tar.zst" | sha256sum -c - \
 && zstd -dc /opt/soldr-bootstrap.tar.zst | tar -xf - -C /usr/local/bin

ENV CARGO_TARGET_DIR=/target
ENV CARGO_HOME=/cargo-home

WORKDIR /src

# Build the two binaries the perf-cluster's bench job stages.
# `--bin zccache --bin zccache-fp` matches the
# `cargo build` invocation in .github/workflows/perf-rust-cluster.yml
# (step "Build zccache trio (release)") so what we measure locally is
# byte-for-byte equivalent to what the cluster would have measured.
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
    echo "       Mount the zccache repo as: -v <zccache-repo>:/src:ro" >&2
    exit 2
fi
mkdir -p /out
SOLDR_RUSTC_WRAPPER=none soldr cargo build --release \
    --features zccache-bin,fingerprint-bin \
    --bin zccache \
    --bin zccache-fp
for bin in zccache zccache-fp; do
    cp "${CARGO_TARGET_DIR}/release/${bin}" "/out/${bin}"
    chmod +x "/out/${bin}"
done
echo "wrote /out/{zccache,zccache-fp}:"
ls -l /out/
EOF
RUN chmod +x /usr/local/bin/build.sh

ENTRYPOINT ["/usr/local/bin/build.sh"]

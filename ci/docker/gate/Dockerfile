# syntax=docker/dockerfile:1.7

# Isolated Linux environment for the local gate's `tests` lane
# (zackees/ci.yml#168 GATE-005, #196 GATE-009). zccache's test suite starts
# zccache daemons and touches zccache state roots, so it never runs on a
# developer host; `bosn run --task gate-test` runs it here instead. The
# package set mirrors what the hosted ubuntu-24.04 Integration runner gives
# the suite (clang, a C/C++ toolchain, CMake/Ninja, Python 3).
FROM ghcr.io/astral-sh/uv:0.12.3@sha256:2d890623d310b57771ce840f0da5eed5fc6d657da05ffaa45d82797b53fa3abc AS uv
FROM ubuntu:24.04@sha256:a853f94d226358a79c740cfc7bce0c289748f3fe3488d921d038ccd752c61b60

# ZCCACHE_TEST_ISOLATED is the marker ci/nextest_isolation_guard.sh accepts
# in place of CI=true. Only isolated environments set it.
ENV ZCCACHE_TEST_ISOLATED=1
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        clang \
        cmake \
        curl \
        git \
        libssl-dev \
        ninja-build \
        nodejs \
        pkg-config \
        python3 \
        zstd \
 && rm -rf /var/lib/apt/lists/*

COPY --from=uv /uv /usr/local/bin/uv

# soldr's sh wrappers lose CARGO_BIN_EXE_<hyphenated-name> under dash
# (forge-ci/soldr#5287, #5290). Remove this once a release fixes both.
RUN ln -sf bash /bin/sh

# Run as an unprivileged user, like the hosted runner's `runner`. As root,
# read-only cache files stay writable (root bypasses permission checks), and
# the strict artifact-layout validation's warm link misses: tests that pin
# read-only materialization semantics only hold for a non-root user.
RUN useradd --create-home --uid 1001 gate \
 && mkdir -p /target /home/gate/.soldr \
 && chown gate:gate /target /home/gate/.soldr
USER gate
ENV HOME=/home/gate \
    PATH=/home/gate/.local/bin:${PATH}

# Install the latest soldr release, as setup-soldr does in CI. Never pin it
# here: 0.9.52 stayed pinned until it could not parse Cargo.toml (#2487).
# Installed as `gate` because soldr creates its `soldr-daemon` alias beside
# its own binary and fails if that directory is read-only.
RUN uv tool install --no-python-downloads --no-build soldr \
 && soldr --version

WORKDIR /work

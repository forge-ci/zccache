#!/usr/bin/env bash
# Seed versioned profile volumes without overwriting existing data. Both callers
# share this lock and publish a marker only after both staged homes are ready.

seed_soldr_home() {
    local seed_root="${ZCCACHE_PROFILE_SEED_ROOT:-/opt/soldr-seed}"
    local cargo_root="${ZCCACHE_PROFILE_CARGO_ROOT:-/zccache-profile/cargo}"
    local rustup_root="${ZCCACHE_PROFILE_RUSTUP_ROOT:-/zccache-profile/rustup}"
    local version="${SOLDR_VERSION:?}" rust_version="${RUST_VERSION:?}"
    if [[ ! "$version" =~ ^[A-Za-z0-9._-]+$ || ! "$rust_version" =~ ^[A-Za-z0-9._-]+$ ]]; then
        echo "ERROR: invalid profile toolchain version" >&2
        return 1
    fi
    if [[ ! -f "$seed_root/.standalone-toolchain-${version}-${rust_version}" ]]; then
        echo "ERROR: cached soldr toolchain seed is incomplete" >&2
        return 1
    fi
    mkdir -p "$cargo_root" "$rustup_root"
    if [[ -L "$cargo_root" || -L "$rustup_root" ]]; then
        echo "ERROR: profile volume roots must not be symlinks" >&2
        return 1
    fi
    local marker="$cargo_root/.seed-${version}-${rust_version}.marker"
    if [[ -L "$cargo_root/.seed.lock" ]]; then
        echo "ERROR: profile seed lock must not be a symlink" >&2
        return 1
    fi
    local seed_fd
    exec {seed_fd}>>"$cargo_root/.seed.lock"
    if ! flock -w 120 "$seed_fd"; then
        echo "ERROR: timed out waiting for profile seed lock" >&2
        exec {seed_fd}>&-
        return 1
    fi
    local recorded_version recorded_rust id extra
    if [[ -e "$marker" || -L "$marker" ]]; then
        if [[ -L "$marker" || ! -f "$marker" ]] || ! read -r recorded_version recorded_rust id extra < "$marker" ||
            [[ "$recorded_version" != "$version" || "$recorded_rust" != "$rust_version" || -n "${extra:-}" || ! "$id" =~ ^[0-9]+-[0-9]+-[0-9]+$ ]]; then
            echo "ERROR: invalid profile seed marker; existing data retained" >&2
            flock -u "$seed_fd"
            exec {seed_fd}>&-
            return 1
        fi
    else
        id="$(date +%s%N)-$$-${RANDOM}"
        mkdir -p "$cargo_root/seeds" "$rustup_root/seeds"
        if [[ -L "$cargo_root/seeds" || -L "$rustup_root/seeds" ]] ||
            ! mkdir "$cargo_root/seeds/$id" "$rustup_root/seeds/$id" ||
            ! cp -a "$seed_root/.soldr/cargo/." "$cargo_root/seeds/$id/" ||
            ! cp -a "$seed_root/.soldr/rustup/." "$rustup_root/seeds/$id/"; then
            echo "ERROR: could not stage profile toolchain; existing data retained" >&2
            flock -u "$seed_fd"
            exec {seed_fd}>&-
            return 1
        fi
        if [[ ! -x "$cargo_root/seeds/$id/bin/cargo" || ! -x "$cargo_root/seeds/$id/bin/rustc" || ! -x "$rustup_root/seeds/$id/toolchains/${rust_version}-x86_64-unknown-linux-gnu/bin/rustc" ]]; then
            echo "ERROR: staged profile toolchain is incomplete; existing data retained" >&2
            flock -u "$seed_fd"
            exec {seed_fd}>&-
            return 1
        fi
        local pending="$cargo_root/.seed-pending-$id"
        if ! (set -o noclobber; printf '%s %s %s\n' "$version" "$rust_version" "$id" > "$pending") ||
            ! ln "$pending" "$marker"; then
            echo "ERROR: could not publish profile seed marker; existing data retained" >&2
            flock -u "$seed_fd"
            exec {seed_fd}>&-
            return 1
        fi
    fi
    if [[ -L "$cargo_root/seeds/$id" || -L "$rustup_root/seeds/$id" || ! -x "$cargo_root/seeds/$id/bin/cargo" || ! -x "$cargo_root/seeds/$id/bin/rustc" || ! -x "$rustup_root/seeds/$id/toolchains/${rust_version}-x86_64-unknown-linux-gnu/bin/rustc" ]]; then
        echo "ERROR: invalid or incomplete published profile seed; existing data retained" >&2
        flock -u "$seed_fd"
        exec {seed_fd}>&-
        return 1
    fi
    export CARGO_HOME="$cargo_root/seeds/$id"
    export RUSTUP_HOME="$rustup_root/seeds/$id"
    export PATH="${CARGO_HOME}/bin:${PATH}"
    flock -u "$seed_fd"
    exec {seed_fd}>&-
}

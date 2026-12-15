// Build scripts are allowed to panic on setup failure: cargo surfaces
// the panic message and fails the build cleanly. Per-site `#[expect]`
// would add noise for no gain — every expect() in this file encodes a
// real build-time invariant (TARGET set by cargo).
#![allow(clippy::expect_used)]

// Share the std-only registry without building the runtime on the host.
#[allow(dead_code)]
#[path = "../zccache-core/src/config/env_key.rs"]
mod env_key;

fn main() {
    println!("cargo:rerun-if-changed=../zccache-core/src/config/env_key.rs");
    println!("cargo:rerun-if-changed=build.rs");

    // Expose the build's target triple at runtime so `zccache symbols install`
    // can construct the matching GitHub Release asset URL without asking the
    // user to type it. `TARGET` is set by cargo for build scripts.
    let target = env_key::EnvKey::Target
        .var()
        .expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=ZCCACHE_BUILD_TARGET={target}");
}

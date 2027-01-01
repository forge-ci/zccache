// Build scripts are allowed to panic on setup failure: cargo surfaces
// the panic message and fails the build cleanly. Each expect() below
// encodes a build-time invariant.
#![allow(clippy::expect_used)]

use zccache_core::path::NormalizedPath;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=proto/zccache_v1.proto");

    let protoc = NormalizedPath::from_call(protoc_bin_vendored::protoc_bin_path)
        .expect("vendored protoc is available for zccache wire protobufs");

    prost_build::Config::new()
        .protoc_executable(protoc.as_path())
        .compile_protos(&["proto/zccache_v1.proto"], &["proto"])
        .expect("zccache wire protobufs compile");
}

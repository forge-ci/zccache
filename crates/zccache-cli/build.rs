// Share the std-only registry without building the runtime on the host.
#[allow(dead_code)]
#[path = "../zccache-core/src/config/env_key.rs"]
mod env_key;

fn main() {
    println!("cargo:rerun-if-changed=../zccache-core/src/config/env_key.rs");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_PYTHON");

    if env_key::EnvKey::CargoFeaturePython.get_os().is_some() {
        pyo3_build_config::add_extension_module_link_args();
    }
}

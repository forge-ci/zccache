#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

/// The real toolchain `rustc` behind whatever `rustc` the test host runs.
fn toolchain_rustc() -> NormalizedPath {
    let rustc = crate::test_support::find_rustc().expect("real rustc required");
    let output = crate::core::small_tool::output_for_recorded(
        "rustc",
        super::super::super::compiler_spawn::compiler_identity_probe_spawn(
            rustc.as_path(),
            "--print=sysroot",
        ),
        PROBE_WAIT,
    )
    .unwrap();
    let sysroot = String::from_utf8(output.stdout).unwrap();
    NormalizedPath::new(Path::new(sysroot.trim()).join("bin").join("rustc"))
}

#[cfg(unix)]
fn executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// A rustup stand-in installed as both `rustup` and `rustc` (identical bytes,
/// like rustup's hard-linked proxies). Under `RUSTUP_TOOLCHAIN=wanted` it
/// runs the real toolchain. Otherwise it behaves like a real host whose
/// default toolchain differs from the build's: a 1.95 default reading
/// 1.98 metadata printed this exact line and exited 0 (zccache#2294).
#[cfg(unix)]
fn fake_proxy(root: &Path, real: &NormalizedPath) -> NormalizedPath {
    let bin = root.join("cargo-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$RUSTUP_TOOLCHAIN\" = wanted ]; then exec '{}' \"$@\"; fi\n\
         echo 'rustc version mismatch. expected rustc 1.95.0, found rustc 1.98.1'\nexit 0\n",
        real.display()
    );
    for name in ["rustup", "rustc"] {
        executable(&bin.join(name), &script);
    }
    NormalizedPath::new(bin.join("rustc"))
}

fn env(toolchain: &str) -> Vec<(String, String)> {
    vec![("RUSTUP_TOOLCHAIN".into(), toolchain.into())]
}

#[cfg(unix)]
#[test]
fn proxy_resolves_to_the_requested_toolchain_and_metadata_parses() {
    let fixture = tempfile::tempdir().unwrap();
    let real = toolchain_rustc();
    let proxy = fake_proxy(fixture.path(), &real);

    let resolved = resolve(proxy.clone(), fixture.path(), &env("wanted"));
    assert_eq!(resolved, real, "the request's toolchain, not the proxy");

    // A real rustc-produced rlib, inspected through the resolved identity
    // path the way `complete_context` does. Through the proxy itself the
    // probe sees the daemon's default toolchain and refuses.
    let source = fixture.path().join("lib.rs");
    std::fs::write(&source, "pub fn f() {}\n").unwrap();
    let output = crate::core::small_tool::output_for_recorded(
        "rustc",
        super::super::super::compiler_spawn::compiler_identity_probe_spawn(
            real.as_path(),
            "--crate-type=rlib",
        )
        .args(["--crate-name=probe2294", "--emit=metadata", "-o"])
        .arg(fixture.path().join("libprobe2294.rmeta"))
        .arg(&source),
        PROBE_WAIT,
    )
    .unwrap();
    assert_eq!(output.exit.raw_code(), 0);
    let library = NormalizedPath::new(fixture.path().join("libprobe2294.rmeta"));
    let files = crate::fscache::MetadataCache::new();
    let inspect = |compiler: &NormalizedPath, salt: &[u8]| {
        super::super::library_metadata::inspect(
            compiler,
            crate::hash::hash_bytes(salt),
            &library,
            &files,
            fixture.path(),
        )
        .map(|metadata| metadata.stem.clone())
    };
    assert_eq!(
        inspect(&proxy, b"2294 daemon default"),
        Err("unrecognized rustc library metadata"),
        "the pre-fix probe path: proxy under the daemon's environment"
    );
    assert_eq!(inspect(&resolved, b"2294 resolved").unwrap(), "probe2294");
}

#[cfg(unix)]
#[test]
fn unresolvable_or_non_proxy_compilers_keep_their_path() {
    let fixture = tempfile::tempdir().unwrap();
    let real = toolchain_rustc();
    let proxy = fake_proxy(fixture.path(), &real);
    // The wrong toolchain prints no sysroot: keep the original path.
    assert_eq!(resolve(proxy.clone(), fixture.path(), &env("other")), proxy);

    // A `rustc` wrapper that is not rustup is never swapped for the sysroot
    // binary: it may add flags of its own.
    let wrapper_dir = fixture.path().join("wrapper");
    std::fs::create_dir_all(&wrapper_dir).unwrap();
    executable(
        &wrapper_dir.join("rustc"),
        &format!("#!/bin/sh\nexec '{}' \"$@\"\n", real.display()),
    );
    executable(&wrapper_dir.join("rustup"), "#!/bin/sh\nexit 1\n");
    let wrapper = NormalizedPath::new(wrapper_dir.join("rustc"));
    assert_eq!(
        resolve(wrapper.clone(), fixture.path(), &env("wanted")),
        wrapper
    );

    // The real toolchain binary is left as is.
    assert_eq!(resolve(real.clone(), fixture.path(), &env("wanted")), real);
}

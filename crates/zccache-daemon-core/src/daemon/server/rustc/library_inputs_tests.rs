#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

const ROOT: &str = "Crate info:\nname umbrella-123\nhash 123 stable_crate_id StableCrateId(7)\nproc_macro false\ntriple x86_64-unknown-linux-gnu\n=External Dependencies=\n1 choice-456 hash abc host_hash None kind Explicit public\n\n";

#[test]
fn perf_large_extern_inventory_avoids_per_library_rustc_probes() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let dir: NormalizedPath = fixture.path().join("deps").into();
    std::fs::create_dir(&dir).unwrap();
    let mut externs = Vec::new();
    for index in 0..50 {
        let path = dir.join(format!("libunit_{index}.rlib"));
        // Own-byte archives deliberately have no compiler metadata. The cold
        // inventory must not launch -Zls. The compiler validates on a miss.
        std::fs::write(&path, format!("!<arch>\n{index}")).unwrap();
        externs.push(ExternCrate {
            name: format!("unit_{index}"),
            path,
        });
    }
    let before = library_metadata::probe_count();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"2174 cold inventory spawn count");
    let resolved = inputs(
        &externs,
        std::slice::from_ref(&dir),
        &compiler,
        compiler_hash,
        &files,
        ProbeContext::for_dir(fixture.path()),
    )
    .unwrap();
    for external in &externs {
        assert!(resolved.iter().any(|input| input.path == external.path));
    }
    assert_eq!(
        library_metadata::probe_count(),
        before + 1,
        "cold links need only the default target-directory probe, independent of extern count"
    );
    std::fs::write(&externs[0].path, b"!<thin>\n0").unwrap();
    assert!(
        inputs(
            &externs,
            &[dir],
            &compiler,
            compiler_hash,
            &files,
            ProbeContext::for_dir(fixture.path()),
        )
        .is_err(),
        "a changed digest must not reuse the regular-archive verdict"
    );
}

#[test]
fn metadata_preserves_exact_crate_identities_and_fails_closed() {
    let metadata = library_metadata::parse(ROOT).unwrap();
    assert_eq!(metadata.stem, "umbrella-123");
    assert_eq!(metadata.hash, 0x123);
    assert_eq!(metadata.dependencies[0].stem, "choice-456");
    assert_eq!(metadata.dependencies[0].hash, 0xabc);
    for bad in [
        ROOT.replace("host_hash None", "host_hash Some(123)"),
        ROOT.replace("1 choice", "2 choice"),
        ROOT.replace("choice-456", "../choice"),
        ROOT.replace("=External Dependencies=", "unknown"),
    ] {
        assert!(library_metadata::parse(&bad).is_err());
    }
    assert!(library_metadata::parse("unknown -Zls kind").is_err());
    assert!(
        library_metadata::parse(ROOT.trim_end()).is_err(),
        "truncated lists must not be admitted"
    );
}

#[test]
fn named_candidates_include_metadata_and_codegen_but_not_unrelated_files() {
    let fixture = tempfile::tempdir().unwrap();
    let one: NormalizedPath = fixture.path().join("one").into();
    let two: NormalizedPath = fixture.path().join("two").into();
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    for name in ["libchoice.rlib", "libchoice.rmeta", "libunrelated.rlib"] {
        std::fs::write(one.join(name), b"fixture").unwrap();
    }
    assert_eq!(
        candidates("choice", &[(one.clone(), None)]).unwrap().len(),
        2
    );
    #[cfg(target_os = "linux")]
    {
        let inventory = Some(indexed_names(&one).unwrap());
        assert_eq!(
            candidates("choice", &[(one.clone(), inventory)]).unwrap(),
            candidates("choice", &[(one.clone(), None)]).unwrap()
        );
    }
    assert!(candidates("missing", &[(one.clone(), None)]).is_err());
    std::fs::write(two.join("libchoice.rlib"), b"other").unwrap();
    assert!(candidates("choice", &[(one, None), (two, None)]).is_err());
}

#[test]
#[cfg(target_os = "linux")]
fn rejects_inventory_after_an_exact_candidate_is_published() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    let search = [(root.clone(), indexed_names(&root))];
    assert!(search[0].1.is_some());
    verify_directory_inventories(&search).unwrap();
    std::fs::write(root.join("libchoice-exact.rmeta"), b"published").unwrap();
    assert_eq!(
        verify_directory_inventories(&search),
        Err("Rust search directory changed after inventory")
    );
}

#[test]
#[cfg(target_os = "linux")]
fn perf_indexed_candidates_stat_only_present_library_names() {
    const DIRS: usize = 24;
    const LIBRARIES: usize = 32;

    let fixture = tempfile::tempdir().unwrap();
    let directories = (0..DIRS)
        .map(|index| {
            let directory = fixture.path().join(format!("dependency-{index}"));
            std::fs::create_dir(&directory).unwrap();
            NormalizedPath::from(directory)
        })
        .collect::<Vec<_>>();
    let library_dir = directories.last().unwrap();
    for index in 0..LIBRARIES {
        std::fs::write(
            library_dir.join(format!("libchoice-{index}.rmeta")),
            b"fixture",
        )
        .unwrap();
    }

    let start = std::time::Instant::now();
    let search = directories
        .into_iter()
        .map(|path| {
            let inventory = indexed_names(&path).unwrap();
            (path, Some(inventory))
        })
        .collect::<Vec<_>>();
    CANDIDATE_PROBES.with(|probes| probes.set(0));
    for index in 0..LIBRARIES {
        assert_eq!(
            candidates(&format!("choice-{index}"), &search)
                .unwrap()
                .len(),
            1
        );
    }
    assert_eq!(CANDIDATE_PROBES.with(std::cell::Cell::get), LIBRARIES);
    assert!(
        start.elapsed() < std::time::Duration::from_millis(100),
        "indexing and candidate lookup took {:?}",
        start.elapsed()
    );
}

#[test]
fn perf_library_metadata_warm_lookup_reuses_probes_and_shared_closure() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("probe.rs");
    let library: NormalizedPath = fixture.path().join("libprobe-before.rmeta").into();
    std::fs::write(&source, "pub fn value() -> u32 { 17 }").unwrap();
    let mut command = std::process::Command::new(compiler.as_path());
    command
        .args([
            "--crate-type=rlib",
            "--crate-name=probe",
            "--emit=metadata",
            "-Cextra-filename=-before",
        ])
        .arg(&source)
        .arg("--out-dir")
        .arg(fixture.path());
    let output = zccache_test_support::test_child::TestChild::spawn(command)
        .unwrap()
        .finish(std::time::Duration::from_secs(30))
        .unwrap();
    assert_eq!(output.code, Some(0), "{}", output.stderr_text());
    kernal_api::platform::fs::set_file_mtime(
        library.as_path(),
        kernal_api::platform::fs::FileTime::from_unix_time(1_600_000_000, 0),
    )
    .unwrap();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"1930 real metadata warm lookup");
    let before = library_metadata::probe_count();
    let probe = ProbeContext::for_dir(fixture.path());
    let first =
        library_metadata::inspect(&compiler, compiler_hash, &library, &files, probe).unwrap();
    let directory =
        library_metadata::target_directory(&compiler, compiler_hash, Some(&first.triple), probe)
            .unwrap();
    for _ in 0..20 {
        let again =
            library_metadata::inspect(&compiler, compiler_hash, &library, &files, probe).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(
            library_metadata::target_directory(
                &compiler,
                compiler_hash,
                Some(&first.triple),
                probe
            )
            .unwrap(),
            directory
        );
    }
    assert_eq!(
        library_metadata::probe_count(),
        before + 2,
        "warm hits must reuse decoded metadata"
    );

    // #2174: the link fixture supplies 50 externs with the same std closure.
    // Memoizing metadata alone must not leave 50 repetitions of its resolution.
    let externs = (0..50)
        .map(|index| ExternCrate {
            name: format!("alias_{index}"),
            path: library.clone(),
        })
        .collect::<Vec<_>>();
    let mut best_ns = u128::MAX;
    for _ in 0..3 {
        let start = std::time::Instant::now();
        let resolved = inputs(
            &externs,
            &[],
            &compiler,
            compiler_hash,
            &files,
            ProbeContext::for_dir(fixture.path()),
        )
        .unwrap();
        best_ns = best_ns.min(start.elapsed().as_nanos());
        assert!(
            !resolved.is_empty(),
            "the real std closure must be verified"
        );
    }
    eprintln!("50-extern shared Rust closure best_ns={best_ns}");
    assert!(
        best_ns < std::time::Duration::from_millis(30).as_nanos(),
        "shared Rust library closure took {best_ns}ns; resolve it once per request"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn resolves_renamed_metadata_used_by_a_transitive_compiler_request() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let compile = |name: &str, source: &str, extra: &[String]| {
        let path = fixture.path().join(format!("{name}.rs"));
        std::fs::write(&path, source).unwrap();
        let mut command = std::process::Command::new(compiler.as_path());
        command
            .args([
                "--edition=2021",
                "--crate-type=rlib",
                "--emit=metadata,link",
                "--crate-name",
                name,
            ])
            .arg(path)
            .arg("--out-dir")
            .arg(fixture.path())
            .args(extra);
        let output = zccache_test_support::test_child::TestChild::spawn(command)
            .unwrap()
            .finish(std::time::Duration::from_secs(30))
            .unwrap();
        assert_eq!(output.code, Some(0), "{}", output.stderr_text());
    };
    let original: NormalizedPath = fixture.path().join("libprobe-before.rmeta").into();
    compile(
        "probe",
        "pub struct Value;",
        &["-Cextra-filename=-before".into()],
    );
    compile(
        "umbrella",
        "pub fn value() -> probe::Value { probe::Value }",
        &[
            "--extern".into(),
            format!("probe={}", original.as_path().display()),
        ],
    );

    let held = tempfile::tempdir().unwrap();
    let held_rlib = held.path().join("libprobe-before.rlib");
    std::fs::rename(fixture.path().join("libprobe-before.rlib"), &held_rlib).unwrap();
    let renamed: NormalizedPath = fixture.path().join("libprobe-after.rmeta").into();
    std::fs::rename(&original, &renamed).unwrap();
    compile(
        "probe",
        "pub struct Wrong;",
        &["-Cextra-filename=-other".into()],
    );
    compile(
        "consumer",
        "pub fn run() { let _value = umbrella::value(); }",
        &[
            "--extern".into(),
            format!(
                "umbrella={}",
                fixture.path().join("libumbrella.rmeta").display()
            ),
            "-L".into(),
            format!("dependency={}", fixture.path().display()),
        ],
    );
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"relocated crate metadata fixture");
    let probe = ProbeContext::for_dir(fixture.path());
    let first =
        library_metadata::inspect(&compiler, compiler_hash, &renamed, &files, probe).unwrap();
    assert_eq!(first.stem, "probe-before");
    let root: NormalizedPath = fixture.path().into();
    let lookup = |dependency: &Dependency| {
        let dirs = [(root.clone(), indexed_names(&root))];
        resolve(dependency, &dirs, &compiler, compiler_hash, &files, probe)
    };
    let mut identity = Dependency {
        stem: first.stem.clone(),
        hash: first.hash,
    };
    assert_eq!(lookup(&identity).unwrap(), vec![renamed.clone()]);
    identity.hash ^= 1;
    assert!(lookup(&identity).is_err());
    identity.hash ^= 1;
    std::fs::copy(&held_rlib, fixture.path().join("libprobe.rlib")).unwrap();
    assert_eq!(
        lookup(&identity),
        Err("ambiguous relocated Rust dependency search")
    );
}

/// zccache#2270: a sibling unit finishing into the shared `deps/` directory
/// must not invalidate a resolution that its new file cannot affect.
#[test]
#[cfg(target_os = "linux")]
fn unrelated_sibling_publication_keeps_resolution_cacheable() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libchoice-exact.rmeta"), b"dep").unwrap();
    let search = [(root.clone(), indexed_names(&root))];
    let selected = candidates("choice-exact", &search).unwrap();
    std::fs::write(root.join("libsibling-other.rmeta"), b"sibling").unwrap();
    assert!(verify_directory_inventories(&search).is_err());
    let lookups = [("x86_64-unknown-linux-gnu", "choice-exact", selected)];
    reverify_lookups(&search, lookups.iter()).unwrap();
}

/// A shared toolchain image built with fixed timestamps reports ctime 0. Its
/// listing must still rule names out, or one such directory (the sysroot)
/// makes every relocated dependency uncacheable.
#[test]
#[cfg(target_os = "linux")]
fn directory_without_change_time_is_indexed_and_compared_by_listing() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libchoice-exact.rmeta"), b"dep").unwrap();
    let mut stamp = MetadataCache::stat_file(&root.join(".")).unwrap();
    stamp.identity.change_ns = 0;
    let inventory = index_directory(&root, stamp.clone()).expect("indexed without a change time");
    assert!(inventory.is_current(&root, &stamp));
    // The stamp still matches, as it would without change times.
    std::fs::write(root.join("libchoice-other.rmeta"), b"published").unwrap();
    assert!(!inventory.is_current(&root, &stamp));
}

#[test]
#[cfg(target_os = "linux")]
fn preferred_name_published_after_relocation_is_still_refused() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libchoice-relocated.rmeta"), b"dep").unwrap();
    let search = [(root.clone(), indexed_names(&root))];
    let relocated = vec![root.join("libchoice-relocated.rmeta")];
    std::fs::write(root.join("libchoice-exact.rmeta"), b"preferred").unwrap();
    let lookups = [("x86_64-unknown-linux-gnu", "choice-exact", relocated)];
    assert_eq!(
        reverify_lookups(&search, lookups.iter()),
        Err("Rust search directory changed after inventory")
    );
}

#[test]
fn sysroot_extern_names_and_library_selection() {
    let args: Vec<String> = ["--extern", "proc_macro", "--extern=serde=/x/libserde.rlib"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(sysroot_extern_names(&args), vec!["proc_macro".to_owned()]);
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libproc_macro-abc.rlib"), b"!<arch>\n").unwrap();
    std::fs::write(root.join("libproc_macro2-def.rlib"), b"!<arch>\n").unwrap();
    assert_eq!(
        sysroot_library("proc_macro", &root).unwrap(),
        root.join("libproc_macro-abc.rlib")
    );
    assert!(sysroot_library("std", &root).is_err());
}

#[test]
#[cfg(unix)]
fn rustup_proxy_metadata_and_identity_probes_forward_client_toolchain_env() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let sysroot_dir = fixture.path().join("sysroot-lib");
    std::fs::create_dir_all(&sysroot_dir).unwrap();
    let lib_file = fixture.path().join("libdemo-0123456789abcdef.rmeta");
    std::fs::write(&lib_file, b"demo-rmeta").unwrap();

    // Fake rustup proxy: rejects probes unless RUSTUP_TOOLCHAIN=1.98.1-test is forwarded.
    let proxy = fixture.path().join("rustc");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$RUSTUP_TOOLCHAIN\" != \"1.98.1-test\" ]; then\n\
           echo 'rustc version mismatch. expected rustc 1.95.0, found rustc 1.98.1'\n\
           exit 0\n\
         fi\n\
         case \"$1\" in\n\
           -vV) echo 'rustc 1.98.1 (test)' ;;\n\
           -Zls=root)\n\
             echo 'Crate info:'\n\
             echo 'name demo-0123456789abcdef'\n\
             echo 'hash 0123456789abcdef0123456789abcdef'\n\
             echo 'triple x86_64-unknown-linux-gnu'\n\
             echo '=External Dependencies='\n\
             echo ''\n\
             ;;\n\
           --print=target-libdir) echo '{}' ;;\n\
           *) exit 1 ;;\n\
         esac\n",
        sysroot_dir.display()
    );
    std::fs::write(&proxy, script).unwrap();
    let mut perms = std::fs::metadata(&proxy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&proxy, perms).unwrap();

    let compiler: NormalizedPath = proxy.as_path().into();
    let library: NormalizedPath = lib_file.as_path().into();
    let files = MetadataCache::new();
    let hash_cache = crate::daemon::server::compiler_hash::CompilerHashCache::new();

    let env_198 = vec![("RUSTUP_TOOLCHAIN".to_string(), "1.98.1-test".to_string())];
    let env_other = vec![("RUSTUP_TOOLCHAIN".to_string(), "1.95.0-other".to_string())];
    let hash_198 = hash_cache
        .get_or_hash_rustc_identity_with_env(&proxy, &env_198)
        .expect("1.98 hash");
    let hash_other = hash_cache
        .get_or_hash_rustc_identity_with_env(&proxy, &env_other)
        .expect("other hash");
    assert_ne!(hash_198, hash_other);

    let probe_ok = ProbeContext {
        probe_dir: fixture.path(),
        cwd: fixture.path(),
        env: &env_198,
    };
    let meta = library_metadata::inspect(&compiler, hash_198, &library, &files, probe_ok).unwrap();
    assert_eq!(meta.stem, "demo-0123456789abcdef");
    let resolved_dir = library_metadata::target_directory(
        &compiler,
        hash_198,
        Some("x86_64-unknown-linux-gnu"),
        probe_ok,
    )
    .unwrap();
    assert_eq!(resolved_dir, NormalizedPath::new(&sysroot_dir));

    let probe_missing = ProbeContext::for_dir(fixture.path());
    assert_eq!(
        library_metadata::inspect(&compiler, hash_other, &library, &files, probe_missing)
            .unwrap_err(),
        "unrecognized rustc library metadata"
    );
}

/// Nightly Cargo passes `-Zembed-metadata=no`, so the rlib holds only a stub and
/// the unit names both files. Reusing the pair needs proof that they match.
///
/// The stub is built here around a real `.rmeta`'s crate hash, so this runs on
/// any compiler. The nightly's own stubs are covered by the `cache_rust`
/// fixtures.
#[test]
fn stub_rlib_is_inspected_through_its_own_full_metadata() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let compiler_hash = crate::hash::hash_bytes(b"stub rlib");
    let fixture = tempfile::tempdir().unwrap();
    let build = |dir: &str, source: &str| {
        let dir = fixture.path().join(dir);
        std::fs::create_dir(&dir).unwrap();
        let input = dir.join("value.rs");
        std::fs::write(&input, source).unwrap();
        let output = std::process::Command::new(&compiler)
            .args(["--crate-name=value", "--crate-type=lib", "--emit=metadata"])
            .args(["-Cmetadata=same", "-Cextra-filename=-same", "--out-dir"])
            .args([&dir, &input])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let extern_for = |extension: &str| ExternCrate {
            name: "value".into(),
            path: dir.join(format!("libvalue-same.{extension}")).into(),
        };
        [extern_for("rlib"), extern_for("rmeta")]
    };
    let ours = build("ours", "pub fn value() -> u32 { 17 }");
    let other = build("other", "pub fn value() -> u64 { 18 }");
    let hash = library_metadata::inspect(
        &compiler,
        compiler_hash,
        &ours[1].path,
        &MetadataCache::new(),
        ProbeContext::for_dir(fixture.path()),
    )
    .unwrap()
    .hash;

    // Metadata version 12: root position, no unhashed root, crate hash.
    let mut stub = b"rust\0\0\0\x0c".to_vec();
    stub.extend(86_u64.to_le_bytes());
    stub.extend(0_u64.to_le_bytes());
    stub.extend(hash.to_le_bytes());
    let mut rlib = format!(
        "!<arch>\n{:<16}{:<32}{:<10}`\n",
        "lib.rmeta/",
        "",
        stub.len()
    )
    .into_bytes();
    rlib.extend(stub);
    std::fs::write(&ours[0].path, rlib).unwrap();

    let resolve = |externs: &[ExternCrate]| {
        inputs(
            externs,
            &[],
            &compiler,
            compiler_hash,
            &MetadataCache::new(),
            ProbeContext::for_dir(fixture.path()),
        )
        .map(|_| ())
    };
    assert_eq!(resolve(&ours), Ok(()));
    assert_eq!(
        resolve(&ours[..1]),
        Err("metadata stub without its full metadata")
    );
    // Same file name and `-Cmetadata`, different code.
    std::fs::copy(&other[1].path, &ours[1].path).unwrap();
    assert_eq!(
        resolve(&ours),
        Err("metadata stub and full metadata differ")
    );
    std::fs::remove_file(&ours[1].path).unwrap();
    assert!(resolve(&ours).is_err());
}

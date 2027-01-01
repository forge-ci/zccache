//! Primary-output destination on a compile cache hit (#1648).
//!
//! The cache key deliberately excludes the `-o` path, so one artifact serves
//! every output name. A C/C++ hit must therefore write the primary payload to
//! the *current* request's `-o` destination. Only rustc may have observed a
//! physical name that differs from its declared primary path (#1522, e.g. an
//! extensionless Wasm plan that emitted `<crate>.wasm`).

use super::*;

struct Fixture {
    _server: crate::daemon::server::DaemonServer,
    state: Arc<SharedState>,
    sid: SessionId,
    dir: tempfile::TempDir,
    payload: Arc<Vec<u8>>,
}

/// Cache one single-output artifact under `key` whose recorded primary name
/// is `cached_name`, as a cold miss for `-o <cached_name>` would store it.
fn fixture(key: &str, cached_name: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let server = crate::daemon::server::tests::bind_isolated_server(dir.path());
    let state = Arc::clone(&server.state);
    let payload = Arc::new(b"cached primary output".to_vec());
    let cache_path = state.artifact_dir.join(format!("{key}_0"));
    let _ = crate::platform::fs::permissions::make_writable(&cache_path);
    std::fs::write(&cache_path, payload.as_slice()).unwrap();
    write_authoritative_blob_digest(&cache_path).unwrap();
    let sid = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: dir.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    });
    let meta = ArtifactIndex::new(
        vec![cached_name.to_string()],
        vec![payload.len() as u64],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        key.to_string(),
        CachedArtifact::from_file_payloads(meta, vec![cache_path]),
    );
    Fixture {
        _server: server,
        state,
        sid,
        dir,
        payload,
    }
}

fn materialize(
    fx: &Fixture,
    key: &str,
    output_path: &NormalizedPath,
    rustc_archive_hardlink_eligible: Option<bool>,
) {
    let source_path: NormalizedPath = fx.dir.path().join("source.cc").into();
    let secondary_output_dir: NormalizedPath = output_path
        .parent()
        .unwrap_or(fx.dir.path())
        .to_path_buf()
        .into();
    let response = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state: &fx.state,
        sid: &fx.sid,
        artifact_key_hex: key,
        verdict_keys: None,
        source_path: &source_path,
        output_path,
        secondary_output_dir,
        current_depfile_dest: None,
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: None,
        rustc_archive_hardlink_eligible,
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    })
    .expect("cache hit must materialize");
    assert!(matches!(
        response,
        Response::CompileResult {
            cached: true,
            exit_code: 0,
            ..
        }
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn cc_hit_writes_primary_output_to_the_requested_path_not_the_cached_name() {
    let fx = fixture("cc-rename-key", "a.o");
    let requested: NormalizedPath = fx.dir.path().join("b.o").into();

    materialize(&fx, "cc-rename-key", &requested, None);

    assert_eq!(
        std::fs::read(&requested).unwrap(),
        fx.payload.as_slice(),
        "a C/C++ hit must write the requested -o destination"
    );
    assert!(
        !fx.dir.path().join("a.o").exists(),
        "a C/C++ hit must not write the cold miss's output name"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn perf_rustc_out_dir_hit_materializes_b_depinfo_without_a_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = crate::daemon::server::tests::bind_isolated_server(dir.path());
    let state = server.state.as_ref();
    let output_path: NormalizedPath = dir.path().join("b/deps/liblibsqlite3_sys.rlib").into();
    let depfile_dest: NormalizedPath = dir.path().join("b/deps/libsqlite3_sys.d").into();
    let source_path: NormalizedPath = dir.path().join("b/src/lib.rs").into();
    let a_out = dir.path().join("a/target/build/libsqlite3-sys/out");
    let b_out = dir.path().join("b/target/build/libsqlite3-sys/out");
    let old_generated = a_out.join("bindgen.rs");
    let old_generated = crate::daemon::server::persist::quote_make_depfile_path(
        old_generated.to_string_lossy().as_bytes(),
    );
    let dep_payload = format!(
        "{}: {}\n# env-dep:OUT_DIR={}\n",
        depfile_dest.display(),
        String::from_utf8_lossy(&old_generated),
        crate::daemon::server::persist::escape_rustc_env_dep_value(&a_out.to_string_lossy()),
    );
    let archive = state.artifact_dir.join("out-dir-key_0");
    let depfile = state.artifact_dir.join("out-dir-key_1");
    std::fs::write(&archive, b"cached archive").expect("archive");
    std::fs::write(&depfile, dep_payload.as_bytes()).expect("depfile");
    write_authoritative_blob_digest(&archive).expect("archive digest");
    write_authoritative_blob_digest(&depfile).expect("depfile digest");
    let meta = ArtifactIndex::new(
        vec![
            "liblibsqlite3_sys.rlib".to_string(),
            "libsqlite3_sys.d".to_string(),
        ],
        vec![14, dep_payload.len() as u64],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        "out-dir-key".to_string(),
        CachedArtifact::from_file_payloads(meta, vec![archive, depfile.clone()]),
    );
    let sid = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: dir.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    });
    let result = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "out-dir-key",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &output_path,
        secondary_output_dir: output_path.parent().expect("output parent").into(),
        current_depfile_dest: Some(depfile_dest.clone()),
        current_rustc_dep_info: Some(CertifiedRustcDepInfo {
            out_dir: Some(CertifiedOutDir {
                path: b_out.to_string_lossy().into_owned(),
                generated_name: Some("bindgen.rs"),
            }),
            ..CertifiedRustcDepInfo::default()
        }),
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(vec![
            ExpectedRustcOutput::required(output_path.clone()),
            ExpectedRustcOutput::required(depfile_dest.clone()),
        ]),
        rustc_archive_hardlink_eligible: Some(true),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(matches!(
        result,
        Ok(Response::CompileResult { cached: true, .. })
    ));
    let rebased = std::fs::read_to_string(&depfile_dest).expect("B dep-info");
    let new_generated = b_out.join("bindgen.rs");
    let new_generated = crate::daemon::server::persist::quote_make_depfile_path(
        new_generated.to_string_lossy().as_bytes(),
    );
    assert!(rebased.contains(&String::from_utf8_lossy(&new_generated).into_owned()));
    assert!(rebased.contains(&format!(
        "# env-dep:OUT_DIR={}",
        crate::daemon::server::persist::escape_rustc_env_dep_value(&b_out.to_string_lossy())
    )));
    assert!(!rebased.contains(&a_out.to_string_lossy().into_owned()));
    assert_eq!(
        std::fs::read(&depfile).expect("cached dep-info"),
        dep_payload.as_bytes()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cc_hit_with_extensionless_request_keeps_the_exact_requested_name() {
    let fx = fixture("cc-ext-key", "prog.o");
    let requested: NormalizedPath = fx.dir.path().join("prog").into();

    materialize(&fx, "cc-ext-key", &requested, None);

    assert_eq!(std::fs::read(&requested).unwrap(), fx.payload.as_slice());
    assert!(!fx.dir.path().join("prog.o").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn rustc_hit_restores_the_compiler_observed_primary_suffix() {
    let fx = fixture("rustc-wasm-key", "wasm_restore.wasm");
    let requested: NormalizedPath = fx.dir.path().join("wasm_restore").into();

    materialize(&fx, "rustc-wasm-key", &requested, Some(false));

    assert_eq!(
        std::fs::read(fx.dir.path().join("wasm_restore.wasm")).unwrap(),
        fx.payload.as_slice(),
        "#1522: rustc's observed Wasm suffix must survive a hit"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rustc_hit_skips_absent_optional_pdb_and_replays_present_pdb() {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = crate::daemon::server::tests::bind_isolated_server(dir.path());
    let state = server.state.as_ref();
    let source_path: NormalizedPath = dir.path().join("lib.rs").into();
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("out dir");
    let exe_path: NormalizedPath = out_dir.join("doc_demo.exe").into();
    let dep_path: NormalizedPath = out_dir.join("doc_demo.d").into();
    let pdb_path: NormalizedPath = out_dir.join("doc_demo.pdb").into();
    let cached_exe: NormalizedPath = state.artifact_dir.join("key-pdb-test_0");
    let cached_dep: NormalizedPath = state.artifact_dir.join("key-pdb-test_1");
    let cached_pdb: NormalizedPath = state.artifact_dir.join("key-pdb-test_2");
    std::fs::write(&cached_exe, b"exe-bytes").expect("cached exe");
    std::fs::write(&cached_dep, b"doc_demo.exe: lib.rs\n").expect("cached dep");
    std::fs::write(&cached_pdb, b"pdb-bytes").expect("cached pdb");
    write_authoritative_blob_digest(&cached_exe).expect("exe digest");
    write_authoritative_blob_digest(&cached_dep).expect("dep digest");
    write_authoritative_blob_digest(&cached_pdb).expect("pdb digest");

    let sid = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: dir.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    });

    // Artifact without pdb: hit must succeed and skip optional doc_demo.pdb.
    let meta_no_pdb = ArtifactIndex::new(
        vec!["doc_demo.exe".into(), "doc_demo.d".into()],
        vec![9, 21],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        "key-no-pdb".to_string(),
        CachedArtifact::from_file_payloads(
            meta_no_pdb,
            vec![cached_exe.clone(), cached_dep.clone()],
        ),
    );
    let requested = vec![
        ExpectedRustcOutput::required(exe_path.clone()),
        ExpectedRustcOutput::required(dep_path.clone()),
        ExpectedRustcOutput::optional_sidecar(pdb_path.clone()),
    ];
    let hit = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "key-no-pdb",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &exe_path,
        secondary_output_dir: out_dir.clone().into(),
        current_depfile_dest: Some(dep_path.clone()),
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(requested.clone()),
        rustc_archive_hardlink_eligible: Some(false),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(
        matches!(hit, Ok(Response::CompileResult { cached: true, .. })),
        "hit without pdb failed: {hit:?}"
    );
    assert_eq!(std::fs::read(&exe_path).unwrap(), b"exe-bytes");
    assert!(!pdb_path.exists());

    // Artifact with pdb: hit must replay doc_demo.pdb too.
    let meta_with_pdb = ArtifactIndex::new(
        vec![
            "doc_demo.exe".into(),
            "doc_demo.d".into(),
            "doc_demo.pdb".into(),
        ],
        vec![9, 21, 9],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        "key-with-pdb".to_string(),
        CachedArtifact::from_file_payloads(meta_with_pdb, vec![cached_exe, cached_dep, cached_pdb]),
    );
    let hit = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "key-with-pdb",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &exe_path,
        secondary_output_dir: out_dir.into(),
        current_depfile_dest: Some(dep_path),
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(requested),
        rustc_archive_hardlink_eligible: Some(false),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(
        matches!(hit, Ok(Response::CompileResult { cached: true, .. })),
        "hit with pdb failed: {hit:?}"
    );
    assert_eq!(std::fs::read(&pdb_path).unwrap(), b"pdb-bytes");
}

#[tokio::test(flavor = "current_thread")]
async fn rustc_hit_restores_packed_apple_dsym_directory_bundle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = crate::daemon::server::tests::bind_isolated_server(dir.path());
    let state = server.state.as_ref();
    let source_path: NormalizedPath = dir.path().join("src/main.rs").into();
    let out_dir = dir.path().join("target/aarch64-apple-darwin/release/deps");
    std::fs::create_dir_all(&out_dir).expect("out dir");
    let bin_path: NormalizedPath = out_dir.join("kernal_symbolize-abc").into();
    let dep_path: NormalizedPath = out_dir.join("kernal_symbolize-abc.d").into();
    let dsym_path: NormalizedPath = out_dir.join("kernal_symbolize-abc.dSYM").into();

    let source_dsym = dir.path().join("staged_src/kernal_symbolize-abc.dSYM");
    std::fs::create_dir_all(source_dsym.join("Contents/Resources/DWARF")).expect("dsym dirs");
    std::fs::write(source_dsym.join("Contents/Info.plist"), b"<plist/>").expect("plist");
    std::fs::write(
        source_dsym.join("Contents/Resources/DWARF/kernal_symbolize-abc"),
        b"dwarf-bytes",
    )
    .expect("dwarf");

    let cached_bin: NormalizedPath = state.artifact_dir.join("key-dsym-test_0");
    let cached_dep: NormalizedPath = state.artifact_dir.join("key-dsym-test_1");
    let cached_dsym_bundle: NormalizedPath = state.artifact_dir.join("key-dsym-test_2");
    std::fs::write(&cached_bin, b"macho-bytes").expect("cached bin");
    std::fs::write(&cached_dep, b"kernal_symbolize-abc: src/main.rs\n").expect("cached dep");
    let bundle_size = crate::daemon::server::persist::pack_directory_output(
        &source_dsym,
        cached_dsym_bundle.as_path(),
    )
    .expect("pack dsym");
    write_authoritative_blob_digest(&cached_bin).expect("bin digest");
    write_authoritative_blob_digest(&cached_dep).expect("dep digest");
    write_authoritative_blob_digest(&cached_dsym_bundle).expect("dsym digest");

    let meta = ArtifactIndex::new(
        vec![
            "kernal_symbolize-abc".into(),
            "kernal_symbolize-abc.d".into(),
            crate::daemon::server::persist::directory_output_name("kernal_symbolize-abc.dSYM"),
        ],
        vec![11, 34, bundle_size],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        "key-dsym-test".to_string(),
        CachedArtifact::from_file_payloads(meta, vec![cached_bin, cached_dep, cached_dsym_bundle]),
    );
    let sid = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: dir.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    });
    let hit = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "key-dsym-test",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &bin_path,
        secondary_output_dir: out_dir.into(),
        current_depfile_dest: Some(dep_path),
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(vec![
            ExpectedRustcOutput::required(bin_path.clone()),
            ExpectedRustcOutput::required(
                dir.path()
                    .join("target/aarch64-apple-darwin/release/deps/kernal_symbolize-abc.d")
                    .into(),
            ),
            ExpectedRustcOutput::required(dsym_path.clone()),
        ]),
        rustc_archive_hardlink_eligible: Some(false),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(
        matches!(hit, Ok(Response::CompileResult { cached: true, .. })),
        "dsym hit failed: {hit:?}"
    );
    assert_eq!(std::fs::read(&bin_path).unwrap(), b"macho-bytes");
    assert_eq!(
        std::fs::read(dsym_path.join("Contents/Info.plist")).unwrap(),
        b"<plist/>"
    );
    assert_eq!(
        std::fs::read(dsym_path.join("Contents/Resources/DWARF/kernal_symbolize-abc")).unwrap(),
        b"dwarf-bytes"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rustc_hit_handles_optional_and_required_dylint_sidecar() {
    let dir = tempfile::tempdir().expect("tempdir");
    let server = crate::daemon::server::tests::bind_isolated_server(dir.path());
    let state = server.state.as_ref();
    let source_path: NormalizedPath = dir.path().join("lib.rs").into();
    let release_dir = dir.path().join("target/dylint/libraries/nightly/release");
    let deps_dir = release_dir.join("deps");
    std::fs::create_dir_all(&deps_dir).expect("deps dir");
    let primary_path: NormalizedPath = deps_dir.join("liblint.so").into();
    let sidecar_path: NormalizedPath = release_dir
        .join("liblint@nightly-2026-11-13-x86_64-unknown-linux-gnu.so")
        .into();

    let cached_primary: NormalizedPath = state.artifact_dir.join("key-dylint-test_0");
    let cached_sidecar: NormalizedPath = state.artifact_dir.join("key-dylint-test_1");
    std::fs::write(&cached_primary, b"cdylib-bytes").expect("cached primary");
    std::fs::write(&cached_sidecar, b"sidecar-bytes").expect("cached sidecar");
    write_authoritative_blob_digest(&cached_primary).expect("primary digest");
    write_authoritative_blob_digest(&cached_sidecar).expect("sidecar digest");

    let sid = state.sessions.create(crate::depgraph::SessionConfig {
        client_pid: std::process::id(),
        working_dir: dir.path().into(),
        log_file: None,
        track_stats: true,
        journal_path: None,
        profile: false,
        private_env: Vec::new(),
        owner_pids: Vec::new(),
    });

    // 6.2.0 artifact stored without sidecar: hit with OptionalSidecar succeeds
    // and must NOT alias or fabricate the absent sidecar from primary liblint.so.
    let meta_620 = ArtifactIndex::new(
        vec!["liblint.so".into()],
        vec![12],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        "key-dylint-620".to_string(),
        CachedArtifact::from_file_payloads(meta_620, vec![cached_primary.clone()]),
    );
    let optional_requested = vec![
        ExpectedRustcOutput::required(primary_path.clone()),
        ExpectedRustcOutput::optional_sidecar(sidecar_path.clone()),
    ];
    let hit_620 = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "key-dylint-620",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &primary_path,
        secondary_output_dir: deps_dir.clone().into(),
        current_depfile_dest: None,
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(optional_requested.clone()),
        rustc_archive_hardlink_eligible: Some(false),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(
        matches!(hit_620, Ok(Response::CompileResult { cached: true, .. })),
        "6.2.0 optional-sidecar hit failed: {hit_620:?}"
    );
    assert_eq!(std::fs::read(&primary_path).unwrap(), b"cdylib-bytes");
    assert!(
        !sidecar_path.exists(),
        "6.2.0 hit must not fabricate absent @toolchain sidecar"
    );

    // Same 6.2.0 artifact requested with a REQUIRED sidecar must fail closed.
    let required_requested = vec![
        ExpectedRustcOutput::required(primary_path.clone()),
        ExpectedRustcOutput::required(sidecar_path.clone()),
    ];
    let hit_required_missing = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "key-dylint-620",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &primary_path,
        secondary_output_dir: deps_dir.clone().into(),
        current_depfile_dest: None,
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(required_requested),
        rustc_archive_hardlink_eligible: Some(false),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(
        matches!(
            hit_required_missing,
            Err(CachedHitFailure::CacheBlobMissing(_))
        ),
        "required sidecar missing from artifact must fail closed: {hit_required_missing:?}"
    );

    // 6.6.0 artifact stored with sidecar: hit with OptionalSidecar replays both.
    let meta_660 = ArtifactIndex::new(
        vec![
            "liblint.so".into(),
            "liblint@nightly-2026-11-13-x86_64-unknown-linux-gnu.so".into(),
        ],
        vec![12, 13],
        Arc::new(Vec::new()),
        Arc::new(Vec::new()),
        0,
    );
    state.artifacts.insert(
        "key-dylint-660".to_string(),
        CachedArtifact::from_file_payloads(meta_660, vec![cached_primary, cached_sidecar]),
    );
    let hit_660 = materialize_cached_compile_hit(CachedHitMaterializeRequest {
        state,
        sid: &sid,
        artifact_key_hex: "key-dylint-660",
        verdict_keys: None,
        source_path: &source_path,
        output_path: &primary_path,
        secondary_output_dir: deps_dir.into(),
        current_depfile_dest: None,
        current_rustc_dep_info: None,
        depfile_key_root: None,
        compile_start: Instant::now(),
        hit_label: "HIT_TEST",
        cached_error_label: "CACHED_ERROR_TEST",
        record_compilation: true,
        downgrade_output_metadata: false,
        mtime_floor_paths: Vec::new(),
        rustc_metadata_compat_outputs: Some(optional_requested),
        rustc_archive_hardlink_eligible: Some(false),
        materialization_mode: MaterializationMode::Auto,
        pch_mtime_replay: true,
        phases: CachedHitPhases::request_cache(0, 0),
    });
    assert!(
        matches!(hit_660, Ok(Response::CompileResult { cached: true, .. })),
        "6.6.0 optional-sidecar hit failed: {hit_660:?}"
    );
    assert_eq!(std::fs::read(&primary_path).unwrap(), b"cdylib-bytes");
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), b"sidecar-bytes");
}

//! zccache#1652: the embedded service must persist `metadata.bin` so the
//! next start restores the stat-verified hash fast path instead of starting
//! empty every time.
//!
//! Each test drives a real compile through the public facade, ends the
//! service (graceful shutdown, or a drop without shutdown), and then asserts
//! the snapshot exists on disk, decodes, and contains the compiled source.

use super::*;
use std::path::PathBuf;
use tempfile::TempDir;

#[path = "incremental_crash_tests.rs"]
mod incremental_crash;

async fn start_service(cache_root: &std::path::Path) -> ZccacheService {
    let mut audit = AuditConfig::default();
    audit.mode = crate::audit::AuditMode::Off;
    ZccacheService::start(ZccacheConfig {
        host: HostIdentity {
            product: "metadata-persist-test".into(),
            instance_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: "metadata-persist-workspace".into(),
        },
        cache_root: cache_root.into(),
        audit,
        limits: ServiceLimits::default(),
        runtime: RuntimeHooks::default(),
        cancellation: None,
    })
    .await
    .expect("service start")
}

struct Fixture {
    _temp: TempDir,
    cache_root: PathBuf,
    source: PathBuf,
    request: CompileRequest,
}

fn fixture(compiler: crate::core::NormalizedPath) -> Fixture {
    let temp = TempDir::new().expect("tempdir");
    let cache_root = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).expect("work dir");
    let header = work.join("persist.h");
    let source = work.join("persist.cpp");
    let object = work.join("persist.o");
    std::fs::write(&header, "#define PERSIST_VALUE 11\n").expect("header");
    std::fs::write(
        &source,
        "#include \"persist.h\"\nint persist(void) { return PERSIST_VALUE; }\n",
    )
    .expect("source");
    let request = CompileRequest {
        audit: AuditContext::new(
            crate::audit::AuditId::new("metadata-persist-run").expect("id"),
            crate::audit::AuditId::new("metadata-persist-trace").expect("id"),
        ),
        compiler,
        args: vec![
            "-c".into(),
            source.to_string_lossy().into_owned(),
            "-o".into(),
            object.to_string_lossy().into_owned(),
        ],
        cwd: work.into(),
        env: Vec::new(),
        stdin: Vec::new(),
    };
    Fixture {
        _temp: temp,
        cache_root,
        source,
        request,
    }
}

/// Assert metadata is persisted in `<cache_root>/kv/` (Fjall), decodes at the
/// current format, and carries a hash for the compiled source.
fn assert_metadata_persisted(cache_root: &std::path::Path, source: &std::path::Path) {
    let kv_dir = cache_root.join("kv");
    assert!(
        kv_dir.is_dir(),
        "Fjall KV store must be persisted under the embedded cache root: {}",
        kv_dir.display()
    );
    let kv = crate::core::kv_store::FjallMetadataStore::open_default(&kv_dir)
        .expect("open Fjall KV store");
    let bytes = kv
        .get_singleton_meta(
            crate::core::kv_store::SingletonMetaKind::FscacheMetadata,
            b"snapshot",
        )
        .expect("read metadata from Fjall")
        .expect("metadata snapshot must exist in Fjall");
    let restored =
        crate::fscache::MetadataCache::decode_snapshot_bytes(&bytes).expect("metadata decodes");
    assert!(
        restored
            .get_cached_hash(&crate::core::NormalizedPath::new(source))
            .is_some(),
        "restored metadata must carry the compiled source's hash ({} entries)",
        restored.len()
    );
}

async fn compile_once(service: &ZccacheService, request: CompileRequest) {
    let response = service.compile(request).await.expect("compile");
    assert_eq!(
        response.exit_code,
        0,
        "compiler stderr: {}",
        String::from_utf8_lossy(&response.stderr)
    );
}

/// Compare compiled objects while ignoring only the COFF header timestamp,
/// which LLVM refreshes on each compilation even when artifact contents match.
/// See zccache#1731.
fn same_object_except_coff_timestamp(left: &[u8], right: &[u8]) -> bool {
    fn is_coff_object(bytes: &[u8]) -> bool {
        const COFF_HEADER_SIZE: usize = 20;
        const COFF_SECTION_HEADER_SIZE: usize = 40;

        let Some(header) = bytes.get(..COFF_HEADER_SIZE) else {
            return false;
        };
        let machine = u16::from_le_bytes([header[0], header[1]]);
        if !matches!(
            machine,
            0x014c // IMAGE_FILE_MACHINE_I386
                | 0x01c4 // IMAGE_FILE_MACHINE_ARMNT
                | 0x8664 // IMAGE_FILE_MACHINE_AMD64
                | 0xaa64 // IMAGE_FILE_MACHINE_ARM64
                | 0xa641 // IMAGE_FILE_MACHINE_ARM64EC
        ) {
            return false;
        }

        let section_count = usize::from(u16::from_le_bytes([header[2], header[3]]));
        let optional_header_size = u16::from_le_bytes([header[16], header[17]]);
        if section_count == 0 || optional_header_size != 0 {
            return false;
        }

        section_count
            .checked_mul(COFF_SECTION_HEADER_SIZE)
            .and_then(|section_bytes| COFF_HEADER_SIZE.checked_add(section_bytes))
            .is_some_and(|end| end <= bytes.len())
    }

    if is_coff_object(left) && is_coff_object(right) {
        left.len() == right.len()
            && left.get(..4) == right.get(..4)
            && left.get(8..) == right.get(8..)
    } else {
        left == right
    }
}

/// A host can stop after the artifact checkpoint but before the depgraph and
/// metadata snapshots. The restored old graph/hash must validate inputs before
/// it can select an artifact from the newer index.
#[tokio::test]
async fn partial_flush_with_new_index_and_old_graph_serves_current_inputs() {
    let Some(compiler) = crate::test_support::find_clang() else {
        return;
    };
    let fx = fixture(compiler);
    let first = start_service(&fx.cache_root).await;
    let original = first
        .compile(fx.request.clone())
        .await
        .expect("first compile");
    assert_eq!(original.exit_code, 0);
    let object = fx.source.with_extension("o");
    let original_bytes = std::fs::read(&object).expect("first object");
    let state_root = first.stats().await.expect("first stats").cache_root;
    first
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("first shutdown");

    let kv_dir = state_root.join("kv");
    let (old_depgraph, old_metadata, old_compiler_hash, old_system_includes) = {
        let kv = crate::core::kv_store::FjallMetadataStore::open_default(&kv_dir)
            .expect("open kv gen 1");
        let dg = kv.list_depgraph_entries("default").expect("old depgraph");
        let meta = kv
            .get_singleton_meta(
                crate::core::kv_store::SingletonMetaKind::FscacheMetadata,
                b"snapshot",
            )
            .expect("old metadata")
            .expect("old metadata present");
        let ch = kv
            .get_singleton_meta(
                crate::core::kv_store::SingletonMetaKind::CompilerHash,
                b"snapshot",
            )
            .expect("old compiler hash");
        let si = kv
            .get_singleton_meta(
                crate::core::kv_store::SingletonMetaKind::SystemIncludes,
                b"snapshot",
            )
            .expect("old system includes");
        (dg, meta, ch, si)
    };

    std::fs::write(
        fx.source.parent().unwrap().join("persist.h"),
        "#define PERSIST_VALUE 222\n",
    )
    .expect("change input");
    let second = start_service(&fx.cache_root).await;
    let changed = second
        .compile(fx.request.clone())
        .await
        .expect("changed compile");
    assert_eq!(changed.exit_code, 0);
    assert!(
        !changed.cached,
        "changed header must invalidate the old hit"
    );
    let changed_bytes = std::fs::read(&object).expect("changed object");
    assert_ne!(original_bytes, changed_bytes);
    second
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("second shutdown");

    // Model the interruption boundary: artifact_index and artifact payloads are
    // from the second compile, while depgraph + metadata snapshots are from the
    // first generation.
    {
        let kv = crate::core::kv_store::FjallMetadataStore::open_default(&kv_dir)
            .expect("open kv gen 2");
        kv.put_depgraph_batch("default", &old_depgraph)
            .expect("restore old depgraph");
        kv.put_singleton_meta(
            crate::core::kv_store::SingletonMetaKind::FscacheMetadata,
            b"snapshot",
            &old_metadata,
        )
        .expect("restore old metadata");
        if let Some(bytes) = old_compiler_hash {
            kv.put_singleton_meta(
                crate::core::kv_store::SingletonMetaKind::CompilerHash,
                b"snapshot",
                &bytes,
            )
            .expect("restore old compiler hash");
        }
        if let Some(bytes) = old_system_includes {
            kv.put_singleton_meta(
                crate::core::kv_store::SingletonMetaKind::SystemIncludes,
                b"snapshot",
                &bytes,
            )
            .expect("restore old system includes");
        }
        kv.sync_durable().expect("sync partial state");
    }
    std::fs::remove_file(&object).expect("remove output before restart");

    let restarted = start_service(&fx.cache_root).await;
    let response = restarted
        .compile(fx.request.clone())
        .await
        .expect("compile after partial flush");
    assert_eq!(response.exit_code, 0);
    let restored_bytes = std::fs::read(&object).expect("restored object");
    assert!(
        same_object_except_coff_timestamp(&restored_bytes, &changed_bytes),
        "restored object must match the current artifact outside the COFF timestamp"
    );
    restarted
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("restart shutdown");
}

#[test]
fn coff_timestamp_comparison_ignores_only_a_valid_header_timestamp() {
    const HEADER_AND_ONE_SECTION: usize = 20 + 40;

    let mut first = vec![0; HEADER_AND_ONE_SECTION];
    first[0..2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    first[2..4].copy_from_slice(&1u16.to_le_bytes());
    first[4..8].copy_from_slice(&123u32.to_le_bytes());
    let mut second = first.clone();
    second[4..8].copy_from_slice(&456u32.to_le_bytes());

    assert!(same_object_except_coff_timestamp(&first, &second));

    second[24] = 1;
    assert!(!same_object_except_coff_timestamp(&first, &second));
}

#[test]
fn coff_timestamp_comparison_requires_a_well_formed_coff_object() {
    let mut first = vec![0; 60];
    first[0..2].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
    first[2..4].copy_from_slice(&1u16.to_le_bytes());
    let mut second = first.clone();
    second[4..8].copy_from_slice(&456u32.to_le_bytes());

    for malformed in [
        {
            let mut bytes = first.clone();
            bytes[0..2].copy_from_slice(&0xffffu16.to_le_bytes());
            bytes
        },
        {
            let mut bytes = first.clone();
            bytes[2..4].copy_from_slice(&0u16.to_le_bytes());
            bytes
        },
        {
            let mut bytes = first.clone();
            bytes[16..18].copy_from_slice(&1u16.to_le_bytes());
            bytes
        },
        first[..59].to_vec(),
    ] {
        assert!(!same_object_except_coff_timestamp(&malformed, &second));
    }
}

#[tokio::test]
async fn graceful_shutdown_persists_metadata_snapshot() {
    let Some(compiler) = crate::test_support::find_clang() else {
        return;
    };
    let fx = fixture(compiler);
    let service = start_service(&fx.cache_root).await;
    compile_once(&service, fx.request.clone()).await;
    let state_root = service.stats().await.expect("stats").cache_root;
    let report = service
        .shutdown_detailed(ShutdownMode::Graceful)
        .await
        .expect("shutdown");
    assert!(report.flushed.is_complete(), "{report:?}");
    assert_metadata_persisted(state_root.as_path(), &fx.source);

    // The next start must restore it instead of starting empty.
    let restarted = start_service(&fx.cache_root).await;
    let stats = restarted.stats().await.expect("stats");
    assert!(
        stats.metadata_entries > 0,
        "restarted service must restore the persisted metadata snapshot"
    );
    restarted
        .shutdown(ShutdownMode::Graceful)
        .await
        .expect("restart shutdown");
}

#[tokio::test]
async fn drop_without_shutdown_persists_metadata_snapshot() {
    let Some(compiler) = crate::test_support::find_clang() else {
        return;
    };
    let fx = fixture(compiler);
    let state_root;
    {
        let service = start_service(&fx.cache_root).await;
        compile_once(&service, fx.request.clone()).await;
        state_root = service.stats().await.expect("stats").cache_root;
        drop(service);
    }
    assert_metadata_persisted(state_root.as_path(), &fx.source);
}

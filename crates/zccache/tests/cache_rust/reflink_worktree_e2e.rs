//! `ZCCACHE_MODE` end to end on a real reflink volume (#1683, #1691).
//!
//! A parent worktree compiles a crate cold; a sibling (child) worktree of
//! the same repo then gets a real cache hit through `ZCCACHE_PATH_REMAP`.
//! Each mode's delivery is checked on the child's `.rlib`: REFLINK/AUTO
//! clone (shared extents, private inode), COPY owns its blocks, LINK shares
//! the cache inode. Edits in the child never reach the parent or the cache,
//! and a reflink-shared cache file is not counted as reclaimable (#1687).
//!
//! Runs only where `ZCCACHE_REFLINK_E2E_ROOT` names a directory on a
//! reflink-capable filesystem (the `reflink-e2e` CI job mounts btrfs).
//! `ZCCACHE_REFLINK_E2E_OTHER_ROOT` (another filesystem) adds the
//! cross-device case, where REFLINK must fall back to an independent copy.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};

use kernal_api::platform::fs::{extent_sharing, ExtentSharing};
use zccache::embedded::{
    AuditConfig, AuditContext, CompileRequest, HostIdentity, MaterializationMode, RuntimeHooks,
    ServiceLimits, ShutdownMode, ZccacheConfig, ZccacheService,
};

const SOURCE: &str = "pub fn answer() -> u32 { 42 }\n";
const RLIB: &str = "target/libe2ecrate.rlib";

fn e2e_root(variable: zccache_core::config::EnvKey) -> Option<PathBuf> {
    variable
        .get_os()
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

fn worktree(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(root.join("src/lib.rs"), SOURCE).unwrap();
    root
}

async fn start(cache_root: &Path) -> ZccacheService {
    let mut audit = AuditConfig::default();
    audit.mode = zccache::audit::AuditMode::Off;
    ZccacheService::start(ZccacheConfig {
        host: HostIdentity {
            product: "reflink-e2e".into(),
            instance_id: "reflink-e2e".into(),
            workspace_id: "reflink-e2e".into(),
        },
        cache_root: cache_root.into(),
        audit,
        limits: ServiceLimits::default(),
        runtime: RuntimeHooks::default(),
        cancellation: None,
    })
    .await
    .expect("embedded service starts")
}

fn request(
    compiler: &zccache::core::NormalizedPath,
    worktree: &Path,
    mode: MaterializationMode,
) -> CompileRequest {
    CompileRequest {
        audit: AuditContext::new(
            zccache::audit::AuditId::new("reflink-e2e").unwrap(),
            zccache::audit::AuditId::new("reflink-e2e-trace").unwrap(),
        ),
        compiler: compiler.clone(),
        args: [
            "--crate-name",
            "e2ecrate",
            "--crate-type=rlib",
            "--emit=metadata,link",
            "--out-dir",
            "target",
            "src/lib.rs",
        ]
        .map(String::from)
        .to_vec(),
        cwd: worktree.into(),
        env: vec![
            ("ZCCACHE_PATH_REMAP".into(), "auto".into()),
            (
                "ZCCACHE_WORKTREE_ROOT".into(),
                worktree.to_string_lossy().into_owned(),
            ),
            ("ZCCACHE_MODE".into(), mode.as_str().into()),
        ],
        stdin: Vec::new(),
    }
}

/// The parent compiles cold and the service restarts (durable store); the
/// child then must hit. Returns the child's delivered `.rlib`.
fn parent_then_child_hit(
    compiler: &zccache::core::NormalizedPath,
    cache_root: &Path,
    parent: &Path,
    child: &Path,
    mode: MaterializationMode,
) -> PathBuf {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let cold = start(cache_root).await;
        let miss = cold.compile(request(compiler, parent, mode)).await.unwrap();
        assert_eq!(miss.exit_code, 0, "{mode}: parent compile failed: {miss:?}");
        cold.shutdown(ShutdownMode::Graceful).await.unwrap();

        let warm = start(cache_root).await;
        let hit = warm.compile(request(compiler, child, mode)).await.unwrap();
        assert_eq!(hit.exit_code, 0, "{mode}: child compile failed: {hit:?}");
        assert!(
            hit.cached,
            "{mode}: the child worktree must hit the parent's cache entry"
        );
        warm.shutdown(ShutdownMode::Graceful).await.unwrap();
    });
    child.join(RLIB)
}

/// soldr#4382: a plain rustc (no wrapper, the way rust-analyzer or a
/// `ZCCACHE_DISABLE=1` cargo runs) must be able to rebuild over every output
/// the cache delivered, and doing so must leave every cache blob untouched.
fn plain_rustc_rebuild_over(
    compiler: &zccache::core::NormalizedPath,
    worktree: &Path,
    blobs: &[PathBuf],
    cached_bytes: &[u8],
    label: &str,
) {
    for output in ["target/libe2ecrate.rlib", "target/libe2ecrate.rmeta"] {
        let path = worktree.join(output);
        if path.exists() {
            assert_eq!(links(&path), 1, "{label}: {output} shares an inode");
            assert!(
                !std::fs::metadata(&path).unwrap().permissions().readonly(),
                "{label}: {output} was delivered read-only"
            );
        }
    }
    std::fs::write(
        worktree.join("src/lib.rs"),
        "pub fn answer() -> u32 { 43 }\n",
    )
    .unwrap();
    let status = std::process::Command::new(compiler.as_path())
        .current_dir(worktree)
        .args([
            "--crate-name",
            "e2ecrate",
            "--crate-type=rlib",
            "--emit=metadata,link",
            "--out-dir",
            "target",
            "src/lib.rs",
        ])
        .status()
        .expect("spawn plain rustc");
    assert!(
        status.success(),
        "{label}: plain rustc could not rebuild over the delivered outputs"
    );
    for blob in blobs {
        assert_eq!(
            std::fs::read(blob).unwrap(),
            cached_bytes,
            "{label}: the plain rebuild mutated the cache store"
        );
    }
}

fn links(path: &Path) -> u64 {
    zccache::core::config::file_link_count(path).expect("link count")
}

/// Cache files whose bytes equal `bytes` (the stored blob for an output).
/// Skips `staging/`: its private copies vanish while the caller reads them.
fn cache_copies_of(cache_root: &Path, bytes: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![cache_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != "staging" {
                    stack.push(path);
                }
            } else if std::fs::metadata(&path).is_ok_and(|m| m.len() == bytes.len() as u64)
                && std::fs::read(&path).is_ok_and(|content| content == bytes)
            {
                found.push(path);
            }
        }
    }
    found
}

/// On a reflink volume a compile leaves its private output under `staging/`,
/// and the daemon's sweeper thread deletes it after shutdown, unawaited.
#[test]
fn cache_copies_ignore_private_staging_outputs() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("v1/artifacts/.staged-v2/key/generation");
    let private = root.path().join("v1/staging/1-1-1/.trash/.compile-1-1-1");
    for (dir, name) in [(&store, "output-0"), (&private, "libe2ecrate.rlib")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), b"rlib").unwrap();
    }
    assert_eq!(
        cache_copies_of(root.path(), b"rlib"),
        [store.join("output-0")]
    );
}

#[test]
#[ignore = "e2e: needs ZCCACHE_REFLINK_E2E_ROOT on a reflink filesystem and rustc"]
fn reflink_e2e_parent_child_worktrees_per_mode() {
    let Some(root) = e2e_root(zccache_core::config::EnvKey::ZccacheReflinkE2eRoot) else {
        assert!(
            zccache_core::config::EnvKey::ZccacheRequireReflinkE2e
                .get_os()
                .is_none(),
            "ZCCACHE_REFLINK_E2E_ROOT must name a reflink-capable directory"
        );
        eprintln!("SKIP reflink e2e: ZCCACHE_REFLINK_E2E_ROOT is unset");
        return;
    };
    let compiler = zccache::test_support::find_rustc().expect("rustc on PATH");
    for mode in MaterializationMode::ALL {
        let run = tempfile::tempdir_in(&root).unwrap();
        let repo = run.path().join("repo");
        let parent = worktree(&repo, "parent");
        let child = worktree(&repo, "child");
        let cache_root = run.path().join("cache");
        let rlib = parent_then_child_hit(&compiler, &cache_root, &parent, &child, mode);
        let bytes = std::fs::read(&rlib).unwrap();
        let parent_bytes = std::fs::read(parent.join(RLIB)).unwrap();
        assert_eq!(
            bytes, parent_bytes,
            "{mode}: the hit restores identical bytes"
        );
        let blobs = cache_copies_of(&cache_root, &bytes);
        assert!(!blobs.is_empty(), "{mode}: the cache must hold the rlib");

        // soldr#4382: no mode ever hardlinks a rustc output into target/;
        // LINK and REFLINK_OR_LINK_OR_COPY take the reflink-else-copy ladder.
        match mode {
            MaterializationMode::Reflink
            | MaterializationMode::Auto
            | MaterializationMode::Link
            | MaterializationMode::ReflinkOrLinkOrCopy => {
                assert_eq!(links(&rlib), 1, "{mode}: a clone is its own inode");
                assert_eq!(
                    extent_sharing(&rlib).unwrap(),
                    ExtentSharing::Shared,
                    "{mode}: the child's rlib must share extents with the cache"
                );
                // #1687: the reflinked cache file frees nothing when evicted.
                for blob in &blobs {
                    assert!(
                        !zccache::core::config::file_may_free_space_on_removal(blob),
                        "{mode}: a reflink-shared cache file is not reclaimable: {}",
                        blob.display()
                    );
                }
            }
            MaterializationMode::Copy => {
                assert_eq!(links(&rlib), 1, "COPY output is its own inode");
                assert_eq!(
                    extent_sharing(&rlib).unwrap(),
                    ExtentSharing::Exclusive,
                    "COPY output must own its blocks"
                );
            }
        }

        println!(
            "reflink e2e: {mode} child rlib links={} sharing={:?}",
            links(&rlib),
            extent_sharing(&rlib)
        );
        {
            // An in-place edit in the child (a later non-wrapped rustc)
            // reaches neither the parent nor the cache.
            std::fs::write(&rlib, b"child edits its own copy").unwrap();
            assert_eq!(
                std::fs::read(parent.join(RLIB)).unwrap(),
                parent_bytes,
                "{mode}"
            );
            assert!(
                blobs
                    .iter()
                    .all(|blob| std::fs::read(blob).unwrap() == parent_bytes),
                "{mode}: the child's edit reached the cache"
            );
        }
        std::fs::remove_file(&rlib).unwrap();
        let _ = parent_then_child_hit(&compiler, &cache_root, &parent, &child, mode);
        plain_rustc_rebuild_over(&compiler, &child, &blobs, &parent_bytes, mode.as_str());
    }
}

/// Cache and child on different filesystems: nothing can clone or link, so
/// every mode (LINK included, soldr#4382) delivers an independent copy that a
/// plain rustc can rebuild over.
#[test]
#[ignore = "e2e: needs ZCCACHE_REFLINK_E2E_ROOT and ZCCACHE_REFLINK_E2E_OTHER_ROOT"]
fn reflink_e2e_cross_device_falls_back_to_copy() {
    let (Some(root), Some(other)) = (
        e2e_root(zccache_core::config::EnvKey::ZccacheReflinkE2eRoot),
        e2e_root(zccache_core::config::EnvKey::ZccacheReflinkE2eOtherRoot),
    ) else {
        assert!(
            zccache_core::config::EnvKey::ZccacheRequireReflinkE2e
                .get_os()
                .is_none(),
            "both e2e roots are required"
        );
        eprintln!("SKIP cross-device e2e: roots unset");
        return;
    };
    let compiler = zccache::test_support::find_rustc().expect("rustc on PATH");
    for mode in MaterializationMode::ALL {
        let run = tempfile::tempdir_in(&root).unwrap();
        let other_run = tempfile::tempdir_in(&other).unwrap();
        let parent = worktree(&run.path().join("repo"), "parent");
        let child = worktree(&other_run.path().join("repo"), "child");
        let cache_root = run.path().join("cache");
        let rlib = parent_then_child_hit(&compiler, &cache_root, &parent, &child, mode);
        assert_eq!(
            links(&rlib),
            1,
            "{mode}: cross-device output is independent"
        );
        assert!(
            !matches!(extent_sharing(&rlib), Ok(ExtentSharing::Shared)),
            "{mode}: nothing can share extents across devices"
        );
        let parent_bytes = std::fs::read(parent.join(RLIB)).unwrap();
        assert_eq!(std::fs::read(&rlib).unwrap(), parent_bytes);
        let blobs = cache_copies_of(&cache_root, &parent_bytes);
        plain_rustc_rebuild_over(&compiler, &child, &blobs, &parent_bytes, mode.as_str());
    }
}

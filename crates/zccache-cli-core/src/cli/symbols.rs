//! Download and install matching debug symbols for the running zccache build.
//!
//! Motivation (zccache#276): when zccache.exe / zccache-daemon.exe faults on
//! Windows, the embedded CodeView record points at compile-time paths in
//! `target/.../release/deps/` that don't exist on the user's machine. Without
//! the matching `.pdb` files, cdb/WinDbg cannot resolve function names and
//! the stack trace is only RVAs. The release build ships one
//! `<binary>-v<version>-<target>-symbols.tar.zst` archive per binary
//! (REL-009; releases before 1.15.25 shipped a single `-debug` archive);
//! this module gives users a one-shot way to download the archives that
//! matches their installed binary and drop the sidecars next to the exe so
//! `dbghelp` finds them via its same-directory fallback.
//!
//! The build's version and target triple are embedded at compile time
//! (`CARGO_PKG_VERSION` and `ZCCACHE_BUILD_TARGET` from `build.rs`) so the
//! defaults always match the running binary.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use crate::core::NormalizedPath;

const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");
const BUILD_TARGET: &str = env!("ZCCACHE_BUILD_TARGET");
const RELEASE_BASE_URL: &str = "https://github.com/zackees/zccache/releases/download";
const LOCK_FILENAME: &str = ".zccache-symbols.lock";

/// Env var that, when set to a non-empty value, makes `zccache.exe` install
/// missing debug symbols next to itself on startup. Idempotent — installs are
/// skipped when the sidecars are already present.
pub const AUTO_INSTALL_ENV: &str = "ZCCACHE_AUTO_INSTALL_SYMBOLS";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LockBehavior {
    /// Block until the install lock is acquired. Used for the explicit
    /// `zccache symbols install` subcommand.
    #[default]
    Wait,
    /// Try once; if another process holds the lock, return without doing
    /// any work. Used for the auto-install hot path so compile-loop wrappers
    /// don't all pile up on a single download.
    SkipIfBusy,
}

#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// Version to fetch. Defaults to the running binary's version.
    pub version: Option<String>,
    /// Target triple to fetch. Defaults to the running binary's build target.
    pub target: Option<String>,
    /// Directory to drop sidecars into. Defaults to the directory containing
    /// the running zccache executable.
    pub prefix: Option<NormalizedPath>,
    /// Re-download even if matching sidecars are already present.
    pub force: bool,
    /// What to do when another zccache process is already mid-install.
    pub lock_behavior: LockBehavior,
}

#[derive(Debug)]
pub struct InstallReport {
    pub prefix: NormalizedPath,
    pub installed: Vec<NormalizedPath>,
    pub skipped_already_present: bool,
    /// Set when `LockBehavior::SkipIfBusy` and another process is currently
    /// holding the install lock. Caller can choose to retry later.
    pub skipped_lock_busy: bool,
    pub url: String,
    /// Set when the archive came from the on-disk cache under
    /// `<cache_dir>/symbols/` rather than the network.
    pub cache_hit: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SymbolsError {
    #[error("unable to locate the running zccache binary: {0}")]
    LocateExe(#[source] io::Error),
    #[error("network error fetching {url}: {source}")]
    Fetch {
        url: String,
        #[source]
        source: zccache_download::http::HttpError,
    },
    #[error("release asset returned HTTP {status} for {url}")]
    HttpStatus { url: String, status: u16 },
    #[error("io error writing {path}: {source}")]
    Io {
        path: NormalizedPath,
        #[source]
        source: io::Error,
    },
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("archive contained no debug sidecars (expected .pdb/.dwp/.debug/.dSYM entries)")]
    EmptyArchive,
    #[error("tokio runtime error: {0}")]
    Runtime(#[source] io::Error),
}

#[derive(Debug, Clone, Copy)]
enum ArchiveKind {
    /// Windows `-debug.zip` containing `.pdb` files.
    WindowsPdb,
    /// macOS `-debug.tar.gz` containing `.dSYM` bundles.
    MacOsDsym,
    /// Linux `-debug.tar.gz` containing `.debug` files (REL-009's post-link
    /// objcopy carve-out; releases before it shipped `.dwp`).
    LinuxDwp,
}

impl ArchiveKind {
    fn for_target(target: &str) -> Self {
        match zccache_core::host::TargetTriple::parse(target).os {
            zccache_core::host::TargetOs::Windows => Self::WindowsPdb,
            zccache_core::host::TargetOs::MacOs => Self::MacOsDsym,
            zccache_core::host::TargetOs::Linux | zccache_core::host::TargetOs::Other => {
                Self::LinuxDwp
            }
        }
    }

    fn file_extension(self) -> &'static str {
        match self {
            Self::WindowsPdb => "zip",
            Self::MacOsDsym | Self::LinuxDwp => "tar.gz",
        }
    }

    /// Sidecar filenames accepted next to `binary` after extraction, current
    /// name first. Matches `ci/release_symbols.py::sidecar_name` — the
    /// producer side. Keep in sync.
    fn sidecar_names(self, binary: &str) -> Vec<String> {
        match self {
            // rustc's MSVC linker writes PDBs using the underscored crate
            // name (zccache#276): `zccache-fp.exe` -> `zccache_fp.pdb`.
            Self::WindowsPdb => vec![format!("{}.pdb", binary.replace('-', "_"))],
            Self::MacOsDsym => vec![format!("{binary}.dSYM")],
            // Releases before REL-009 shipped packed `.dwp` files.
            Self::LinuxDwp => vec![format!("{binary}.debug"), format!("{binary}.dwp")],
        }
    }
}

/// Binaries the release ships, one REL-009 symbols archive each (#2266).
/// Matches the `--binary` list in `.github/actions/build-target/action.yml`.
const SHIPPED_BINARIES: &[&str] = &["zccache", "zccache-fp"];

/// REL-009 asset: `<name>-v<version>-<triple>-symbols.tar.zst`.
fn symbols_asset_name(binary: &str, version: &str, target: &str) -> String {
    format!("{binary}-v{version}-{target}-symbols.tar.zst")
}

/// The single per-target `-debug` archive releases before REL-009 shipped.
fn legacy_asset_name(version: &str, target: &str, kind: ArchiveKind) -> String {
    format!(
        "zccache-v{version}-{target}-debug.{ext}",
        ext = kind.file_extension()
    )
}

fn asset_url(version: &str, asset: &str) -> String {
    // GitHub release tags omit the `v` (e.g. `1.6.0`) but asset filenames
    // include it (e.g. `zccache-v1.6.0-...`).
    format!("{RELEASE_BASE_URL}/{version}/{asset}")
}

fn resolved_prefix(opts_prefix: Option<&Path>) -> Result<NormalizedPath, SymbolsError> {
    if let Some(p) = opts_prefix {
        return Ok(NormalizedPath::new(p));
    }
    let exe = crate::platform::executable::current_image().map_err(SymbolsError::LocateExe)?;
    Ok(exe
        .parent_normalized()
        .unwrap_or_else(|| NormalizedPath::new(".")))
}

fn build_url(version: &str, target: &str, kind: ArchiveKind) -> String {
    asset_url(version, &legacy_asset_name(version, target, kind))
}

fn all_sidecars_present(prefix: &Path, kind: ArchiveKind) -> bool {
    let prefix = NormalizedPath::new(prefix);
    SHIPPED_BINARIES.iter().all(|binary| {
        kind.sidecar_names(binary)
            .iter()
            .any(|name| prefix.join(name).exists())
    })
}

/// Synchronous entry point. Wraps the async download in a private tokio
/// runtime so callers don't need an executor handy.
pub fn install(opts: InstallOptions) -> Result<InstallReport, SymbolsError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(SymbolsError::Runtime)?;
    crate::core::wait::block_on_for(
        &runtime,
        install_async(opts),
        crate::core::wait::WHOLE_COMMAND,
    )
    .map_err(|error| SymbolsError::Runtime(io::Error::new(io::ErrorKind::TimedOut, error)))?
}

pub async fn install_async(opts: InstallOptions) -> Result<InstallReport, SymbolsError> {
    let version = opts
        .version
        .clone()
        .unwrap_or_else(|| PKG_VERSION.to_string());
    let target = opts
        .target
        .clone()
        .unwrap_or_else(|| BUILD_TARGET.to_string());
    let prefix = resolved_prefix(opts.prefix.as_deref())?;
    let kind = ArchiveKind::for_target(&target);
    let url = asset_url(
        &version,
        &symbols_asset_name(SHIPPED_BINARIES[0], &version, &target),
    );

    // Lock-free fast path: avoids creating a lockfile when symbols are
    // already installed (the common steady-state).
    if !opts.force && all_sidecars_present(&prefix, kind) {
        return Ok(InstallReport {
            prefix,
            installed: Vec::new(),
            skipped_already_present: true,
            skipped_lock_busy: false,
            url,
            cache_hit: false,
        });
    }

    fs::create_dir_all(&prefix).map_err(|e| SymbolsError::Io {
        path: prefix.clone(),
        source: e,
    })?;

    // Cross-process lock so two concurrent zccache invocations don't both
    // download the same archive and race on extraction. The lock is an OS
    // advisory lock on the lockfile handle (fs2 -> LockFileEx on Windows,
    // fcntl on Unix); the kernel releases it when the File handle drops,
    // when the process exits cleanly, when it panics, or when it's killed
    // with SIGKILL / TerminateProcess. There is no stale-lockfile cleanup
    // needed.
    let lockfile_path = prefix.join(LOCK_FILENAME);
    let lockfile = open_lockfile(&lockfile_path)?;
    // Bound for the rest of this function: dropping it would release the
    // install lock while the install is still running.
    let lockfile_guard = acquire_exclusive(&lockfile, opts.lock_behavior)?;
    if lockfile_guard.is_none() {
        return Ok(InstallReport {
            prefix,
            installed: Vec::new(),
            skipped_already_present: false,
            skipped_lock_busy: true,
            url,
            cache_hit: false,
        });
    }

    // Re-check under the lock: another process may have completed the
    // install between our fast-path check and acquiring the lock.
    if !opts.force && all_sidecars_present(&prefix, kind) {
        return Ok(InstallReport {
            prefix,
            installed: Vec::new(),
            skipped_already_present: true,
            skipped_lock_busy: false,
            url,
            cache_hit: false,
        });
    }

    let (installed, url, cache_hit) =
        match install_symbols_archives(&version, &target, &prefix, opts.force).await {
            Ok(fetched) => (fetched.installed, fetched.url, fetched.cache_hit),
            // A release from before REL-009 has no `-symbols.tar.zst`
            // assets: fall back to its single `-debug` archive.
            Err(SymbolsError::HttpStatus { status: 404, .. }) => {
                let legacy_url = build_url(&version, &target, kind);
                let cache_path = archive_cache_path(&legacy_asset_name(&version, &target, kind));
                let (bytes, cache_hit) =
                    fetch_archive(&legacy_url, &cache_path, opts.force).await?;
                let installed = match kind {
                    ArchiveKind::WindowsPdb => extract_zip(&bytes, &prefix)?,
                    ArchiveKind::MacOsDsym | ArchiveKind::LinuxDwp => {
                        extract_targz(&bytes, &prefix)?
                    }
                };
                (installed, legacy_url, cache_hit)
            }
            Err(err) => return Err(err),
        };

    if installed.is_empty() {
        return Err(SymbolsError::EmptyArchive);
    }

    // The lock now lives on the guard, not on the `File` handle, so this
    // has to drop the guard: `lockfile` is borrowed until it does.
    drop(lockfile_guard);
    drop(lockfile);

    Ok(InstallReport {
        prefix,
        installed,
        skipped_already_present: false,
        skipped_lock_busy: false,
        url,
        cache_hit,
    })
}

/// Sidecars one install extracted, and where they came from.
struct Fetched {
    installed: Vec<NormalizedPath>,
    /// The (first) archive URL, reported back to the caller.
    url: String,
    /// Every archive came from the on-disk cache.
    cache_hit: bool,
}

/// REL-009 path: fetch and extract one `-symbols.tar.zst` per shipped
/// binary.
async fn install_symbols_archives(
    version: &str,
    target: &str,
    prefix: &Path,
    force: bool,
) -> Result<Fetched, SymbolsError> {
    let mut fetched = Fetched {
        installed: Vec::new(),
        url: String::new(),
        cache_hit: true,
    };
    for binary in SHIPPED_BINARIES {
        let asset = symbols_asset_name(binary, version, target);
        let url = asset_url(version, &asset);
        let (bytes, cache_hit) = fetch_archive(&url, &archive_cache_path(&asset), force).await?;
        fetched.cache_hit &= cache_hit;
        fetched.installed.extend(extract_tarzst(&bytes, prefix)?);
        if fetched.url.is_empty() {
            fetched.url = url;
        }
    }
    Ok(fetched)
}

/// Returns the bytes of the matching debug archive plus a flag indicating
/// whether they came from the on-disk archive cache rather than the network.
///
/// Cache layout: `<zccache cache dir>/symbols/<asset-filename>`. The asset
/// filename already encodes version + target, so two callers asking for the
/// same archive land on the same path. Writes use a same-directory tempfile
/// plus atomic rename, so a kill during download can't leave a partial file
/// that looks like a cache hit to the next caller.
async fn fetch_archive(
    url: &str,
    cache_path: &Path,
    force: bool,
) -> Result<(Vec<u8>, bool), SymbolsError> {
    if !force {
        if let Ok(bytes) = fs::read(cache_path) {
            if !bytes.is_empty() {
                return Ok((bytes, true));
            }
        }
    }

    use zccache_download::http::{self, HttpClient};

    let fetch_error = |source| SymbolsError::Fetch {
        url: url.to_string(),
        source,
    };
    // #1172: these archives are unpacked next to the running executable, and
    // the fetch carries no checksum, so the transport is the only integrity
    // guarantee there is. `RELEASE_BASE_URL` is already https; https-only makes
    // a redirect to http fail rather than silently downgrade.
    let client = HttpClient::new(
        concat!("zccache/", env!("CARGO_PKG_VERSION")),
        true,
        http::CONNECT_BUDGET,
    )
    .map_err(fetch_error)?;
    let response = client
        .get(url, http::TRANSFER)
        .send(&http::uncancelled())
        .await
        .map_err(fetch_error)?;
    if !response.status().is_success() {
        return Err(SymbolsError::HttpStatus {
            url: url.to_string(),
            status: response.status().as_u16(),
        });
    }
    let bytes = response.read_to_end().await.map_err(fetch_error)?;

    // Best-effort cache write: a permission or disk-full error here should
    // not fail the install — the bytes are already in memory and the caller
    // can extract them.
    if let Some(parent) = cache_path.parent() {
        if fs::create_dir_all(parent).is_ok() {
            let _ = write_atomically(cache_path, &mut io::Cursor::new(&bytes));
        }
    }

    Ok((bytes, false))
}

fn archive_cache_path(asset: &str) -> NormalizedPath {
    crate::core::config::symbols_cache_dir().join(asset)
}

fn open_lockfile(path: &Path) -> Result<File, SymbolsError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| SymbolsError::Io {
            path: NormalizedPath::new(path),
            source: e,
        })
}

/// Acquire the install lock. Returns the guard on success, `Ok(None)` only
/// when `SkipIfBusy` and another holder is present. Other errors propagate
/// as `SymbolsError::Io` so a permission problem surfaces clearly.
///
/// The guard is returned rather than a bool because the facade releases on
/// drop: a caller that discarded it would unlock immediately, which under
/// `fs2` could not happen because the lock lived on the handle itself.
fn acquire_exclusive(
    file: &File,
    behavior: LockBehavior,
) -> Result<Option<kernal_api::platform::fs::FileLock<'_>>, SymbolsError> {
    match behavior {
        LockBehavior::SkipIfBusy => match kernal_api::platform::fs::try_lock_exclusive(file) {
            Ok(guard) => Ok(Some(guard)),
            Err(err) if is_would_block(&err) => Ok(None),
            Err(err) => Err(SymbolsError::Io {
                path: NormalizedPath::new(LOCK_FILENAME),
                source: err,
            }),
        },
        LockBehavior::Wait => crate::core::wait::lock_exclusive_for(file, crate::core::wait::PROBE)
            .map(Some)
            .map_err(|err| SymbolsError::Io {
                path: NormalizedPath::new(LOCK_FILENAME),
                source: err,
            }),
    }
}

fn is_would_block(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy
    ) {
        return true;
    }
    // Windows: `LockFileEx` with `LOCKFILE_FAIL_IMMEDIATELY` returns
    // `ERROR_LOCK_VIOLATION (33)`, which std currently surfaces as
    // `ErrorKind::Uncategorized`. Treat it as "would block".
    if crate::platform::fs::replace::is_lock_contention(err) {
        return true;
    }
    false
}

#[allow(unknown_lints, ban_std_pathbuf)]
fn zip_entry_enclosed_name(
    entry: &zip::read::ZipFile<'_, io::Cursor<&[u8]>>,
) -> Option<NormalizedPath> {
    entry.enclosed_name().map(NormalizedPath::new)
}

/// Extract `.pdb` files from a zip into `prefix`. Strips the archive's
/// top-level directory (`zccache-vX.Y.Z-<target>-debug/`) so files land
/// directly next to the binaries. Each file is written via tempfile + rename
/// so an interrupted install can't leave a partial PDB that subsequent
/// `all_sidecars_present` checks would treat as complete.
fn extract_zip(bytes: &[u8], prefix: &Path) -> Result<Vec<NormalizedPath>, SymbolsError> {
    let prefix = NormalizedPath::new(prefix);
    let cursor = io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)?;
    let mut installed = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let Some(raw_name) = zip_entry_enclosed_name(&entry) else {
            continue;
        };
        // Keep only the trailing path component for PDB sidecars; debuggers
        // search by basename in the binary's directory.
        let leaf = match raw_name.file_name() {
            Some(n) => NormalizedPath::from(n),
            None => continue,
        };
        if !is_debug_sidecar(&leaf) {
            continue;
        }
        let dest = prefix.join(&leaf);
        write_atomically(&dest, &mut entry)?;
        installed.push(dest);
    }
    Ok(installed)
}

/// Write a single file via a same-directory tempfile + rename. On Windows
/// `NamedTempFile::persist` uses `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`
/// which is atomic for any concurrent reader.
fn write_atomically(dest: &Path, src: &mut dyn io::Read) -> Result<(), SymbolsError> {
    let parent = dest.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| SymbolsError::Io {
        path: NormalizedPath::new(parent),
        source: e,
    })?;
    io::copy(src, tmp.as_file_mut()).map_err(|e| SymbolsError::Io {
        path: NormalizedPath::new(tmp.path()),
        source: e,
    })?;
    tmp.persist(dest).map_err(|e| SymbolsError::Io {
        path: NormalizedPath::new(dest),
        source: e.error,
    })?;
    Ok(())
}

/// Extract `.dwp` files or `.dSYM` bundles from a gzip-compressed tarball.
fn extract_targz(bytes: &[u8], prefix: &Path) -> Result<Vec<NormalizedPath>, SymbolsError> {
    extract_tar(flate2::read::GzDecoder::new(io::Cursor::new(bytes)), prefix)
}

/// Extract a REL-009 `-symbols.tar.zst` archive.
fn extract_tarzst(bytes: &[u8], prefix: &Path) -> Result<Vec<NormalizedPath>, SymbolsError> {
    let decoder =
        ruzstd::StreamingDecoder::new(io::Cursor::new(bytes)).map_err(|e| SymbolsError::Io {
            path: NormalizedPath::new(prefix),
            source: io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
        })?;
    extract_tar(decoder, prefix)
}

fn extract_tar<R: io::Read>(reader: R, prefix: &Path) -> Result<Vec<NormalizedPath>, SymbolsError> {
    let prefix = NormalizedPath::new(prefix);
    let mut archive = tar::Archive::new(reader);
    let mut installed = Vec::new();
    for entry in archive.entries().map_err(|e| SymbolsError::Io {
        path: prefix.clone(),
        source: e,
    })? {
        let mut entry = entry.map_err(|e| SymbolsError::Io {
            path: prefix.clone(),
            source: e,
        })?;
        let raw_path = match entry.path() {
            Ok(p) => NormalizedPath::from(p),
            Err(_) => continue,
        };
        let components: Vec<_> = raw_path.components().collect();
        // The archive layout is `<root>/<sidecar...>`. Strip the top-level
        // wrapper directory so contents land directly under `prefix`.
        if components.len() < 2 {
            continue;
        }
        let inner = NormalizedPath::from_components(components[1..].iter().copied());
        // Filter: top-level sidecar entry must look like a debug file or
        // dSYM bundle root. Children of dSYM bundles are copied verbatim
        // once the bundle root is allowed through.
        let first_inner = match inner.components().next() {
            Some(c) => NormalizedPath::from(c.as_os_str()),
            None => continue,
        };
        if !is_debug_sidecar(&first_inner) {
            continue;
        }
        // #1172: a symlink or hardlink entry writes through to wherever its
        // target points, escaping `prefix` without any `..` in its own path.
        // The `is_dir()` check below would have sent one down the file branch
        // and unpacked it. Skip link entries entirely — symbol sidecars have
        // no legitimate use for them.
        if entry.header().entry_type().is_symlink() || entry.header().entry_type().is_hard_link() {
            continue;
        }
        // #1172: `prefix.join(&inner)` trusted archive-controlled components.
        // `is_debug_sidecar` gates only the FIRST component, so
        // `foo.dSYM/../../../evil` passed the filter and then escaped the
        // prefix. Reuse the same normalization the download-client extractor
        // has had all along rather than inventing a second policy.
        let Some(dest) = safe_symbol_join(&prefix, &inner) else {
            continue;
        };
        // Record each top-level sidecar once. The release archives list a
        // `.dSYM/` bundle root as its own directory entry; recording only
        // single-component file entries reported a macOS install as empty.
        let root = prefix.join(&first_inner);
        if !installed.contains(&root) {
            installed.push(root);
        }
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&dest).map_err(|e| SymbolsError::Io {
                path: dest.clone(),
                source: e,
            })?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| SymbolsError::Io {
                path: NormalizedPath::new(parent),
                source: e,
            })?;
        }
        entry.unpack(&dest).map_err(|e| SymbolsError::Io {
            path: dest.clone(),
            source: e,
        })?;
    }
    Ok(installed)
}

/// Join an archive-supplied relative path under `base`, or `None` if the entry
/// is not something that can safely land there.
///
/// #1172. Mirrors `download_client::artifact::archive::safe_join`: absolute
/// entries and any component that is not a plain name are refused, so the
/// result is always inside `base`. Returns `None` rather than an error because
/// symbol installation already skips entries it does not recognize — a hostile
/// entry is dropped on the same path as an uninteresting one.
fn safe_symbol_join(base: &Path, entry: &Path) -> Option<NormalizedPath> {
    if entry.is_absolute() {
        return None;
    }
    let mut parts = Vec::new();
    for component in entry.components() {
        match component {
            std::path::Component::Normal(_) => parts.push(component),
            std::path::Component::CurDir => {}
            // ParentDir, RootDir, Prefix — all escape or re-root.
            std::path::Component::Prefix(_)
            | std::path::Component::RootDir
            | std::path::Component::ParentDir => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(NormalizedPath::new(base).join(NormalizedPath::from_components(parts)))
}

fn is_debug_sidecar(leaf: &Path) -> bool {
    matches!(
        leaf.extension().and_then(|s| s.to_str()),
        Some("pdb" | "dwp" | "debug" | "dSYM")
    )
}

/// Called from `main()` when the auto-install env var is set. Best-effort:
/// any failure is reported to stderr so a transient network blip on
/// startup doesn't break the user's actual command. The fast-path (already
/// installed) is silent so the env var can stay set permanently without
/// adding noise to every invocation.
///
/// Concurrency model for compile-loop wrappers: this uses
/// `LockBehavior::SkipIfBusy` so when many zccache invocations start in
/// parallel only the first one downloads; the rest see the lock and return
/// immediately. Once the winner finishes, the next invocation takes the
/// silent fast path.
pub fn maybe_auto_install() {
    if zccache_core::config::EnvKey::ZccacheAutoInstallSymbols
        .get_os()
        .is_none_or(|v| v.is_empty())
    {
        return;
    }
    // Fast-path sidecar-presence check before reporting any activity, so a
    // permanently-set env var stays quiet once symbols are installed.
    let kind = ArchiveKind::for_target(BUILD_TARGET);
    if let Ok(prefix) = resolved_prefix(None) {
        if all_sidecars_present(&prefix, kind) {
            return;
        }
    }
    let opts = InstallOptions {
        lock_behavior: LockBehavior::SkipIfBusy,
        ..InstallOptions::default()
    };
    match install(opts) {
        Ok(report) if report.skipped_lock_busy => {
            // Another zccache is already installing — don't block this one's
            // actual command. The next invocation will see the result.
            eprintln!(
                "zccache: another process is installing debug sidecars in {}, skipping",
                report.prefix.display()
            );
        }
        Ok(report) if report.skipped_already_present => {
            // Race: another process completed between fast-path check and
            // post-lock re-check. Nothing more to do, stay quiet.
        }
        Ok(report) => {
            eprintln!(
                "zccache: installed {} debug sidecar(s) into {}",
                report.installed.len(),
                report.prefix.display()
            );
        }
        Err(err) => {
            eprintln!("zccache: debug symbol auto-install failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zccache_core::config::CommandEnvExt as _;

    #[test]
    fn archive_kind_for_target() {
        assert!(matches!(
            ArchiveKind::for_target("x86_64-pc-windows-msvc"),
            ArchiveKind::WindowsPdb
        ));
        assert!(matches!(
            ArchiveKind::for_target("aarch64-pc-windows-msvc"),
            ArchiveKind::WindowsPdb
        ));
        assert!(matches!(
            ArchiveKind::for_target("x86_64-apple-darwin"),
            ArchiveKind::MacOsDsym
        ));
        assert!(matches!(
            ArchiveKind::for_target("aarch64-unknown-linux-musl"),
            ArchiveKind::LinuxDwp
        ));
        assert!(matches!(
            ArchiveKind::for_target("x86_64-unknown-linux-gnu"),
            ArchiveKind::LinuxDwp
        ));
    }

    #[test]
    fn build_url_windows_uses_zip_and_v_prefix() {
        let url = build_url("1.6.0", "x86_64-pc-windows-msvc", ArchiveKind::WindowsPdb);
        assert_eq!(
            url,
            "https://github.com/zackees/zccache/releases/download/1.6.0/zccache-v1.6.0-x86_64-pc-windows-msvc-debug.zip"
        );
    }

    #[test]
    fn build_url_linux_uses_tar_gz() {
        let url = build_url("1.6.0", "x86_64-unknown-linux-musl", ArchiveKind::LinuxDwp);
        assert!(url.ends_with(".tar.gz"));
        assert!(url.contains("zccache-v1.6.0-x86_64-unknown-linux-musl-debug"));
    }

    #[test]
    fn sidecar_names_use_underscored_pdb_names_on_windows() {
        // Regression guard for zccache#276: rustc's MSVC PDB filename uses
        // the underscored crate name, not the [[bin]] name.
        assert_eq!(
            ArchiveKind::WindowsPdb.sidecar_names("zccache-fp"),
            vec!["zccache_fp.pdb".to_string()]
        );
        assert_eq!(
            ArchiveKind::WindowsPdb.sidecar_names("zccache"),
            vec!["zccache.pdb".to_string()]
        );
    }

    /// #2266: the release ships only `zccache` and `zccache-fp`; expecting a
    /// `zccache-daemon` sidecar made every install look incomplete forever.
    #[test]
    fn expected_sidecars_cover_only_shipped_binaries() {
        assert_eq!(SHIPPED_BINARIES, &["zccache", "zccache-fp"]);
        for kind in [
            ArchiveKind::WindowsPdb,
            ArchiveKind::MacOsDsym,
            ArchiveKind::LinuxDwp,
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            for binary in SHIPPED_BINARIES {
                let name = &kind.sidecar_names(binary)[0];
                fs::write(dir.path().join(name), b"stub").unwrap();
            }
            assert!(all_sidecars_present(dir.path(), kind), "{kind:?}");
        }
    }

    /// Releases before REL-009 shipped Linux `.dwp` files; an install from
    /// one of those must still count as complete.
    #[test]
    fn legacy_linux_dwp_sidecars_count_as_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("zccache.dwp"), b"stub").unwrap();
        fs::write(dir.path().join("zccache-fp.debug"), b"stub").unwrap();
        assert!(all_sidecars_present(dir.path(), ArchiveKind::LinuxDwp));
    }

    /// REL-009 asset name: `<name>-v<version>-<triple>-symbols.tar.zst`.
    #[test]
    fn symbols_asset_url_uses_rel_009_name() {
        assert_eq!(
            asset_url(
                "1.16.0",
                &symbols_asset_name("zccache-fp", "1.16.0", "x86_64-unknown-linux-musl")
            ),
            "https://github.com/zackees/zccache/releases/download/1.16.0/zccache-fp-v1.16.0-x86_64-unknown-linux-musl-symbols.tar.zst"
        );
    }

    /// A `-symbols.tar.zst` archive (`<root>/<sidecar>`) extracts its
    /// sidecar, including a `.dSYM` bundle, directly under the prefix.
    #[test]
    fn extract_tarzst_installs_sidecars_under_prefix() {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            // Real release archives list the bundle root as its own
            // directory entry before its children (1.15.25 macOS assets).
            let mut dir_header = tar::Header::new_gnu();
            dir_header.set_entry_type(tar::EntryType::Directory);
            dir_header.set_size(0);
            dir_header.set_mode(0o755);
            dir_header.set_cksum();
            builder
                .append_data(
                    &mut dir_header,
                    "zccache-v1.0.0-x86_64-apple-darwin-symbols/zccache.dSYM/",
                    io::empty(),
                )
                .unwrap();
            let entries: [(&str, &[u8]); 2] = [
                (
                    "zccache-v1.0.0-x86_64-apple-darwin-symbols/zccache.dSYM/Contents/Info.plist",
                    b"plist",
                ),
                (
                    "zccache-v1.0.0-x86_64-apple-darwin-symbols/README.md",
                    b"no",
                ),
            ];
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, path, data).unwrap();
            }
            builder.finish().unwrap();
        }
        // A single-segment zstd frame of one raw (stored) block: ruzstd 0.7
        // ships no encoder, and the decoder is what is under test.
        assert!(tar_bytes.len() < 128 * 1024);
        let mut compressed = vec![0x28, 0xB5, 0x2F, 0xFD, 0xA0];
        compressed.extend_from_slice(&(tar_bytes.len() as u32).to_le_bytes());
        let block_header = ((tar_bytes.len() as u32) << 3) | 1;
        compressed.extend_from_slice(&block_header.to_le_bytes()[..3]);
        compressed.extend_from_slice(&tar_bytes);
        let dir = tempfile::tempdir().expect("tempdir");
        let installed = extract_tarzst(&compressed, dir.path()).expect("extract");
        assert_eq!(installed, vec![dir.path().join("zccache.dSYM")]);
        assert_eq!(
            fs::read(dir.path().join("zccache.dSYM/Contents/Info.plist")).unwrap(),
            b"plist"
        );
        assert!(!dir.path().join("README.md").exists());
    }

    #[test]
    fn is_debug_sidecar_recognizes_extensions() {
        assert!(is_debug_sidecar(Path::new("zccache.pdb")));
        assert!(is_debug_sidecar(Path::new("zccache-daemon.dwp")));
        assert!(is_debug_sidecar(Path::new("zccache-fp.debug")));
        assert!(is_debug_sidecar(Path::new("zccache-fp.dSYM")));
        assert!(!is_debug_sidecar(Path::new("zccache.exe")));
        assert!(!is_debug_sidecar(Path::new("README.md")));
    }

    #[test]
    fn skips_install_when_sidecars_already_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        for binary in SHIPPED_BINARIES {
            let name = &ArchiveKind::WindowsPdb.sidecar_names(binary)[0];
            fs::write(dir.path().join(name), b"stub").unwrap();
        }
        assert!(all_sidecars_present(dir.path(), ArchiveKind::WindowsPdb));
    }

    #[test]
    fn detects_missing_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("zccache.pdb"), b"stub").unwrap();
        // missing fp
        assert!(!all_sidecars_present(dir.path(), ArchiveKind::WindowsPdb));
    }

    /// A second `try_lock_exclusive` while the first holder is alive must
    /// fail — the regression we'd be guarding against is a stale-flag
    /// implementation that lets two installers run concurrently.
    #[test]
    fn lockfile_blocks_second_try_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join(LOCK_FILENAME);
        let first = open_lockfile(&lock).expect("open lock 1");
        let _first_guard = acquire_exclusive(&first, LockBehavior::SkipIfBusy)
            .unwrap()
            .expect("first holder takes the lock");

        let second = open_lockfile(&lock).expect("open lock 2");
        assert!(
            acquire_exclusive(&second, LockBehavior::SkipIfBusy)
                .unwrap()
                .is_none(),
            "second process should have been told the lock is busy"
        );
    }

    /// When the holder drops the file handle (or the process dies — same
    /// kernel-level behavior), the lock must become available again
    /// without any cleanup step.
    #[test]
    fn lockfile_released_on_handle_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join(LOCK_FILENAME);

        {
            let first = open_lockfile(&lock).expect("open lock 1");
            let _first_guard = acquire_exclusive(&first, LockBehavior::SkipIfBusy)
                .unwrap()
                .expect("first holder takes the lock");
            // handle drops here — kernel releases the advisory lock.
        }

        let second = open_lockfile(&lock).expect("open lock 2");
        assert!(
            acquire_exclusive(&second, LockBehavior::SkipIfBusy)
                .unwrap()
                .is_some(),
            "lock should be free after first holder drops the handle"
        );
    }

    /// Atomic-write helper must materialize the destination file only after
    /// the source is fully copied. We assert via post-state, not timing —
    /// just confirm the destination has the right contents.
    #[test]
    fn write_atomically_persists_full_contents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("zccache.pdb");
        let mut src: &[u8] = b"PDB-payload";
        write_atomically(&dest, &mut src).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"PDB-payload");
    }

    /// The non-blocking path used by auto-install must not return
    /// `Ok(true)` when the lock is contended. Couples to
    /// `is_would_block` correctly mapping the platform error code.
    #[test]
    fn skip_if_busy_classifies_contended_lock_as_skip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join(LOCK_FILENAME);
        let holder = open_lockfile(&lock).unwrap();
        let _holder_guard = acquire_exclusive(&holder, LockBehavior::SkipIfBusy)
            .unwrap()
            .expect("holder takes the lock");

        let challenger = open_lockfile(&lock).unwrap();
        let got = acquire_exclusive(&challenger, LockBehavior::SkipIfBusy).unwrap();
        assert!(got.is_none(), "challenger must see SkipIfBusy -> Ok(None)");
    }

    /// The archive cache lives under the configured `default_cache_dir`
    /// (overridable via `ZCCACHE_CACHE_DIR`), never daemon-owned state or
    /// `$TMPDIR`. This is the invariant that the `ban_unrooted_tempdir`
    /// dylint enforces from the other direction.
    #[test]
    fn archive_cache_path_is_under_zccache_cache_dir() {
        if zccache_core::config::EnvKey::ZccacheTestSymbolsNamespaceChild
            .get_os()
            .is_some()
        {
            let path = archive_cache_path(&legacy_asset_name(
                "1.6.0",
                "x86_64-pc-windows-msvc",
                ArchiveKind::WindowsPdb,
            ));
            let expected_leaf = "zccache-v1.6.0-x86_64-pc-windows-msvc-debug.zip";
            assert_eq!(
                path.file_name().and_then(|s| s.to_str()),
                Some(expected_leaf)
            );

            let expected_dir = crate::core::config::default_cache_dir().join("symbols");
            assert_eq!(
                path.parent(),
                Some(expected_dir.as_path()),
                "shared symbols cache must not move below daemon-owned state",
            );
            return;
        }

        // `ZCCACHE_DAEMON_NAMESPACE` is process-global and other tests run in
        // parallel, so exercise the real environment-dependent resolver in an
        // isolated copy of this test process.
        let temp = tempfile::tempdir().expect("tempdir");
        let output = std::process::Command::new(std::env::current_exe().expect("current test exe"))
            .arg("cli::symbols::tests::archive_cache_path_is_under_zccache_cache_dir")
            .arg("--exact")
            .arg("--nocapture")
            .env_key(
                zccache_core::config::EnvKey::ZccacheTestSymbolsNamespaceChild,
                "1",
            )
            .env_key(zccache_core::config::EnvKey::ZccacheCacheDir, temp.path())
            .env_key(
                zccache_core::config::EnvKey::ZccacheDaemonNamespace,
                "dev-binary-hash",
            )
            .env_remove_key(zccache_core::config::EnvKey::ZccacheColocate)
            .output()
            .expect("spawn isolated symbols cache path test");
        assert!(
            output.status.success(),
            "isolated symbols cache path test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn archive_cache_path_has_expected_filename() {
        let path = archive_cache_path(&legacy_asset_name(
            "1.6.0",
            "x86_64-pc-windows-msvc",
            ArchiveKind::WindowsPdb,
        ));
        let expected_leaf = "zccache-v1.6.0-x86_64-pc-windows-msvc-debug.zip";
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some(expected_leaf)
        );

        let parent = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str());
        assert_eq!(parent, Some("symbols"));
    }

    /// #1172: `prefix.join(&inner)` trusted archive-controlled path
    /// components. `is_debug_sidecar` gates only the first one, so an entry
    /// like `foo.dSYM/../../../evil` passed the filter and then wrote outside
    /// the symbols directory. Symbol archives are fetched over the network
    /// with no checksum, so this was a reachable write primitive, not a
    /// theoretical one.
    #[test]
    fn archive_entries_cannot_escape_the_symbols_prefix() {
        let base = Path::new("/symbols/v1");

        for escape in ["foo.dSYM/../../../evil", "..", "../evil", "foo.dSYM/../.."] {
            assert!(
                safe_symbol_join(base, Path::new(escape)).is_none(),
                "entry {escape:?} must be refused, not joined"
            );
        }
    }

    /// An absolute entry re-roots the join and lands wherever it says.
    #[test]
    fn absolute_archive_entries_are_refused() {
        let base = Path::new("/symbols/v1");
        let absolute = if crate::platform::host::is_windows() {
            r"C:\Windows\System32\evil.pdb"
        } else {
            "/etc/evil.pdb"
        };
        assert!(safe_symbol_join(base, Path::new(absolute)).is_none());
    }

    /// The guard must not break the entries the installer actually needs —
    /// a rejection-only test would pass with a function that refuses
    /// everything.
    #[test]
    fn ordinary_sidecar_entries_still_join_under_the_prefix() {
        let base = Path::new("/symbols/v1");

        let flat = safe_symbol_join(base, Path::new("zccache.pdb")).expect("plain entry allowed");
        assert_eq!(flat, base.join("zccache.pdb"));

        let nested = safe_symbol_join(base, Path::new("zccache.dSYM/Contents/Info.plist"))
            .expect("dSYM bundle child allowed");
        assert_eq!(nested, base.join("zccache.dSYM/Contents/Info.plist"));

        // `./` is noise, not an escape.
        let cur_dir =
            safe_symbol_join(base, Path::new("./zccache.pdb")).expect("CurDir is normalized away");
        assert_eq!(cur_dir, base.join("zccache.pdb"));
    }

    #[test]
    fn an_empty_entry_is_refused_rather_than_returning_the_prefix() {
        assert!(safe_symbol_join(Path::new("/symbols/v1"), Path::new("")).is_none());
    }
}

//! Cross-platform path utilities.
//!
//! Handles path normalization, case sensitivity, and platform differences.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A normalized, platform-aware path representation.
///
/// On case-insensitive filesystems (Windows, default macOS), paths are
/// stored in a canonical form for consistent cache keying.
///
/// Issue #652: internal storage is `Arc<Path>` + `Arc<str>` so
/// `Clone` is two atomic refcount bumps rather than two heap
/// allocations. The compile cache stores millions of these in
/// long-running daemons; the cold-miss path alone clones ~600 per
/// 600-header C++ TU (see #605 iter T3 / #652 background).
#[derive(Debug, Clone)]
pub struct NormalizedPath {
    /// The original path, normalized but preserving original casing.
    path: Arc<Path>,
    /// Pre-computed `normalize_for_key` result. Always populated post-#575
    /// so `Hash`/`Ord`/`PartialEq` can compare on the cached bytes instead
    /// of re-running `normalize_for_key` (which allocates a `String` per
    /// call) on every operation. The field was previously called
    /// `case_key` and was populated only on Windows/macOS; on Linux it
    /// was `None`. That left every DashMap lookup paying 2–4
    /// `normalize_for_key` allocations per hit, capping the realizable
    /// speedup of the #553 path_key_cache.
    key: Arc<str>,
}

impl PartialEq for NormalizedPath {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl PartialEq<PathBuf> for NormalizedPath {
    fn eq(&self, other: &PathBuf) -> bool {
        self == &Self::new(other)
    }
}

impl PartialEq<NormalizedPath> for PathBuf {
    fn eq(&self, other: &NormalizedPath) -> bool {
        other == self
    }
}

impl PartialEq<Path> for NormalizedPath {
    fn eq(&self, other: &Path) -> bool {
        self == &Self::new(other)
    }
}

impl PartialEq<&Path> for NormalizedPath {
    fn eq(&self, other: &&Path) -> bool {
        self == *other
    }
}

impl PartialEq<NormalizedPath> for Path {
    fn eq(&self, other: &NormalizedPath) -> bool {
        other == self
    }
}

impl PartialEq<&NormalizedPath> for Path {
    fn eq(&self, other: &&NormalizedPath) -> bool {
        *other == self
    }
}

impl PartialEq<&PathBuf> for NormalizedPath {
    fn eq(&self, other: &&PathBuf) -> bool {
        self == *other
    }
}

impl PartialEq<&NormalizedPath> for PathBuf {
    fn eq(&self, other: &&NormalizedPath) -> bool {
        *other == self
    }
}

impl Eq for NormalizedPath {}

impl Hash for NormalizedPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
    }
}

impl PartialOrd for NormalizedPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for NormalizedPath {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

impl Default for NormalizedPath {
    fn default() -> Self {
        Self::new("")
    }
}

impl FromStr for NormalizedPath {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(s))
    }
}

impl NormalizedPath {
    /// Create a new normalized path.
    ///
    /// Issue #575: precompute the `normalize_for_key` result and store
    /// it inside the struct. Subsequent `Hash`/`Ord`/`PartialEq`
    /// operations compare on the cached bytes — no per-operation
    /// allocation. Previously the field was only populated on
    /// Windows/macOS for case-folded comparison; the Hash/Ord/Eq impls
    /// ignored it and re-ran `normalize_for_key` unconditionally.
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = normalize_raw(path.as_ref());
        let key: Arc<str> = Arc::from(normalize_for_key(&path));
        let path: Arc<Path> = Arc::from(path);
        Self { path, key }
    }

    /// Construct a normalized path from path components without exposing a raw
    /// `PathBuf` to callers.
    #[must_use]
    pub fn from_components<'a>(components: impl IntoIterator<Item = Component<'a>>) -> Self {
        let mut buf = PathBuf::new();
        for component in components {
            buf.push(component.as_os_str());
        }
        Self::new(buf)
    }

    /// Returns the current working directory as a [`NormalizedPath`].
    pub fn current_dir() -> std::io::Result<Self> {
        std::env::current_dir().map(Self::new)
    }

    /// Returns the path of the current running executable as a [`NormalizedPath`].
    pub fn current_exe() -> std::io::Result<Self> {
        std::env::current_exe().map(Self::new)
    }

    /// Returns the current executable image path from `kernal-api` as a [`NormalizedPath`].
    pub fn current_image() -> std::io::Result<Self> {
        kernal_api::platform::executable::current_image().map(Self::new)
    }

    /// Canonicalizes `path` on the filesystem and returns a [`NormalizedPath`].
    pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<Self> {
        std::fs::canonicalize(path).map(Self::new)
    }

    /// Reads the target of a symbolic link and returns it as a [`NormalizedPath`].
    pub fn read_link(path: impl AsRef<Path>) -> std::io::Result<Self> {
        std::fs::read_link(path).map(Self::new)
    }

    /// Converts a [`std::fs::DirEntry`] path into a [`NormalizedPath`].
    #[must_use]
    pub fn from_dir_entry(entry: &std::fs::DirEntry) -> Self {
        Self::new(entry.path())
    }

    /// Converts a `kernal_api` native call path into a [`NormalizedPath`].
    pub fn native_call_path(path: impl AsRef<Path>) -> std::io::Result<Self> {
        kernal_api::platform::fs::native_call_path(path.as_ref()).map(Self::new)
    }

    /// Starts a `kernal_api` directory walk rooted at `root`.
    #[must_use]
    pub fn directory_walk(root: impl AsRef<Path>) -> kernal_api::platform::fs::DirectoryWalk {
        kernal_api::platform::fs::DirectoryWalk::new(root.as_ref().to_path_buf())
    }

    /// Splits a `PATH`-style list into normalized directories.
    #[must_use]
    pub fn split_search_path(list: &OsStr) -> Vec<Self> {
        std::env::split_paths(list).map(Self::new).collect()
    }

    /// Splits a `PATH`-style list, keeping each entry's exact spelling so the
    /// list can be joined again unchanged.
    #[must_use]
    pub fn split_search_path_exact(list: &OsStr) -> Vec<OsString> {
        std::env::split_paths(list)
            .map(PathBuf::into_os_string)
            .collect()
    }

    /// Finds an executable on `PATH`.
    #[must_use]
    pub fn find_on_path(name: &OsStr) -> Option<Self> {
        kernal_api::platform::executable::find_on_path(name).map(Self::new)
    }

    /// Calls a foreign function that returns raw paths and normalizes the
    /// result, so the raw value never leaves this module. Pass the function
    /// itself, not a closure around it.
    pub fn from_call<R: ForeignPaths>(call: impl FnOnce() -> R) -> R::Normalized {
        call().normalized()
    }

    /// [`Self::from_call`] for a function or method of one argument.
    pub fn from_call1<A, R: ForeignPaths>(a: A, call: impl FnOnce(A) -> R) -> R::Normalized {
        call(a).normalized()
    }

    /// [`Self::from_call`] for a function or method of two arguments.
    pub fn from_call2<A, B, R: ForeignPaths>(
        a: A,
        b: B,
        call: impl FnOnce(A, B) -> R,
    ) -> R::Normalized {
        call(a, b).normalized()
    }

    /// Normalizes `path` without changing which file it names.
    ///
    /// Lexical normalization turns `link/../file` into `file`, but the
    /// filesystem resolves `..` from the link's *target*. When `path` has a
    /// parent component its directory is therefore resolved on disk first. The
    /// last component is never followed, so a proxy symlink keeps its name.
    #[must_use]
    pub fn naming_same_file(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        if path.components().any(|part| part == Component::ParentDir) {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                if let Ok(parent) = std::fs::canonicalize(named_or_current(parent)) {
                    return Self::new(strip_verbatim_prefix_raw(&parent)).join(name);
                }
            }
        }
        Self::new(path)
    }

    /// Normalizes a path a user typed, without changing which file it names.
    ///
    /// Each `..` is checked on disk, and the lexical spelling is kept unless
    /// it names another directory, so ordinary paths (and keys derived from
    /// them) are spelled exactly as [`Self::new`] spells them. Unlike
    /// [`Self::naming_same_file`] this covers a trailing `..` and a tail that
    /// does not exist yet, and turns `.` into the current directory rather
    /// than the empty path. A `..` that cannot be resolved stays lexical.
    #[must_use]
    pub fn from_user_path(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        let mut named = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir
                    if matches!(named.components().next_back(), Some(Component::Normal(_))) =>
                {
                    // Let the OS resolve `..`: Windows does it lexically.
                    let on_disk = std::fs::canonicalize(named.join(component));
                    named.pop();
                    if let Ok(on_disk) = on_disk {
                        let lexical = std::fs::canonicalize(named_or_current(&named));
                        if !lexical.is_ok_and(|lexical| lexical == on_disk) {
                            named = strip_verbatim_prefix_raw(&on_disk);
                        }
                    }
                }
                Component::Prefix(_)
                | Component::RootDir
                | Component::ParentDir
                | Component::Normal(_) => named.push(component),
            }
        }
        if named.as_os_str().is_empty() && !path.as_os_str().is_empty() {
            return Self::current_dir().unwrap_or_default();
        }
        Self::new(named)
    }

    /// Returns the underlying path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    /// Returns the comparison key (normalize_for_key result). Always
    /// populated post-#575 — case-folded on case-insensitive platforms,
    /// the slash-normalized canonical string elsewhere.
    #[must_use]
    pub fn case_key(&self) -> Option<&str> {
        Some(&self.key)
    }

    /// Convert back to an owned normalized `PathBuf`.
    ///
    /// Post-#652 the inner storage is `Arc<Path>`, so this allocates
    /// a fresh `PathBuf` (it is no longer a free move). Prefer
    /// `as_path()` when a borrow suffices.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.path.to_path_buf()
    }

    /// Join a path segment onto this normalized path.
    #[must_use]
    pub fn join(&self, path: impl AsRef<Path>) -> Self {
        Self::new(self.path.join(path))
    }

    /// Return a new [`NormalizedPath`] with the file extension replaced.
    ///
    /// Inherent so callers never fall through `Deref<Target = Path>` into a
    /// raw `PathBuf`.
    #[must_use]
    pub fn with_extension(&self, extension: impl AsRef<OsStr>) -> Self {
        Self::new(self.path.with_extension(extension))
    }

    /// Return a new [`NormalizedPath`] with an additional extension appended.
    #[must_use]
    pub fn with_added_extension(&self, extension: impl AsRef<OsStr>) -> Self {
        Self::new(self.path.with_added_extension(extension))
    }

    /// Return a new [`NormalizedPath`] with the final file name replaced.
    ///
    /// Inherent so callers never fall through `Deref<Target = Path>` into a
    /// raw `PathBuf`.
    #[must_use]
    pub fn with_file_name(&self, file_name: impl AsRef<OsStr>) -> Self {
        Self::new(self.path.with_file_name(file_name))
    }

    /// Return a new [`NormalizedPath`] with `suffix` appended directly to the
    /// underlying OS string (e.g. `foo.log` -> `foo.log.1`).
    #[must_use]
    pub fn with_appended_os_str(&self, suffix: impl AsRef<OsStr>) -> Self {
        let mut os = self.path.as_os_str().to_os_string();
        os.push(suffix);
        Self::new(os)
    }

    /// Return the parent directory as an owned [`NormalizedPath`], if any.
    #[must_use]
    pub fn parent_normalized(&self) -> Option<Self> {
        self.path.parent().map(Self::new)
    }

    /// Return whether this path is contained beneath `base`, using the same
    /// platform-aware representation as equality and hashing.
    ///
    /// `Path::starts_with` compares the stored spelling directly. That is not
    /// sufficient for a `NormalizedPath`: Windows canonicalization can add an
    /// extended-length prefix, and Windows/macOS paths can differ only in
    /// casing while still naming the same location. Parsing the normalized
    /// keys back into paths preserves component boundaries, avoiding ordinary
    /// string-prefix false positives such as `/include2` beneath `/include`.
    #[must_use]
    pub fn starts_with(&self, base: impl AsRef<Path>) -> bool {
        let base = Self::new(base);
        Path::new(self.key.as_ref()).starts_with(Path::new(base.key.as_ref()))
    }

    /// Remove a normalized component prefix from this path.
    ///
    /// This is deliberately inherent rather than relying on `Deref<Path>`:
    /// the latter silently selects `Path::strip_prefix`, which compares the
    /// original spelling and can disagree with this type's case and extended
    /// Windows-prefix normalization.
    pub fn strip_prefix(
        &self,
        base: impl AsRef<Path>,
    ) -> Result<&Path, std::path::StripPrefixError> {
        let base = Self::new(base);
        Path::new(self.key.as_ref()).strip_prefix(Path::new(base.key.as_ref()))
    }
}

/// Results of foreign calls that carry raw paths; see
/// [`NormalizedPath::from_call`].
pub trait ForeignPaths {
    /// The same result with every path normalized.
    type Normalized;

    /// Normalizes every path in the result.
    fn normalized(self) -> Self::Normalized;
}

impl ForeignPaths for PathBuf {
    type Normalized = NormalizedPath;

    fn normalized(self) -> NormalizedPath {
        NormalizedPath::new(self)
    }
}

impl ForeignPaths for Option<PathBuf> {
    type Normalized = Option<NormalizedPath>;

    fn normalized(self) -> Self::Normalized {
        self.map(NormalizedPath::new)
    }
}

impl<E> ForeignPaths for Result<PathBuf, E> {
    type Normalized = Result<NormalizedPath, E>;

    fn normalized(self) -> Self::Normalized {
        self.map(NormalizedPath::new)
    }
}

impl ForeignPaths for &[PathBuf] {
    type Normalized = Vec<NormalizedPath>;

    fn normalized(self) -> Self::Normalized {
        self.iter().map(NormalizedPath::new).collect()
    }
}

/// Runs `read` on `path` resolved against `base`, spelled exactly as given.
///
/// [`NormalizedPath::join`] collapses `..` lexically, which names a different
/// file when the component before it is a symlink, and respells separators on
/// Windows. Use this wherever the compiler or the filesystem interprets the
/// original spelling.
pub fn with_exact_join<R>(
    base: impl AsRef<Path>,
    path: impl AsRef<Path>,
    read: impl FnOnce(&Path) -> R,
) -> R {
    read(&base.as_ref().join(path))
}

/// The recorded and observed executables of a daemon identity mismatch, in
/// their exact spelling.
#[must_use]
pub fn executable_path_mismatch(
    error: &kernal_api::daemon_identity::DaemonVerifyError,
) -> Option<(&Path, &Path)> {
    if let kernal_api::daemon_identity::DaemonVerifyError::ExecutablePathMismatch {
        expected,
        actual,
        ..
    } = error
    {
        Some((expected, actual))
    } else {
        None
    }
}

impl AsRef<Path> for NormalizedPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl AsRef<OsStr> for NormalizedPath {
    fn as_ref(&self) -> &OsStr {
        self.as_path().as_os_str()
    }
}

impl Deref for NormalizedPath {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        self.as_path()
    }
}

impl From<PathBuf> for NormalizedPath {
    fn from(path: PathBuf) -> Self {
        Self::new(path)
    }
}

impl From<&PathBuf> for NormalizedPath {
    fn from(path: &PathBuf) -> Self {
        Self::new(path)
    }
}

impl From<&Path> for NormalizedPath {
    fn from(path: &Path) -> Self {
        Self::new(path)
    }
}

impl From<String> for NormalizedPath {
    fn from(path: String) -> Self {
        Self::new(path)
    }
}

impl From<&str> for NormalizedPath {
    fn from(path: &str) -> Self {
        Self::new(path)
    }
}

impl From<&String> for NormalizedPath {
    fn from(path: &String) -> Self {
        Self::new(path)
    }
}

impl From<OsString> for NormalizedPath {
    fn from(path: OsString) -> Self {
        Self::new(path)
    }
}

impl From<&OsStr> for NormalizedPath {
    fn from(path: &OsStr) -> Self {
        Self::new(path)
    }
}

impl From<Cow<'_, Path>> for NormalizedPath {
    fn from(path: Cow<'_, Path>) -> Self {
        Self::new(path.as_ref())
    }
}

impl From<Box<Path>> for NormalizedPath {
    fn from(path: Box<Path>) -> Self {
        Self::new(path.as_ref())
    }
}

impl From<Arc<Path>> for NormalizedPath {
    fn from(path: Arc<Path>) -> Self {
        Self::new(path.as_ref())
    }
}

impl Serialize for NormalizedPath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.path.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for NormalizedPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        PathBuf::deserialize(deserializer).map(Self::new)
    }
}

/// Normalize a path by resolving `.` and `..` components without
/// touching the filesystem (no symlink resolution).
///
/// This is intentionally not `canonicalize()` --- we avoid filesystem
/// access and symlink resolution for performance and determinism.
#[must_use]
pub fn normalize(path: &Path) -> NormalizedPath {
    NormalizedPath::new(path)
}

/// The empty relative path names the current directory.
fn named_or_current(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

fn normalize_raw(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if let Some(Component::Normal(_)) = components.last() {
                    components.pop();
                } else {
                    components.push(component);
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                components.push(component)
            }
        }
    }
    components.iter().collect()
}

/// Normalize a path into a stable string key for hashing and comparisons.
///
/// This is the shared representation for path-based cache keys. It avoids
/// filesystem access, strips Windows extended-length prefixes, normalizes
/// separators, and folds case on case-insensitive platforms.
#[must_use]
pub fn normalize_for_key(path: &Path) -> String {
    let normalized = normalize_raw(path);
    if crate::host::is_linux() {
        // Issue #550: zero-copy `OsString::into_string()` when the path is
        // valid UTF-8 (always true for the C/C++ headers in the hot
        // `compute_artifact_key` loop). Falls back to lossy conversion if
        // not — preserves prior `to_string_lossy().into_owned()` behavior.
        // Saves one `String` allocation per call on Linux (~500 alloc/dealloc
        // pairs per cpp-inline cold compile of `<iostream>`-bearing files).
        normalized
            .into_os_string()
            .into_string()
            .unwrap_or_else(|os| os.to_string_lossy().into_owned())
    } else {
        let stripped = strip_verbatim_prefix_raw(&normalized);
        case_fold(&stripped).to_string_lossy().into_owned()
    }
}

/// Longest Unix socket path every supported host accepts: `sun_path` holds 104
/// bytes on macOS and 108 on Linux. Longer endpoints need a compact path.
pub const PORTABLE_SOCKET_PATH_MAX: usize = 100;

/// Return a compact, stable identifier for a path.
///
/// This is intended for filesystem-derived runtime names such as Windows named
/// pipes where the full normalized path may be too long or contain invalid
/// characters. It is not a cryptographic digest.
#[must_use]
pub fn stable_path_id(path: &Path) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    let key = normalize_for_key(path);
    let mut hash = FNV_OFFSET;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("{hash:016x}")
}

/// Convert an MSYS2/Git Bash style path to a native Windows path.
///
/// `/c/Users/foo` → `C:\Users\foo`
///
/// On non-Windows platforms, returns the input unchanged.
/// On Windows, only converts paths matching the MSYS pattern `/<letter>/...`.
/// Already-native paths (e.g., `C:\...`) pass through unchanged.
#[must_use]
pub fn normalize_msys_path(path: &str) -> String {
    match from_msys(Path::new(path)) {
        Some(converted) => {
            let mut text = converted.to_string_lossy().into_owned();
            // `from_msys` renders the bare-drive form (`/c`) as `C:\`; the
            // historical contract here is `C:` — a drive-relative path.
            if path.len() == 2 {
                text.pop();
            }
            text
        }
        None => path.to_string(),
    }
}

/// Preserve zccache's Windows verbatim-prefix cache-key convention.
#[must_use]
pub fn strip_verbatim_prefix(path: &Path) -> NormalizedPath {
    NormalizedPath::new(strip_verbatim_prefix_raw(path))
}

fn strip_verbatim_prefix_raw(path: &Path) -> PathBuf {
    if !crate::host::is_windows() {
        return path.to_path_buf();
    }
    let text = path.to_string_lossy();
    if let Some(stripped) = text.strip_prefix(r"\\?\") {
        let stripped = if let Some(unc) = stripped.strip_prefix("UNC\\") {
            format!(r"\\{unc}")
        } else {
            stripped.to_string()
        };
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// Resolve a compiler path whose leading native root separator was omitted.
/// Windows drive-relative paths are deliberately ambiguous and return `None`.
#[must_use]
pub fn system_root_candidate(path: &Path) -> Option<NormalizedPath> {
    match kernal_api::platform::host::process_target().os {
        "linux" | "macos" => Some(NormalizedPath::new("/").join(path)),
        _ => None,
    }
}

/// Preserve zccache's target-selected lexical cache-key case convention.
fn case_fold(path: &Path) -> PathBuf {
    match kernal_api::platform::host::process_target().os {
        "windows" => PathBuf::from(
            path.to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase(),
        ),
        "macos" => PathBuf::from(path.to_string_lossy().to_lowercase()),
        _ => path.to_path_buf(),
    }
}

/// Preserve the product's MSYS spelling conversion for Windows cache inputs.
fn from_msys(path: &Path) -> Option<PathBuf> {
    if !crate::host::is_windows() {
        return None;
    }
    let text = path.to_str()?;
    let rest = text.strip_prefix('/')?;
    let mut chars = rest.chars();
    let drive = chars.next()?.to_ascii_uppercase();
    let remainder: String = chars.collect();
    if remainder.is_empty() {
        Some(PathBuf::from(format!("{drive}:\\")))
    } else {
        remainder
            .strip_prefix('/')
            .map(|rest| PathBuf::from(format!("{drive}:\\{}", rest.replace('/', "\\"))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_starts_with_preserves_component_boundaries() {
        let path = NormalizedPath::new("/sdk/include/vector");
        assert!(path.starts_with("/sdk/include"));
        assert!(!path.starts_with("/sdk/inc"));
    }

    #[test]
    fn normalized_strip_prefix_preserves_component_boundaries() {
        let path = NormalizedPath::new("/sdk/include/vector");
        assert_eq!(path.strip_prefix("/sdk/include"), Ok(Path::new("vector")));
        assert!(path.strip_prefix("/sdk/inc").is_err());
    }

    #[test]
    fn normalized_strip_prefix_normalizes_dot_components() {
        let path = NormalizedPath::new("/sdk/include/../include/vector");
        assert_eq!(path.strip_prefix("/sdk/./include"), Ok(Path::new("vector")));
    }

    #[test]
    fn normalized_starts_with_accepts_extended_prefix_and_case_variants() {
        if !crate::host::is_windows() {
            return;
        }
        let path = NormalizedPath::new(r"C:\Users\Builder\include\vector");
        assert!(path.starts_with(r"\\?\c:\users\BUILDER\include"));
        assert_eq!(
            path.strip_prefix(r"\\?\c:\users\BUILDER\include"),
            Ok(Path::new("vector"))
        );
    }

    #[test]
    fn normalized_starts_with_accepts_macos_case_variants() {
        if !crate::host::is_macos() {
            return;
        }
        let path = NormalizedPath::new("/private/var/folders/T/include/vector");
        assert!(path.starts_with("/PRIVATE/VAR/FOLDERS/t/include"));
        assert_eq!(
            path.strip_prefix("/PRIVATE/VAR/FOLDERS/t/include"),
            Ok(Path::new("vector"))
        );
    }

    #[test]
    fn normalize_removes_dot() {
        let p = normalize(Path::new("a/./b/c"));
        assert_eq!(p, PathBuf::from("a/b/c"));
    }

    #[test]
    fn normalize_resolves_dotdot() {
        let p = normalize(Path::new("a/b/../c"));
        assert_eq!(p, PathBuf::from("a/c"));
    }

    #[test]
    fn normalize_for_key_windows_equivalent_spellings_match() {
        if !crate::host::is_windows() {
            return;
        }
        let a = normalize_for_key(Path::new(r"\\?\C:\Work\src\..\src\main.cpp"));
        let b = normalize_for_key(Path::new("c:/work/src/main.cpp"));
        assert_eq!(a, b);
    }

    #[test]
    fn msys_path_drive_letter() {
        let result = normalize_msys_path("/c/Users/foo/bar");
        if crate::host::is_windows() {
            assert_eq!(result, r"C:\Users\foo\bar");
        } else {
            assert_eq!(result, "/c/Users/foo/bar");
        }
    }

    #[test]
    fn msys_path_uppercase_drive() {
        let result = normalize_msys_path("/D/project/build");
        if crate::host::is_windows() {
            assert_eq!(result, r"D:\project\build");
        } else {
            assert_eq!(result, "/D/project/build");
        }
    }

    #[test]
    fn msys_path_bare_drive() {
        let result = normalize_msys_path("/c");
        if crate::host::is_windows() {
            assert_eq!(result, "C:");
        } else {
            assert_eq!(result, "/c");
        }
    }

    #[test]
    fn native_windows_path_unchanged() {
        let result = normalize_msys_path(r"C:\Users\foo\bar");
        assert_eq!(result, r"C:\Users\foo\bar");
    }

    #[test]
    fn relative_path_unchanged() {
        let result = normalize_msys_path("relative/path");
        assert_eq!(result, "relative/path");
    }

    #[test]
    fn empty_path_unchanged() {
        let result = normalize_msys_path("");
        assert_eq!(result, "");
    }

    #[test]
    fn unix_absolute_path_not_drive() {
        // /usr/bin/gcc — bytes[2] is 's', not '/', so NOT a drive letter path
        let result = normalize_msys_path("/usr/bin/gcc");
        assert_eq!(result, "/usr/bin/gcc");
    }

    #[test]
    fn stable_path_id_is_compact_and_deterministic() {
        let path = Path::new("a/./b/../cache");
        assert_eq!(stable_path_id(path), stable_path_id(path));
        assert_eq!(stable_path_id(path).len(), 16);
    }

    /// Issue #575: `NormalizedPath` caches its `normalize_for_key`
    /// result internally so `Hash`/`Ord`/`PartialEq` don't allocate
    /// on every call. Two equal NormalizedPaths must hash to the
    /// same value, and two different NormalizedPaths must not — the
    /// cached `key` field is the equivalence-class identifier.
    #[test]
    fn normalized_path_hash_uses_cached_key() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::Hash;

        let a = NormalizedPath::new("/usr/include/c++/13/iostream");
        let b = NormalizedPath::new("/usr/include/c++/13/iostream");
        let c = NormalizedPath::new("/usr/include/c++/13/string");

        // Hash stability across calls.
        let mut h1 = DefaultHasher::new();
        a.hash(&mut h1);
        let mut h2 = DefaultHasher::new();
        b.hash(&mut h2);
        assert_eq!(
            h1.finish(),
            h2.finish(),
            "equal NormalizedPaths must hash identically"
        );

        let mut h3 = DefaultHasher::new();
        c.hash(&mut h3);
        assert_ne!(
            h1.finish(),
            h3.finish(),
            "different NormalizedPaths must hash differently (cached key drives Hash)",
        );
    }

    /// Issue #652: internal storage uses `Arc<Path>` + `Arc<str>` so
    /// `Clone` is an atomic refcount bump, not a heap allocation.
    /// 600 clones of a long path should complete well under 1ms even
    /// on the slowest CI host. Pre-#652 (`PathBuf` + `String`) this
    /// loop allocated 1,200 heap blocks per iteration — the budget
    /// below would have been blown by an order of magnitude.
    #[test]
    fn normalized_path_clone_is_cheap_post_arc_intern() {
        use std::time::Instant;

        let p = NormalizedPath::new(
            "/usr/include/c++/13/bits/stl_algobase.h/long/path/segment/for/realism",
        );
        let start = Instant::now();
        let mut sink: Vec<NormalizedPath> = Vec::with_capacity(600);
        for _ in 0..600 {
            sink.push(p.clone());
        }
        let elapsed = start.elapsed();
        // Generous budget to keep CI green under load; the goal is
        // catching a regression to per-clone heap allocation, not a
        // tight benchmark. PathBuf+String storage would land in the
        // multi-millisecond range; Arc-intern lands ~10-50µs.
        assert!(
            elapsed.as_millis() < 5,
            "600 NormalizedPath clones took {elapsed:?} \
             (expected sub-millisecond with Arc-interned storage)"
        );
        assert_eq!(sink.len(), 600);
    }

    /// `NormalizedPath` use as DashMap key — the central correctness
    /// path. Insert, get, and contains_key all rely on the same
    /// Hash + Eq invariants. This exercises a few thousand lookups
    /// to catch any regression in the cached-key shape.
    #[test]
    fn normalized_path_works_as_dashmap_key() {
        use dashmap::DashMap;

        let map: DashMap<NormalizedPath, u32> = DashMap::new();
        for i in 0..1000 {
            map.insert(NormalizedPath::new(format!("/inc/h{i:04}.h")), i);
        }
        // Lookup each entry via a freshly-constructed NormalizedPath:
        // ensures Hash + Eq agree across separate Construct calls.
        for i in 0..1000 {
            let key = NormalizedPath::new(format!("/inc/h{i:04}.h"));
            assert_eq!(
                map.get(&key).map(|v| *v),
                Some(i),
                "DashMap::get must find entry for equivalent NormalizedPath",
            );
        }
    }

    #[test]
    fn system_root_candidate_preserves_the_product_root_policy() {
        let path = Path::new("sdk/header.h");
        match kernal_api::platform::host::process_target().os {
            "linux" | "macos" => assert_eq!(
                system_root_candidate(path),
                Some(NormalizedPath::new("/").join(path))
            ),
            _ => assert_eq!(system_root_candidate(path), None),
        }
    }

    #[test]
    fn normalized_path_ergonomics_return_normalized_path() {
        let p: NormalizedPath = "/tmp/a/./foo.c".parse().expect("infallible FromStr");
        assert_eq!(p, Path::new("/tmp/a/foo.c"));
        assert_eq!(p.with_extension("o"), Path::new("/tmp/a/foo.o"));
        assert_eq!(p.with_added_extension("d"), Path::new("/tmp/a/foo.c.d"));
        assert_eq!(p.with_file_name("bar.c"), Path::new("/tmp/a/bar.c"));
        assert_eq!(p.with_appended_os_str(".1"), Path::new("/tmp/a/foo.c.1"));
        assert_eq!(p.parent_normalized(), Some(NormalizedPath::new("/tmp/a")));
        assert_eq!(
            NormalizedPath::from(OsString::from("/tmp/os")),
            Path::new("/tmp/os")
        );
        assert_eq!(
            NormalizedPath::from(OsStr::new("/tmp/os_ref")),
            Path::new("/tmp/os_ref")
        );
        assert_eq!(
            NormalizedPath::from(Cow::Borrowed(Path::new("/tmp/cow"))),
            Path::new("/tmp/cow")
        );
        assert!(NormalizedPath::current_dir().is_ok());
        assert!(NormalizedPath::current_exe().is_ok());
    }
}

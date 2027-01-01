//! Stable path identities for privately staged compiler outputs.

use super::{
    break_output_hardlink_before_compile, break_output_hardlink_before_compile_scoped,
    OutputDestination,
};
use crate::core::path::NormalizedPath;
use std::io;
use std::io::Write;
use std::path::Path;

/// Collision-resistant logical root used only for staged compiler outputs.
///
/// The old human-readable sentinel could also occur in a real source path or
/// diagnostic excerpt and was then rewritten as if it were an output. The
/// random 128-bit namespace makes accidental collision infeasible while
/// remaining stable across worktrees for cache identity.
pub(in crate::daemon::server) const STAGED_OUTPUT_REMAP_ROOT: &str =
    "/__zccache_staged_output_7b6d6f0c5a944e8ba1c7e9634b287d91__";
const STAGED_OUTPUT_REMAP_ROOT_WINDOWS: &str =
    r"\__zccache_staged_output_7b6d6f0c5a944e8ba1c7e9634b287d91__";

pub(super) fn canonical_output_path(requested: &NormalizedPath) -> String {
    requested.file_name().map_or_else(
        || STAGED_OUTPUT_REMAP_ROOT.to_string(),
        |name| {
            format!(
                "{}/{}",
                STAGED_OUTPUT_REMAP_ROOT.trim_end_matches('/'),
                name.to_string_lossy()
            )
        },
    )
}

pub(in crate::daemon::server) fn canonicalize_staged_output_bytes(
    bytes: &[u8],
    private_root: &Path,
) -> Vec<u8> {
    rewrite_artifact_paths(bytes, |bytes| canonicalize_path_bytes(bytes, private_root))
}

fn canonicalize_path_bytes(bytes: &[u8], private_root: &Path) -> Vec<u8> {
    let native_root = private_root.to_string_lossy();
    let mut rewritten = replace_all(
        bytes,
        native_root.as_bytes(),
        STAGED_OUTPUT_REMAP_ROOT.as_bytes(),
    );
    let slash_root = native_root.replace('\\', "/");
    if slash_root != native_root {
        rewritten = replace_all(
            &rewritten,
            slash_root.as_bytes(),
            STAGED_OUTPUT_REMAP_ROOT.as_bytes(),
        );
    }
    if native_root.contains('\\') {
        replace_all(
            &rewritten,
            format!("{STAGED_OUTPUT_REMAP_ROOT}\\").as_bytes(),
            format!("{STAGED_OUTPUT_REMAP_ROOT}/").as_bytes(),
        )
    } else {
        rewritten
    }
}

pub(in crate::daemon::server) fn rehydrate_staged_output_bytes(
    bytes: &[u8],
    requested_outputs: &[NormalizedPath],
) -> Vec<u8> {
    rewrite_artifact_paths(bytes, |bytes| {
        rehydrate_path_bytes(bytes, requested_outputs)
    })
}

fn rehydrate_path_bytes(bytes: &[u8], requested_outputs: &[NormalizedPath]) -> Vec<u8> {
    let mut rewritten = bytes.to_vec();
    let mut requested_outputs = requested_outputs.iter().collect::<Vec<_>>();
    // Exact canonical output names can overlap (`foo` and `foo.d`). Replace
    // the longest name first so a shorter primary-output mapping cannot
    // consume the prefix of a longer side-output mapping.
    requested_outputs
        .sort_by_cached_key(|requested| std::cmp::Reverse(canonical_output_path(requested).len()));
    for requested in &requested_outputs {
        let canonical = canonical_output_path(requested);
        let requested_path = requested.to_string_lossy();
        rewritten = replace_all(&rewritten, canonical.as_bytes(), requested_path.as_bytes());

        let canonical_backslash = canonical.replace('/', "\\");
        if canonical_backslash != canonical {
            rewritten = replace_all(
                &rewritten,
                canonical_backslash.as_bytes(),
                requested_path.as_bytes(),
            );
        }
    }

    let requested_parent = requested_outputs
        .first()
        .and_then(|output| output.parent())
        .map_or_else(String::new, |parent| parent.to_string_lossy().into_owned());
    rewritten = replace_all(
        &rewritten,
        STAGED_OUTPUT_REMAP_ROOT.as_bytes(),
        requested_parent.as_bytes(),
    );
    replace_all(
        &rewritten,
        STAGED_OUTPUT_REMAP_ROOT_WINDOWS.as_bytes(),
        requested_parent.as_bytes(),
    )
}

/// JSON artifact paths are decoded before substitution and encoded afterwards.
/// Raw substitution would miss Windows escapes or insert invalid JSON when a
/// requested path contains quotes/backslashes. Non-artifact bytes stay raw.
fn rewrite_artifact_paths(bytes: &[u8], rewrite: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    if !bytes
        .windows(b"\"artifact\"".len())
        .any(|bytes| bytes == b"\"artifact\"")
    {
        return rewrite(bytes);
    }
    let mut output = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let object = line
            .windows(b"\"artifact\"".len())
            .any(|bytes| bytes == b"\"artifact\"")
            .then(|| serde_json::from_slice::<serde_json::Value>(line).ok())
            .flatten();
        if let Some(mut object) = object {
            if let Some(path) = object.get_mut("artifact") {
                if let Some(decoded) = path.as_str() {
                    *path = serde_json::Value::String(
                        String::from_utf8_lossy(&rewrite(decoded.as_bytes())).into_owned(),
                    );
                    output.extend_from_slice(object.to_string().as_bytes());
                    if line.last() == Some(&b'\n') {
                        output.push(b'\n');
                    }
                    continue;
                }
            }
        }
        output.extend(rewrite(line));
    }
    output
}

pub(in crate::daemon::server) fn rehydrate_logical_depfile_bytes(
    bytes: &[u8],
    requested_outputs: &[NormalizedPath],
) -> Vec<u8> {
    let mut rewritten = bytes.to_vec();
    let mut requested_outputs = requested_outputs.iter().collect::<Vec<_>>();
    requested_outputs
        .sort_by_cached_key(|requested| std::cmp::Reverse(canonical_output_path(requested).len()));
    for requested in &requested_outputs {
        let canonical = canonical_output_path(requested);
        let requested_path = requested.to_string_lossy();
        rewritten =
            replace_make_depfile_path(&rewritten, canonical.as_bytes(), requested_path.as_bytes());

        let canonical_backslash = canonical.replace('/', "\\");
        if canonical_backslash != canonical {
            rewritten = replace_make_depfile_path(
                &rewritten,
                canonical_backslash.as_bytes(),
                requested_path.as_bytes(),
            );
        }
    }

    let requested_parent = requested_outputs
        .first()
        .and_then(|output| output.parent())
        .map_or_else(String::new, |parent| parent.to_string_lossy().into_owned());
    rewritten = replace_make_depfile_path(
        &rewritten,
        STAGED_OUTPUT_REMAP_ROOT.as_bytes(),
        requested_parent.as_bytes(),
    );
    replace_make_depfile_path(
        &rewritten,
        STAGED_OUTPUT_REMAP_ROOT_WINDOWS.as_bytes(),
        requested_parent.as_bytes(),
    )
}

pub(in crate::daemon::server) fn contains_staged_output_marker(bytes: &[u8]) -> bool {
    let marker = STAGED_OUTPUT_REMAP_ROOT.as_bytes();
    bytes.windows(marker.len()).any(|window| window == marker) || {
        let marker = STAGED_OUTPUT_REMAP_ROOT_WINDOWS.as_bytes();
        bytes.windows(marker.len()).any(|window| window == marker)
    }
}

pub(in crate::daemon::server) fn canonicalize_logical_depfile(
    path: &Path,
    private_root: &Path,
    requested: &NormalizedPath,
) -> io::Result<()> {
    let bytes = std::fs::read(path)?;
    let staged_path = path.to_string_lossy();
    let canonical_path = canonical_output_path(requested);
    let mut rewritten =
        replace_make_depfile_path(&bytes, staged_path.as_bytes(), canonical_path.as_bytes());
    let staged_path_slashes = staged_path.replace('\\', "/");
    if staged_path_slashes != staged_path {
        rewritten = replace_make_depfile_path(
            &rewritten,
            staged_path_slashes.as_bytes(),
            canonical_path.as_bytes(),
        );
    }

    let native_root = private_root.to_string_lossy();
    rewritten = replace_make_depfile_path(
        &rewritten,
        native_root.as_bytes(),
        STAGED_OUTPUT_REMAP_ROOT.as_bytes(),
    );
    let slash_root = native_root.replace('\\', "/");
    if slash_root != native_root {
        rewritten = replace_make_depfile_path(
            &rewritten,
            slash_root.as_bytes(),
            STAGED_OUTPUT_REMAP_ROOT.as_bytes(),
        );
    }
    if rewritten != bytes {
        // This staging path is not a committed cache entry. The publisher
        // syncs the copied output and generation before committing its
        // durable pointer, so syncing this transient source is redundant.
        atomic_replace_bytes(path, &rewritten)?;
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::daemon::server) fn rehydrate_logical_depfile(
    path: &Path,
    requested_outputs: &[NormalizedPath],
) -> io::Result<()> {
    rehydrate_logical_depfile_scoped(&OutputDestination::for_test(path), requested_outputs)
}

pub(super) fn rehydrate_logical_depfile_scoped(
    destination: &OutputDestination,
    requested_outputs: &[NormalizedPath],
) -> io::Result<()> {
    let bytes = std::fs::read(destination)?;
    let rewritten = rehydrate_logical_depfile_bytes(&bytes, requested_outputs);
    if rewritten != bytes {
        // Compiler-visible depfiles need atomic replacement, not durable fsync.
        atomic_replace_bytes_with(destination.as_ref(), &rewritten, || {
            break_output_hardlink_before_compile_scoped(destination)
        })?;
    }
    Ok(())
}

fn joined_text(dir: &Path, name: &str) -> String {
    crate::core::path::with_exact_join(dir, name, |path| path.to_string_lossy().into_owned())
}

/// Rebase the physical include path and env-dep in a cached rustc dep-info
/// file after a certified path-only `OUT_DIR` hit (#1749). Cargo must see the
/// *current* build-script output directory even though the compiled artifact
/// is shared with another worktree.
pub(in crate::daemon::server) fn rehydrate_rustc_out_dir_depfile(
    path: &Path,
    current_out_dir: &Path,
    generated_name: Option<&str>,
) -> io::Result<()> {
    const PREFIX: &[u8] = b"# env-dep:OUT_DIR=";
    let bytes = std::fs::read(path)?;
    let mut old_out_dir = None;
    for line in bytes.split(|byte| *byte == b'\n') {
        if let Some(value) = line.strip_prefix(PREFIX) {
            if old_out_dir.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "rustc dep-info has duplicate OUT_DIR env dependencies",
                ));
            }
            old_out_dir = Some(value.strip_suffix(b"\r").unwrap_or(value));
        }
    }
    let old_out_dir = old_out_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "rustc dep-info lacks an OUT_DIR env dependency",
        )
    })?;
    let old_out_dir = decode_rustc_env_dep_value(old_out_dir)?;
    let old_out_dir = old_out_dir.as_str();
    if !Path::new(old_out_dir).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rustc dep-info OUT_DIR is not absolute",
        ));
    }
    let current = current_out_dir.to_string_lossy();
    if old_out_dir == current {
        return Ok(());
    }
    let current_escaped = escape_rustc_env_dep_value(&current);
    // A certificate names its one generated input; the root-relative rule
    // (zccache#1955) rebases every path beneath OUT_DIR, so match the
    // directory with a trailing separator.
    let (old_generated, new_generated) = match generated_name {
        Some(name) => (
            // Matched against rustc's dep-info text, so keep the spelling.
            joined_text(Path::new(old_out_dir), name),
            joined_text(current_out_dir, name),
        ),
        None => {
            let separator = std::path::MAIN_SEPARATOR;
            (
                format!("{old_out_dir}{separator}"),
                format!("{current}{separator}"),
            )
        }
    };
    let mut rewritten = Vec::with_capacity(bytes.len() + current.len());
    let mut saw_generated_path = false;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(PREFIX) {
            rewritten.extend_from_slice(PREFIX);
            rewritten.extend_from_slice(current_escaped.as_bytes());
            if line.ends_with(b"\r\n") {
                rewritten.extend_from_slice(b"\r\n");
            } else if line.ends_with(b"\n") {
                rewritten.push(b'\n');
            }
        } else {
            let rebased_line =
                replace_make_depfile_path(line, old_generated.as_bytes(), new_generated.as_bytes());
            saw_generated_path |= rebased_line != line;
            rewritten.extend_from_slice(&rebased_line);
        }
    }
    // The certificate attests that this generated include is the only
    // OUT_DIR-dependent input. The new physical path may itself contain the
    // old directory's text, so a raw substring search is not a valid check.
    if !saw_generated_path || rewritten == bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "rustc dep-info OUT_DIR rebase was incomplete",
        ));
    }
    // Compiler-visible dep-info for the current build, not durable cache
    // state: only the rename is needed (see `rehydrate_logical_depfile_scoped`).
    atomic_replace_bytes(path, &rewritten)
}

/// Rebase `# env-dep:<ENV_VAR>=...` and matching Make prerequisite paths in a
/// cached rustc dep-info file after a portable `CARGO_MANIFEST_DIR` or
/// `CARGO_MANIFEST_PATH` cross-worktree hit (forge-ci/soldr#4536).
///
/// Only non-comment lines have Make path prefixes rewritten so other
/// `# env-dep:` lines stay strictly owned by their own rebase pass.
pub(in crate::daemon::server) fn rehydrate_rustc_env_dep_depfile(
    path: &Path,
    env_var: &str,
    current_value: &Path,
    is_dir: bool,
) -> io::Result<()> {
    let prefix = format!("# env-dep:{env_var}=");
    let prefix_bytes = prefix.as_bytes();
    let bytes = std::fs::read(path)?;
    let mut old_value = None;
    for line in bytes.split(|byte| *byte == b'\n') {
        if let Some(value) = line.strip_prefix(prefix_bytes) {
            if old_value.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("rustc dep-info has duplicate {env_var} env dependencies"),
                ));
            }
            old_value = Some(value.strip_suffix(b"\r").unwrap_or(value));
        }
    }
    let old_value = old_value.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("rustc dep-info lacks a {env_var} env dependency"),
        )
    })?;
    let old_value = decode_rustc_env_dep_value(old_value)?;
    let old_value = old_value.as_str();
    if !Path::new(old_value).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("rustc dep-info {env_var} is not absolute"),
        ));
    }
    let current = current_value.to_string_lossy();
    if old_value == current {
        return Ok(());
    }
    let current_escaped = escape_rustc_env_dep_value(&current);
    let mut replacements: Vec<(String, String)> = Vec::new();
    if is_dir {
        let sep = std::path::MAIN_SEPARATOR;
        let old_trimmed = old_value.trim_end_matches(['/', '\\']);
        let new_trimmed = current.trim_end_matches(['/', '\\']);
        replacements.push((format!("{old_trimmed}{sep}"), format!("{new_trimmed}{sep}")));
        let old_slash = old_trimmed.replace('\\', "/");
        let new_slash = new_trimmed.replace('\\', "/");
        if old_slash != old_trimmed || sep != '/' {
            replacements.push((format!("{old_slash}/"), format!("{new_slash}/")));
        }
    } else {
        replacements.push((old_value.to_owned(), current.to_string()));
        let old_slash = old_value.replace('\\', "/");
        if old_slash != old_value {
            replacements.push((old_slash, current.replace('\\', "/")));
        }
    }
    let mut rewritten = Vec::with_capacity(bytes.len() + current.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(prefix_bytes) {
            rewritten.extend_from_slice(prefix_bytes);
            rewritten.extend_from_slice(current_escaped.as_bytes());
            if line.ends_with(b"\r\n") {
                rewritten.extend_from_slice(b"\r\n");
            } else if line.ends_with(b"\n") {
                rewritten.push(b'\n');
            }
        } else if line.starts_with(b"#") {
            rewritten.extend_from_slice(line);
        } else {
            let mut rebased_line = line.to_vec();
            for (old_pat, new_pat) in &replacements {
                rebased_line = replace_make_depfile_path(
                    &rebased_line,
                    old_pat.as_bytes(),
                    new_pat.as_bytes(),
                );
            }
            rewritten.extend_from_slice(&rebased_line);
        }
    }
    atomic_replace_bytes(path, &rewritten)
}

/// Atomically replace a delivered depfile without touching a shared blob.
pub(in crate::daemon::server) fn replace_depfile_bytes(
    path: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    atomic_replace_bytes(path, bytes)
}

fn atomic_replace_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_replace_bytes_with(path, bytes, || break_output_hardlink_before_compile(path))
}

fn atomic_replace_bytes_with(
    path: &Path,
    bytes: &[u8],
    detach: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "depfile replacement requires a parent directory",
        )
    })?;
    // Preserve OpenOptions' normal creation mode while owning error cleanup.
    let mut temporary = tempfile::Builder::new().make_in(parent, |path| {
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
    })?;
    temporary.write_all(bytes)?;
    let temporary = temporary.into_temp_path();
    // Windows replacement rejects a read-only destination. Detach shared
    // hardlinks before clearing that bit so the cached blob stays sealed.
    // POSIX rename replaces the directory entry without touching the inode.
    if crate::platform::host::is_windows() {
        let _ = detach();
    }
    replace_path(&temporary, path)
}

/// Decode the value of a rustc `# env-dep:NAME=value` line.
///
/// rustc writes `\\`, `\n` and `\r` for backslash, newline and carriage return
/// (`rustc_interface::passes::escape_dep_env`), and Cargo rejects every other
/// escape (forge-ci/soldr#5214). Every Windows path contains backslashes, so
/// the recorded value must be decoded before it is compared with a native
/// path or used to find Make prerequisites. A value Cargo could not parse is
/// refused, which turns the hit into a soft miss.
pub(in crate::daemon::server) fn decode_rustc_env_dep_value(raw: &[u8]) -> io::Result<String> {
    let raw = std::str::from_utf8(raw)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut decoded = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            decoded.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => decoded.push('\\'),
            Some('n') => decoded.push('\n'),
            Some('r') => decoded.push('\r'),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("rustc dep-info env-dep has an invalid escape: {other:?}"),
                ))
            }
        }
    }
    Ok(decoded)
}

/// Encode a value for a rustc `# env-dep:NAME=value` line exactly as rustc
/// does, so Cargo reads back the native path (forge-ci/soldr#5214).
pub(in crate::daemon::server) fn escape_rustc_env_dep_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\\' => escaped.push_str("\\\\"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// Quote one path token using the Make depfile spelling emitted by Clang and
/// GCC. Dollar signs are doubled, `#` is backslash-escaped, and whitespace is
/// backslash-escaped after duplicating any immediately preceding backslashes.
pub(crate) fn quote_make_depfile_path(path: &[u8]) -> Vec<u8> {
    let mut quoted = Vec::with_capacity(path.len().saturating_mul(2));
    let mut preceding_backslashes = 0usize;
    for &byte in path {
        match byte {
            b'\\' => {
                quoted.push(byte);
                preceding_backslashes += 1;
            }
            b' ' | b'\t' => {
                quoted.extend(std::iter::repeat_n(b'\\', preceding_backslashes + 1));
                quoted.push(byte);
                preceding_backslashes = 0;
            }
            b'#' => {
                quoted.extend_from_slice(br"\#");
                preceding_backslashes = 0;
            }
            b'$' => {
                quoted.extend_from_slice(b"$$");
                preceding_backslashes = 0;
            }
            _ => {
                quoted.push(byte);
                preceding_backslashes = 0;
            }
        }
    }
    quoted
}

fn replace_make_depfile_path(bytes: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    let quoted_needle = quote_make_depfile_path(needle);
    let quoted_replacement = quote_make_depfile_path(replacement);
    let mut rewritten = replace_all(bytes, &quoted_needle, &quoted_replacement);
    if quoted_needle != needle {
        rewritten = replace_all(&rewritten, needle, &quoted_replacement);
    }
    rewritten
}

fn replace_path(source: &Path, destination: &Path) -> io::Result<()> {
    crate::platform::fs::replace::atomic_replace(source, destination)
}

fn replace_all(bytes: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return bytes.to_vec();
    }
    let mut rewritten = Vec::with_capacity(bytes.len());
    let mut cursor = 0;
    while let Some(offset) = bytes[cursor..]
        .windows(needle.len())
        .position(|window| window == needle)
    {
        let start = cursor + offset;
        rewritten.extend_from_slice(&bytes[cursor..start]);
        rewritten.extend_from_slice(replacement);
        cursor = start + needle.len();
    }
    rewritten.extend_from_slice(&bytes[cursor..]);
    rewritten
}

#[cfg(test)]
#[path = "staged_paths_perf_tests.rs"]
mod perf_tests;

#[cfg(test)]
#[path = "staged_paths_json_tests.rs"]
mod json_tests;

#[cfg(test)]
#[path = "staged_paths_env_dep_tests.rs"]
mod env_dep_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_out_dir_depinfo_hit_rebases_generated_path_and_env() {
        let temp = tempfile::tempdir().expect("tempdir");
        let depfile = temp.path().join("libsqlite3_sys.d");
        let a = temp
            .path()
            .join("checkout-a/target/build/libsqlite3-sys/out");
        let b = temp
            .path()
            .join("checkout-b/target/build/libsqlite3-sys/out");
        let a_text = a.to_string_lossy();
        let b_text = b.to_string_lossy();
        let old_generated =
            quote_make_depfile_path(a.join("bindgen.rs").to_string_lossy().as_bytes());
        let new_generated =
            quote_make_depfile_path(b.join("bindgen.rs").to_string_lossy().as_bytes());
        let original = format!(
            "libsqlite3_sys.d: {}\n{}:\n# env-dep:OUT_DIR={}\n",
            String::from_utf8_lossy(&old_generated),
            String::from_utf8_lossy(&old_generated),
            escape_rustc_env_dep_value(&a_text)
        );
        std::fs::write(&depfile, original).expect("dep-info fixture");
        rehydrate_rustc_out_dir_depfile(&depfile, &b, Some("bindgen.rs")).expect("rebase dep-info");
        let text = std::fs::read_to_string(&depfile).expect("rebased dep-info");
        assert!(text.contains(&String::from_utf8_lossy(&new_generated).into_owned()));
        assert!(text.contains(&format!(
            "# env-dep:OUT_DIR={}",
            escape_rustc_env_dep_value(&b_text)
        )));
        assert!(
            !text.contains(a_text.as_ref()),
            "no A path may leak into B dep-info"
        );
    }

    #[test]
    fn out_dir_depinfo_rebase_allows_new_path_containing_old_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let depfile = temp.path().join("libsqlite3_sys.d");
        let a = temp.path().join("checkout/target/build/libsqlite3-sys/out");
        let b = a.join("child");
        let a_text = escape_rustc_env_dep_value(&a.to_string_lossy());
        let b_text = escape_rustc_env_dep_value(&b.to_string_lossy());
        let old_generated =
            quote_make_depfile_path(a.join("bindgen.rs").to_string_lossy().as_bytes());
        let new_generated =
            quote_make_depfile_path(b.join("bindgen.rs").to_string_lossy().as_bytes());
        std::fs::write(
            &depfile,
            format!(
                "libsqlite3_sys.d: {}\n# env-dep:OUT_DIR={a_text}\n",
                String::from_utf8_lossy(&old_generated)
            ),
        )
        .expect("dep-info fixture");
        rehydrate_rustc_out_dir_depfile(&depfile, &b, Some("bindgen.rs"))
            .expect("overlapping path should still rebase");
        let text = std::fs::read_to_string(&depfile).expect("rebased dep-info");
        assert_eq!(
            text,
            format!(
                "libsqlite3_sys.d: {}\n# env-dep:OUT_DIR={b_text}\n",
                String::from_utf8_lossy(&new_generated)
            )
        );
    }

    #[test]
    fn out_dir_depinfo_rebase_fails_closed_without_generated_dependency() {
        let temp = tempfile::tempdir().expect("tempdir");
        let depfile = temp.path().join("libsqlite3_sys.d");
        let a = temp.path().join("checkout-a/out");
        let b = temp.path().join("checkout-b/out");
        let original = format!(
            "libsqlite3_sys.d: src/lib.rs\n# env-dep:OUT_DIR={}\n",
            escape_rustc_env_dep_value(&a.to_string_lossy())
        );
        std::fs::write(&depfile, &original).expect("dep-info fixture");
        assert!(rehydrate_rustc_out_dir_depfile(&depfile, &b, Some("bindgen.rs")).is_err());
        assert_eq!(
            std::fs::read(&depfile).expect("original dep-info"),
            original.as_bytes()
        );
    }

    #[test]
    fn serde_private_depinfo_hit_rebases_generated_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let depfile = temp.path().join("serde.d");
        let a = temp.path().join("checkout-a/target/build/serde/out");
        let b = temp.path().join("checkout-b/target/build/serde/out");
        let a_text = a.to_string_lossy();
        let b_text = b.to_string_lossy();
        let old_generated =
            quote_make_depfile_path(a.join("private.rs").to_string_lossy().as_bytes());
        let new_generated =
            quote_make_depfile_path(b.join("private.rs").to_string_lossy().as_bytes());
        std::fs::write(
            &depfile,
            format!(
                "serde.d: {}\n# env-dep:OUT_DIR={}\n",
                String::from_utf8_lossy(&old_generated),
                escape_rustc_env_dep_value(&a_text)
            ),
        )
        .expect("dep-info fixture");
        rehydrate_rustc_out_dir_depfile(&depfile, &b, Some("private.rs")).expect("rebase dep-info");
        let text = std::fs::read_to_string(&depfile).expect("rebased dep-info");
        assert!(text.contains(&String::from_utf8_lossy(&new_generated).into_owned()));
        assert!(text.contains(&format!(
            "# env-dep:OUT_DIR={}",
            escape_rustc_env_dep_value(&b_text)
        )));
        assert!(!text.contains(a_text.as_ref()));
    }

    #[test]
    fn out_dir_depinfo_rebase_preserves_native_make_escaping() {
        let temp = tempfile::tempdir().expect("tempdir");
        let depfile = temp.path().join("libsqlite3_sys.d");
        let a = temp.path().join("checkout a/target/out");
        let b = temp.path().join("checkout #b/target/out");
        let old_generated = a.join("bindgen.rs");
        let old_quoted = quote_make_depfile_path(old_generated.to_string_lossy().as_bytes());
        let mut original = b"b.d: ".to_vec();
        original.extend_from_slice(&old_quoted);
        original.extend_from_slice(b"\r\n# env-dep:OUT_DIR=");
        original.extend_from_slice(escape_rustc_env_dep_value(&a.to_string_lossy()).as_bytes());
        original.extend_from_slice(b"\r\n");
        std::fs::write(&depfile, original).expect("dep-info fixture");
        rehydrate_rustc_out_dir_depfile(&depfile, &b, Some("bindgen.rs")).expect("rebase dep-info");
        let bytes = std::fs::read(&depfile).expect("rebased dep-info");
        let new_generated = b.join("bindgen.rs");
        let new_quoted = quote_make_depfile_path(new_generated.to_string_lossy().as_bytes());
        assert!(bytes
            .windows(new_quoted.len())
            .any(|window| window == new_quoted));
        let b_text = escape_rustc_env_dep_value(&b.to_string_lossy());
        assert!(bytes
            .windows(b_text.len())
            .any(|window| window == b_text.as_bytes()));
        let a_text = escape_rustc_env_dep_value(&a.to_string_lossy());
        assert!(!bytes
            .windows(a_text.len())
            .any(|window| window == a_text.as_bytes()));
    }

    #[test]
    fn out_dir_depinfo_rebase_fails_closed_without_env_record() {
        let temp = tempfile::tempdir().expect("tempdir");
        let depfile = temp.path().join("libsqlite3_sys.d");
        let original = b"b.d: /checkout-a/out/bindgen.rs\n";
        std::fs::write(&depfile, original).expect("dep-info fixture");
        assert!(rehydrate_rustc_out_dir_depfile(
            &depfile,
            Path::new("/checkout-b/out"),
            Some("bindgen.rs")
        )
        .is_err());
        assert_eq!(
            std::fs::read(&depfile).expect("unchanged dep-info"),
            original
        );
    }

    #[test]
    fn output_references_round_trip_without_utf8_conversion() {
        let output: NormalizedPath = "/current/target/libfixture.rlib".into();
        let private_root = Path::new("/cache/private");
        let bytes = b"\xff/cache/private/libfixture.rlib";
        let canonical = canonicalize_staged_output_bytes(bytes, private_root);
        let mut expected = vec![0xff];
        expected
            .extend_from_slice(format!("{STAGED_OUTPUT_REMAP_ROOT}/libfixture.rlib").as_bytes());
        assert_eq!(canonical, expected);
        let logical = rehydrate_staged_output_bytes(&canonical, std::slice::from_ref(&output));
        // Rehydration writes the platform-native spelling of the requested
        // output path (backslashes on Windows), not a slash-normalized one —
        // depfiles are consumed by native build tooling on that platform.
        let mut expected_logical = vec![0xff];
        expected_logical.extend_from_slice(output.to_string_lossy().as_bytes());
        assert_eq!(logical, expected_logical);
    }

    #[test]
    fn staged_output_marker_detection_accepts_native_and_windows_spelling() {
        let native = format!("note: {STAGED_OUTPUT_REMAP_ROOT}/libfixture.rlib");
        let windows = format!(
            "note: {}\\libfixture.rlib",
            STAGED_OUTPUT_REMAP_ROOT.replace('/', "\\")
        );
        assert!(contains_staged_output_marker(native.as_bytes()));
        assert!(contains_staged_output_marker(windows.as_bytes()));
        assert!(!contains_staged_output_marker(
            b"note: /current/target/libfixture.rlib"
        ));
        assert!(!contains_staged_output_marker(
            b"note: /__zccache_staged_output__/libfixture.rlib"
        ));
    }

    #[test]
    fn rehydration_prefers_longest_overlapping_output_name() {
        let primary: NormalizedPath = "/target-a/foo".into();
        let depfile: NormalizedPath = "/target-b/foo.d".into();
        let canonical = format!("{STAGED_OUTPUT_REMAP_ROOT}/foo {STAGED_OUTPUT_REMAP_ROOT}/foo.d");

        let logical = rehydrate_staged_output_bytes(
            canonical.as_bytes(),
            &[primary.clone(), depfile.clone()],
        );

        // Native spelling, same rationale as
        // `output_references_round_trip_without_utf8_conversion`.
        let expected = format!(
            "{} {}",
            primary.to_string_lossy(),
            depfile.to_string_lossy()
        );
        assert_eq!(logical, expected.as_bytes());
    }

    #[test]
    fn legacy_literal_marker_is_not_rewritten() {
        let output: NormalizedPath = "/target/foo.o".into();
        let bytes = b"source excerpt: /__zccache_staged_output__/real-input.h";

        assert_eq!(
            rehydrate_staged_output_bytes(bytes, &[output]),
            bytes,
            "the former human-readable marker is ordinary user data"
        );
    }

    #[test]
    fn depfile_rehydration_atomically_replaces_complete_contents() {
        let temp = tempfile::tempdir().unwrap();
        let depfile = temp.path().join("foo.d");
        std::fs::write(
            &depfile,
            format!("{STAGED_OUTPUT_REMAP_ROOT}/foo.o: input.h\n"),
        )
        .unwrap();
        let output: NormalizedPath = temp.path().join("foo.o").into();

        rehydrate_logical_depfile(&depfile, &[output]).unwrap();

        assert_eq!(
            std::fs::read_to_string(&depfile).unwrap(),
            format!("{}: input.h\n", temp.path().join("foo.o").display())
        );
        assert_eq!(
            std::fs::read_dir(temp.path())
                .unwrap()
                .filter_map(Result::ok)
                .count(),
            1,
            "temporary replacement files must not remain visible"
        );
    }

    #[test]
    fn make_depfile_quoting_matches_clang_for_special_bytes() {
        assert_eq!(
            quote_make_depfile_path(br"/cache root/#hash/$dollar/back\slash/with\ space.o"),
            br"/cache\ root/\#hash/$$dollar/back\slash/with\\\ space.o"
        );
    }

    #[test]
    fn depfile_round_trip_preserves_make_escaped_special_paths() {
        if crate::platform::host::is_windows() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let private_root = temp.path().join("cache root # $");
        std::fs::create_dir_all(&private_root).unwrap();
        let staged_depfile = private_root.join("custom deps.mk");
        let escaped_staged_output = format!(
            r"{}/cache\ root\ \#\ $$/object\ name\ \#\ $$.o: source.h",
            temp.path().display()
        );
        std::fs::write(&staged_depfile, format!("{escaped_staged_output}\n")).unwrap();

        let requested_root = temp.path().join("workspace root # $");
        let requested_depfile: NormalizedPath = requested_root.join("custom deps.mk").into();
        let requested_output: NormalizedPath = requested_root.join("object name # $.o").into();

        canonicalize_logical_depfile(&staged_depfile, &private_root, &requested_depfile).unwrap();
        let canonical = std::fs::read_to_string(&staged_depfile).unwrap();
        assert!(
            canonical.contains(STAGED_OUTPUT_REMAP_ROOT),
            "escaped private root must be canonicalized: {canonical}"
        );
        assert!(
            !canonical.contains(r"cache\ root"),
            "canonical depfile must not retain the private root: {canonical}"
        );

        rehydrate_logical_depfile(&staged_depfile, &[requested_depfile, requested_output]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&staged_depfile).unwrap(),
            format!(
                r"{}/workspace\ root\ \#\ $$/object\ name\ \#\ $$.o: source.h{}",
                temp.path().display(),
                '\n'
            )
        );
    }

    #[test]
    fn logical_depfile_canonicalization_preserves_non_utf8_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let private_root = temp.path().join("private");
        std::fs::create_dir_all(&private_root).unwrap();
        let staged_depfile = private_root.join("custom.mk");
        let staged_output = private_root.join("libfixture.rlib");
        let requested_depfile: NormalizedPath = temp.path().join("requested/custom.mk").into();
        let requested_output: NormalizedPath = temp.path().join("requested/libfixture.rlib").into();
        let mut bytes = vec![0xff];
        bytes.extend_from_slice(staged_depfile.to_string_lossy().as_bytes());
        bytes.extend_from_slice(b": ");
        bytes.extend_from_slice(staged_output.to_string_lossy().as_bytes());
        std::fs::write(&staged_depfile, bytes).unwrap();

        canonicalize_logical_depfile(&staged_depfile, &private_root, &requested_depfile).unwrap();
        let canonical = std::fs::read(&staged_depfile).unwrap();
        assert_eq!(canonical[0], 0xff);
        assert!(contains_staged_output_marker(&canonical));
        assert!(!canonical
            .windows(private_root.to_string_lossy().len())
            .any(|window| window == private_root.to_string_lossy().as_bytes()));

        rehydrate_logical_depfile(
            &staged_depfile,
            &[requested_depfile.clone(), requested_output.clone()],
        )
        .unwrap();
        let rehydrated = std::fs::read(&staged_depfile).unwrap();
        assert_eq!(rehydrated[0], 0xff);
        assert!(rehydrated
            .windows(requested_depfile.to_string_lossy().len())
            .any(|window| window == requested_depfile.to_string_lossy().as_bytes()));
        assert!(rehydrated
            .windows(requested_output.to_string_lossy().len())
            .any(|window| window == requested_output.to_string_lossy().as_bytes()));
    }
}

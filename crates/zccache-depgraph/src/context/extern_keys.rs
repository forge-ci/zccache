//! Key-only paths for content-verified Rust and native library inputs.
use std::path::Path;

use zccache_core::path::normalize_for_key;

use crate::rustc_args::{RustcParsedArgs, NATIVE_INPUT_PREFIX};

// NUL cannot appear in a real path. Keep root-relative native paths distinct
// from literal paths and from each other across managed root categories.
const NATIVE_LOCATION_MARKER: &str = "\0native-search-root:";

pub(super) fn extern_context_paths(
    args: &RustcParsedArgs,
    env: &[(String, String)],
) -> Vec<(String, String)> {
    let root = |name: &str| {
        env.iter()
            .rev()
            .find_map(|(key, value)| (key == name).then_some(Path::new(value)))
            .filter(|path| path.is_absolute() && path.parent().is_some())
    };
    // Cargo supplies the target root as placement state. Use it only when
    // the parsed compiler output confirms that this invocation targets it.
    let target_root = root("CARGO_TARGET_DIR").filter(|target| {
        args.out_dir
            .as_ref()
            .is_some_and(|out| out.as_path().starts_with(target))
    });
    let managed_root = root("SOLDR_CACHE_DIR");
    let mut paths: Vec<_> = args
        .externs
        .iter()
        .map(|input| {
            let path = input.path.as_path();
            let relative = input
                .name
                .strip_prefix(NATIVE_INPUT_PREFIX)
                .filter(|label| !label.starts_with("link-arg:"))
                .and_then(|_| {
                    [("target", target_root), ("soldr", managed_root)]
                        .into_iter()
                        .find_map(|(kind, root)| {
                            let relative = path.strip_prefix(root?).ok()?;
                            Some(format!(
                                "{NATIVE_LOCATION_MARKER}{kind}/{}",
                                normalize_for_key(relative)
                            ))
                        })
                });
            (
                input.name.clone(),
                relative.unwrap_or_else(|| path.to_string_lossy().into_owned()),
            )
        })
        .collect();
    paths.sort();
    paths
}

/// Native shared libraries selected by the linker are not Rust proc macros.
/// Their content is still verified through the original synthetic externs.
pub(super) fn rust_extern_paths(args: &RustcParsedArgs) -> impl Iterator<Item = &str> {
    args.externs
        .iter()
        .filter(|input| !input.name.starts_with(NATIVE_INPUT_PREFIX))
        .filter_map(|input| input.path.as_path().to_str())
}

/// Reduce an `--extern name=path` value to its identity-bearing tail.
///
/// Cargo embeds a per-package `metadata=` hash in the file name (e.g.
/// `libserde-abc123.rmeta`), so the file name alone uniquely identifies the
/// extern. The directory prefix is incidental (changes per workspace
/// location, target dir, profile dir layout) and must NOT enter the cache key.
///
/// If the path has no file-name component (defensively — shouldn't happen for
/// real `--extern` values), fall back to the full string so we still hash
/// _something_ stable rather than silently collapsing distinct externs.
pub(super) fn extern_path_key<'a>(
    name: &str,
    path: &'a str,
    root: Option<&Path>,
) -> std::borrow::Cow<'a, str> {
    if name.starts_with(NATIVE_INPUT_PREFIX) {
        if path.starts_with(NATIVE_LOCATION_MARKER) {
            return path.into();
        }
        // Under the remapped root the relative path is location-free. Outside
        // it (a registry crate's `<target>/build/<pkg>-<hash>/out`), the
        // synthetic name already carries the search index and file name and
        // the bytes are content-hashed like every extern; the absolute
        // target directory would only re-key each checkout (zccache#2269).
        if let Some(stripped) = root.and_then(|root| Path::new(path).strip_prefix(root).ok()) {
            return normalize_for_key(stripped).into();
        }
    }
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .into()
}

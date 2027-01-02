//! Resolve bundled archives into the existing extern content-verification path (#1945).

use super::*;
use crate::depgraph::{ExternCrate, RustcParsedArgs, NATIVE_INPUT_PREFIX};

#[cfg(test)]
#[path = "native_inputs_tests.rs"]
mod tests;

/// Keep search-path kinds: dependency/crate/framework directories cannot
/// resolve a native archive. Preserve the parser's kind and search order.
fn native_search_dirs(parsed: &RustcParsedArgs) -> Vec<NormalizedPath> {
    parsed
        .search_paths
        .iter()
        .filter(|path| {
            matches!(
                path.kind,
                crate::depgraph::RustcSearchKind::Native | crate::depgraph::RustcSearchKind::All
            )
        })
        .map(|path| path.path.clone())
        .collect()
}

fn archive_name(spec: &str) -> Result<Option<(&str, bool)>, &'static str> {
    let Some((kind, name)) = spec.split_once('=') else {
        return Ok(Some((spec, false)));
    };
    let (kind, modifiers) = kind.split_once(':').unwrap_or((kind, ""));
    match kind {
        "dylib" | "framework" => return Ok(None),
        "static" => {}
        _ => return Err("unsupported native library kind"),
    }
    if !modifiers.is_empty()
        && modifiers.split(',').any(|m| {
            !matches!(
                m,
                "+bundle" | "-bundle" | "+whole-archive" | "-whole-archive"
            )
        })
    {
        return Err("unsupported native library modifier");
    }
    Ok(Some((name, true)))
}

fn resolve_archive(
    name: &str,
    static_only: bool,
    dirs: &[NormalizedPath],
    cwd: &Path,
    msvc: bool,
) -> Result<NormalizedPath, &'static str> {
    if name.is_empty() || name.contains(['/', '\\', ':']) {
        return Err("unsupported native archive name");
    }
    // Reuse the link resolver's ordered directory walk and exact-file mode.
    // On MSVC rustc also accepts name.lib. Refuse coexisting spellings rather
    // than guessing which toolchain-specific candidate rustc would choose.
    let names = if msvc {
        vec![format!(":{name}.lib"), format!(":lib{name}.a")]
    } else {
        vec![format!(":lib{name}.a")]
    };
    for dir in dirs {
        let search = std::slice::from_ref(dir);
        let shared = if static_only {
            None
        } else {
            [format!(":lib{name}.so"), format!(":lib{name}.dylib")]
                .iter()
                .find_map(|n| resolve_link_library(n, search, cwd))
        };
        let mut found = None;
        for candidate in &names {
            if let Some(path) = resolve_link_library(candidate, search, cwd) {
                if found.replace(path).is_some() {
                    return Err("ambiguous native archive spelling");
                }
            }
        }
        match (found, shared) {
            (Some(_), Some(_)) => return Err("ambiguous default native library kind"),
            // A plain `-l ssl` beside only `libssl.so` is a dynamic link:
            // key the shared library's bytes (soldr#4333, openssl-sys).
            (None, Some(path)) => {
                if looks_like_linker_script(path.as_path())? {
                    return Err("native input format has unmodeled indirect inputs");
                }
                return Ok(path);
            }
            (Some(path), None) => return Ok(path),
            (None, None) => {}
        }
    }
    Err("native archive not resolved in explicit native search paths")
}

/// Unlike output discovery, archive selection cannot overapproximate a
/// Windows host as MSVC: Windows-GNU may select a different file. Without
/// an explicit target, accept only an archive both ABI models agree on.
fn resolve_target_archive(
    name: &str,
    static_only: bool,
    dirs: &[NormalizedPath],
    cwd: &Path,
    target: Option<&str>,
    host_windows: bool,
) -> Result<NormalizedPath, &'static str> {
    if target.is_some_and(|target| target.ends_with(".json")) {
        return Err("custom target archive naming is not modeled");
    }
    let msvc = target.map_or(host_windows, zccache_core::host::triple_has_msvc_suffix);
    let path = resolve_archive(name, static_only, dirs, cwd, msvc)?;
    if target.is_none()
        && host_windows
        && resolve_archive(name, static_only, dirs, cwd, false)? != path
    {
        return Err("host native archive ABI is ambiguous");
    }
    Ok(path)
}

fn is_metadata_only(parsed: &RustcParsedArgs) -> bool {
    parsed.emit_types.iter().any(|kind| kind == "metadata")
        && parsed
            .emit_types
            .iter()
            .all(|kind| matches!(kind.as_str(), "metadata" | "dep-info"))
}

/// Synthetic extern names are internal key material, never compiler argv.
/// Reusing externs covers fast hits, request hits, depgraph hits and stores.
fn inputs(
    parsed: &RustcParsedArgs,
    _raw: &[String],
    cwd: &Path,
) -> Result<Vec<ExternCrate>, &'static str> {
    let libraries: Vec<_> = parsed
        .unknown_flags
        .iter()
        .filter_map(|flag| flag.strip_prefix("-l "))
        .collect();
    let dirs = native_search_dirs(parsed);
    if !dirs.is_empty()
        && parsed
            .target
            .as_deref()
            .is_some_and(|target| target.ends_with(".json"))
    {
        return Err("custom target archive naming is not modeled");
    }
    let mut inputs = Vec::new();
    for (index, spec) in libraries.into_iter().enumerate() {
        let Some((name, static_only)) = archive_name(spec)? else {
            continue;
        };
        inputs.push(ExternCrate {
            name: format!("{NATIVE_INPUT_PREFIX}{index}:{spec}"),
            path: resolve_target_archive(
                name,
                static_only,
                &dirs,
                cwd,
                parsed.target.as_deref(),
                crate::platform::host::is_windows(),
            )?,
        });
    }
    // Codegen can bundle a source-declared static library without an argv -l,
    // and linking reads `-C link-arg=` / `-C link-args=` file operands.
    // A metadata-only invocation (`cargo check` / `clippy` / `dylint`) neither
    // opens transitive archives nor invokes the linker, so skip both to avoid
    // turning cross-target metadata checks into `non_cacheable` fallbacks
    // (forge-ci/soldr#4519).
    if !is_metadata_only(parsed) {
        add_transitive_archives(&dirs, cwd, &mut inputs)?;
        add_link_arg_files(&parsed.linker_args, cwd, &mut inputs)?;
    }
    Ok(inputs)
}

/// Candidate file operands of one `-C link-arg=` / `-C link-args=` value:
/// bare operands, whitespace-split `link-args`, `-Wl,` comma lists and
/// `--option=path` values. A response file is refused outright because its
/// contents select further inputs.
fn link_arg_operands(flag: &str) -> Result<Vec<&str>, &'static str> {
    let tokens: Vec<&str> = match flag.split_once('=') {
        Some(("link-arg", value)) => vec![value],
        Some(("link-args", value)) => value.split_whitespace().collect(),
        _ => return Ok(Vec::new()),
    };
    let mut operands = Vec::new();
    for token in tokens {
        let pieces: Vec<&str> = match token.strip_prefix("-Wl,") {
            Some(list) => list.split(',').collect(),
            None => vec![token],
        };
        for piece in pieces {
            if piece.starts_with('@') {
                return Err("linker response file has unmodeled indirect inputs");
            }
            match piece.split_once('=') {
                Some((option, value)) if option.starts_with('-') => operands.push(value),
                _ if !piece.starts_with('-') && !piece.is_empty() => operands.push(piece),
                _ => {}
            }
        }
    }
    Ok(operands)
}

/// Build scripts hand the linker objects and archives directly with
/// `cargo:rustc-link-arg*=<path>` (#2212). The link-arg string is already
/// key material, but its path is stable across rebuilds, so the bytes it
/// names must be keyed too. Only self-contained objects/archives are
/// modeled; any other existing file (linker script, shared object, ...)
/// refuses caching rather than keying a partial input set.
fn add_link_arg_files(
    linker_args: &[String],
    cwd: &Path,
    inputs: &mut Vec<ExternCrate>,
) -> Result<(), &'static str> {
    for (index, flag) in linker_args.iter().enumerate() {
        for operand in link_arg_operands(flag)? {
            let path = link_path_to_absolute(Path::new(operand), cwd);
            if !path.is_file() {
                continue;
            }
            require_self_contained_native(&path)?;
            if inputs.iter().any(|input| input.path == path) {
                continue;
            }
            inputs.push(ExternCrate {
                name: format!("{NATIVE_INPUT_PREFIX}link-arg:{index}:{operand}"),
                path,
            });
        }
    }
    Ok(())
}

/// Native names can be arbitrary with source `#[link(..., +verbatim)]`.
/// Only regular ar files contain their own input bytes. Thin archives,
/// linker scripts, shared libraries and unknown formats require more inputs.
pub(super) fn require_regular_archive(path: &Path) -> Result<(), &'static str> {
    use std::io::Read;
    let mut header = [0; 8];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|_| "unreadable native archive header")?;
    if header != *b"!<arch>\n" {
        return Err("native library format has unmodeled indirect inputs");
    }
    Ok(())
}

// cc-rs leaves relocatable objects alongside its archives. These also own
// their bytes, unlike shared objects or linker scripts with the same suffix.
fn require_self_contained_native(path: &Path) -> Result<(), &'static str> {
    use std::io::Read;
    let mut header = [0; 32];
    let size = std::fs::File::open(path)
        .and_then(|mut file| file.read(&mut header))
        .map_err(|_| "unreadable native input header")?;
    if size >= 8 && header[..8] == *b"!<arch>\n" {
        return Ok(());
    }
    if size >= 20 {
        let elf = header[..4] == *b"\x7fELF"
            && match header[5] {
                1 => u16::from_le_bytes([header[16], header[17]]) == 1,
                2 => u16::from_be_bytes([header[16], header[17]]) == 1,
                _ => false,
            };
        let coff = matches!(
            u16::from_le_bytes([header[0], header[1]]),
            0x14c | 0x8664 | 0xaa64
        ) && header[16..18] == [0, 0];
        let macho = match &header[..4] {
            [0xce, 0xfa, 0xed, 0xfe] | [0xcf, 0xfa, 0xed, 0xfe] => {
                u32::from_le_bytes(header[12..16].try_into().map_err(|_| "native header")?) == 1
            }
            [0xfe, 0xed, 0xfa, 0xce] | [0xfe, 0xed, 0xfa, 0xcf] => {
                u32::from_be_bytes(header[12..16].try_into().map_err(|_| "native header")?) == 1
            }
            _ => false,
        };
        if elf || coff || macho {
            return Ok(());
        }
    }
    Err("native input format has unmodeled indirect inputs")
}

enum LinkSelectable {
    Other,
    Static,
    Shared,
}

/// GNU ld accepts a text linker script wherever it accepts a library.
fn looks_like_linker_script(path: &Path) -> Result<bool, &'static str> {
    use std::io::Read;
    let mut head = [0; 256];
    let size = std::fs::File::open(path)
        .and_then(|mut file| file.read(&mut head))
        .map_err(|_| "unreadable native input header")?;
    let text = String::from_utf8_lossy(&head[..size]);
    Ok(["INPUT", "GROUP", "SEARCH_DIR", "OUTPUT_FORMAT", "/*"]
        .iter()
        .any(|keyword| text.trim_start().starts_with(keyword)))
}

/// What a linker `-l name` could pick from a native search directory:
/// `libname.a` / `name.lib` (static) or `libname.so*` / `.dylib` / `.dll`
/// (shared). Every other file is invisible to library selection.
fn link_selectable_kind(path: &Path) -> LinkSelectable {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return LinkSelectable::Static;
    };
    if name.ends_with(".o") || name.ends_with(".obj") {
        return LinkSelectable::Static;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".lib") || (lower.starts_with("lib") && lower.ends_with(".a")) {
        return LinkSelectable::Static;
    }
    if lower.ends_with(".dylib")
        || lower.ends_with(".dll")
        || (lower.starts_with("lib") && (lower.ends_with(".so") || lower.contains(".so.")))
    {
        return LinkSelectable::Shared;
    }
    LinkSelectable::Other
}

/// A plain `-l foo` or `static:-bundle=foo` can defer linking to a downstream
/// binary without changing the rlib bytes. Cargo forwards its native search
/// directories, but not its `-l` flags, to that binary. Track every static
/// archive in those explicit directories rather than guessing which extern
/// introduced it. This deliberately does not search sysroots or implicit paths.
/// Bound per-directory hashing; a broad system directory stays uncached.
///
/// 256 was too low for build-script outputs such as aws-lc-sys, which emits
/// ~395 relocatable objects plus an archive in one `-L native=` directory.
/// Every accepted file is a self-contained object/archive whose bytes are
/// hashed once into the daemon's metadata cache, so raising the bound to 1024
/// keeps cold resolution bounded while making these units cacheable. System
/// directories with thousands of inputs (e.g. /usr/lib/x86_64-linux-gnu) still
/// exceed the cap and fail closed. Operators can tune up to 4096 via
/// ZCCACHE_MAX_NATIVE_SEARCH_INPUTS.
const DEFAULT_MAX_NATIVE_SEARCH_INPUTS: usize = 1024;
const MAX_NATIVE_SEARCH_INPUTS_LIMIT: usize = 4096;
pub(crate) const MAX_NATIVE_SEARCH_INPUTS_ENV: &str = "ZCCACHE_MAX_NATIVE_SEARCH_INPUTS";

fn max_native_search_inputs() -> usize {
    std::env::var(MAX_NATIVE_SEARCH_INPUTS_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(1, MAX_NATIVE_SEARCH_INPUTS_LIMIT))
        .unwrap_or(DEFAULT_MAX_NATIVE_SEARCH_INPUTS)
}

fn add_transitive_archives(
    dirs: &[NormalizedPath],
    cwd: &Path,
    inputs: &mut Vec<ExternCrate>,
) -> Result<(), &'static str> {
    for (index, dir) in dirs.iter().enumerate() {
        let directory = link_path_to_absolute(dir.as_path(), cwd);
        let mut paths = Vec::new();
        for entry in
            std::fs::read_dir(&directory).map_err(|_| "unreadable native search directory")?
        {
            let entry = entry.map_err(|_| "unreadable native directory entry")?;
            let path = NormalizedPath::from_dir_entry(&entry);
            if !path
                .metadata()
                .map_err(|_| "unreadable native archive")?
                .is_file()
            {
                continue;
            }
            match link_selectable_kind(&path) {
                // A system/package library directory (openssl-sys's
                // `-L native=<prefix>/lib`) holds shared libraries the final
                // link may select. Key their bytes like archives instead of
                // refusing the unit (soldr#4333); any library change re-keys.
                LinkSelectable::Shared => {
                    if looks_like_linker_script(&path)? {
                        return Err("native input format has unmodeled indirect inputs");
                    }
                }
                LinkSelectable::Static => require_self_contained_native(&path)?,
                // Build scripts leave probes and sources beside their archives
                // (blake3's `flag_check` executable and `flag_check.c`). A
                // `+verbatim` link can name any file, so keep every
                // self-contained archive/object and refuse linker scripts,
                // but a file no linker consumes is not an input (zccache#2270).
                LinkSelectable::Other => {
                    if require_self_contained_native(&path).is_err() {
                        if looks_like_linker_script(&path)? {
                            return Err("native input format has unmodeled indirect inputs");
                        }
                        continue;
                    }
                }
            }
            paths.push(path);
        }
        let max_inputs = max_native_search_inputs();
        if paths.len() > max_inputs {
            tracing::debug!(
                count = paths.len(),
                max = max_inputs,
                dir = %directory.display(),
                "native search directory holds too many link inputs"
            );
            return Err("native search directory holds too many link inputs");
        }
        paths.sort();
        for path in paths {
            if inputs.iter().any(|input| input.path == path) {
                continue;
            }
            let name = path
                .as_path()
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("unsupported native archive filename")?;
            inputs.push(ExternCrate {
                name: format!("{NATIVE_INPUT_PREFIX}search:{index}:{name}"),
                path,
            });
        }
    }
    Ok(())
}

pub(super) fn add_inputs(parsed: &mut RustcParsedArgs, raw: &[String], cwd: &Path) -> bool {
    match inputs(parsed, raw, cwd) {
        Ok(inputs) => {
            parsed.externs.extend(inputs);
            true
        }
        Err(reason) => {
            tracing::debug!(reason, "native input resolution refused caching");
            false
        }
    }
}

pub(super) async fn add_inputs_async(
    parsed: &mut RustcParsedArgs,
    raw: &[String],
    cwd: &Path,
) -> bool {
    if !parsed
        .unknown_flags
        .iter()
        .any(|flag| flag.starts_with("-l "))
        && native_search_dirs(parsed).is_empty()
        && (is_metadata_only(parsed) || parsed.linker_args.is_empty())
    {
        return true;
    }
    let raw = raw.to_vec();
    let cwd = NormalizedPath::new(cwd);
    match kernal_api::async_engine::launch_blocking(move || {
        let parsed = crate::depgraph::parse_rustc_args(&raw, &cwd);
        inputs(&parsed, &raw, &cwd)
    })
    .await
    {
        Ok(Ok(inputs)) => {
            parsed.externs.extend(inputs);
            true
        }
        _ => false,
    }
}

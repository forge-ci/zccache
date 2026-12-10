//! Rust tool locations used to look up stat signatures or remap source paths.

use std::path::{Component, Path};

use crate::hash::StreamHasher;

const MANAGED_REMAP_ROOTS: [&str; 3] = ["SOLDR_CACHE_DIR", "CARGO_HOME", "RUSTUP_HOME"];

/// Replace only whole, non-overlapping remap sources that are managed roots.
/// The source prefix is rewritten by rustc. The destination remains literal,
/// as do other argv/env values that could affect the compiler's inputs.
pub(super) fn normalize_managed_remaps(
    remaps: &mut [String],
    env: &[(String, String)],
    args: &[String],
) {
    if remaps.is_empty() || args.iter().any(|arg| arg.contains("remap-path-scope")) {
        return;
    }
    for name in MANAGED_REMAP_ROOTS {
        let Some(root) = env
            .iter()
            .rev()
            .find_map(|(key, value)| (key == name).then_some(value))
        else {
            continue;
        };
        let path = Path::new(root);
        if root.contains('=')
            || !path.is_absolute()
            || path.parent().is_none()
            || path.components().any(|part| part == Component::ParentDir)
        {
            continue;
        }
        let mut matches = remaps.iter_mut().filter_map(|remap| {
            let (source, _) = remap.rsplit_once('=')?;
            let other = Path::new(source);
            (path.starts_with(other) || other.starts_with(path)).then_some(remap)
        });
        let Some(remap) = matches.next() else {
            continue;
        };
        if matches.next().is_some() {
            continue;
        }
        let Some((_, destination)) = remap.rsplit_once('=').filter(|(source, _)| *source == root)
        else {
            continue;
        };
        // NUL cannot occur in real argv, so the marker cannot alias a literal source.
        *remap = format!("\0managed-remap:{name}={destination}");
    }
    for remap in remaps.iter_mut() {
        if let Some((source, destination)) = remap.rsplit_once('=') {
            if destination == super::super::OUT_DIR_REMAP_TOKEN {
                if let Some(suffix) =
                    super::super::target_relative_out_dir_suffix(Path::new(source))
                {
                    *remap = format!("\0managed-out-dir-remap:{suffix}={destination}");
                }
            }
        }
    }
    remaps.sort_unstable();
}

/// The request shortcut skips context construction, so it needs to see a
/// tool replacement even while all sources and the literal argv are unchanged.
pub(in crate::daemon::server) fn salt_request_with_tool_stamps(
    hash: &mut StreamHasher,
    compiler: &Path,
    args: &[String],
    cwd: &Path,
) {
    let Ok(nested) = crate::compiler::dylint_inner_rustc_args(&compiler.to_string_lossy(), args)
    else {
        return;
    };
    hash_tool_stamp(hash, &cwd.join(compiler));
    let args = match nested {
        Some((inner, args)) => {
            hash_tool_stamp(hash, &cwd.join(inner));
            args
        }
        None => args,
    };
    if args
        .iter()
        .any(|arg| arg.starts_with("-Clinker=") || arg.starts_with("linker="))
    {
        let parsed = crate::depgraph::parse_rustc_args(args, cwd);
        if super::link_key::linked_product(&parsed).is_some() {
            if let Some(linker) = parsed.linker {
                hash_tool_stamp(hash, linker.as_path());
            }
        }
    }
}

fn hash_tool_stamp(hash: &mut StreamHasher, path: &Path) {
    if let Some(stamp) = super::super::compiler_hash::CompilerFileStamp::read(path) {
        stamp.hash_request(hash);
    }
}

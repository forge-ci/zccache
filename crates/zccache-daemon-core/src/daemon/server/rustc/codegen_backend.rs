//! Key a codegen backend plugin by its content, not its path (soldr#5172).
//!
//! `-Zcodegen-backend=<value>` is not a flag the rustc parser models, so it
//! lands verbatim in `unknown_flags`, which the context key hashes. A plugin
//! path there makes the key depend on where the plugin is installed: the same
//! Forge bytes under `/__w/_temp/...` in a container job and under
//! `/home/runner/work/_temp/...` outside one (or in an upper versus a lower
//! toolchain layer) produced different keys and never shared an entry.
//!
//! rustc loads the backend from a file when the value contains a `.`, and
//! otherwise treats it as the name of a built-in backend (`llvm`,
//! `cranelift`). A file value is rewritten to `content:<hash of the plugin>`,
//! so equal bytes share a key at any path and different bytes still split it.
//! A built-in name is left as is. An unreadable plugin keeps its path: rustc
//! fails to load it anyway, and no content can be claimed for it.

use std::path::Path;

use crate::core::NormalizedPath;
use crate::depgraph::RustcParsedArgs;
use crate::hash::ContentHash;

const JOINED: &str = "-Zcodegen-backend=";
const SPLIT: &str = "-Z codegen-backend=";

/// Each plugin path named by a `-Zcodegen-backend` flag, with the flag's
/// index in `unknown_flags`.
pub(super) fn plugin_paths(args: &RustcParsedArgs, cwd: &Path) -> Vec<(usize, NormalizedPath)> {
    args.unknown_flags
        .iter()
        .enumerate()
        .filter_map(|(index, flag)| {
            let value = flag
                .strip_prefix(JOINED)
                .or_else(|| flag.strip_prefix(SPLIT))?;
            value
                .contains('.')
                .then(|| (index, NormalizedPath::new(cwd.join(value))))
        })
        .collect()
}

/// Replace each resolved plugin path by its content identity.
pub(super) fn key_by_content(
    args: &mut RustcParsedArgs,
    resolved: impl IntoIterator<Item = (usize, Option<ContentHash>)>,
) {
    let mut changed = false;
    for (index, hash) in resolved {
        if let Some(hash) = hash {
            args.unknown_flags[index] = format!("{JOINED}content:{}", hash.to_hex());
            changed = true;
        }
    }
    if changed {
        // The parser sorts this collection for deterministic hashing.
        args.unknown_flags.sort();
    }
}

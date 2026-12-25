//! Resolve rustc metadata's named transitive inputs before every cache lookup.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rayon::prelude::*;

use crate::core::NormalizedPath;
use crate::depgraph::{ExternCrate, NATIVE_INPUT_PREFIX};
use crate::fscache::{FileMetadata, MetadataCache};
use crate::hash::ContentHash;

use super::super::SharedState;
use super::library_metadata::{self, Dependency, ProbeContext};
use super::BuildContextResult;

const INPUT_PREFIX: &str = "__zccache_rust_library__:";
const INVENTORY_MIN_EXTERNS: usize = 8;
const MAX_RELOCATED_STEMS: usize = 16;
const UNRESOLVED_LIBRARY: &str = "unresolved transitive Rust library";

#[cfg(test)]
thread_local! {
    static CANDIDATE_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct DirectoryInventory {
    stamp: FileMetadata,
    names: HashSet<String>,
    paths: Arc<Vec<NormalizedPath>>,
}

type SearchDirectory = (NormalizedPath, Option<DirectoryInventory>);

impl DirectoryInventory {
    /// Whether a membership change is certain to show in the stamp. An image
    /// built with fixed timestamps (`mkfs.erofs -T0`) reports a zero ctime.
    fn stamp_tracks_changes(&self) -> bool {
        self.stamp.identity.file_id != 0 && self.stamp.identity.change_ns != 0
    }

    /// Whether `directory`, now stamped `fresh`, still holds the same names.
    fn is_current(&self, directory: &NormalizedPath, fresh: &FileMetadata) -> bool {
        // Listings of directories without a usable stamp are never memoized,
        // so comparing them reads the directory again.
        self.stamp.same_stamp(fresh)
            && (self.stamp_tracks_changes()
                || super::library_inventory::directory(directory)
                    .is_ok_and(|paths| paths.is_some_and(|paths| paths == self.paths)))
    }
}

/// Stats `path/.`, which fails unless the directory can be traversed.
fn stat_traversable(path: &Path) -> crate::core::Result<FileMetadata> {
    crate::core::path::with_exact_join(path, ".", MetadataCache::stat_file)
}

fn indexed_names(path: &NormalizedPath) -> Option<DirectoryInventory> {
    // Preserve direct lookup on directories that cannot be traversed.
    let stamp = stat_traversable(path.as_path()).ok()?;
    index_directory(path, stamp)
}

fn index_directory(path: &NormalizedPath, stamp: FileMetadata) -> Option<DirectoryInventory> {
    let paths = super::library_inventory::directory(path).ok()??;
    let names = paths
        .iter()
        .map(|path| {
            let name = path.file_name()?.to_str()?;
            name.is_ascii().then(|| name.to_ascii_lowercase())
        })
        .collect::<Option<_>>()?;
    Some(DirectoryInventory {
        stamp,
        names,
        paths,
    })
}

fn verify_directory_inventories(search: &[SearchDirectory]) -> Result<(), &'static str> {
    for (directory, inventory) in search {
        if let Some(inventory) = inventory {
            let fresh = stat_traversable(directory.as_path())
                .map_err(|_| "Rust search directory disappeared after inventory")?;
            if !inventory.is_current(directory, &fresh) {
                return Err("Rust search directory changed after inventory");
            }
        }
    }
    Ok(())
}

/// Precise recheck after a directory stamp change: every resolved stem must
/// still select exactly the files chosen during resolution. Relocated
/// selections (no preferred name existed) must still have no preferred name.
fn reverify_lookups<'a>(
    search: &[SearchDirectory],
    lookups: impl Iterator<Item = &'a (&'a str, &'a str, Vec<NormalizedPath>)>,
) -> Result<(), &'static str> {
    const CHANGED: &str = "Rust search directory changed after inventory";
    let direct: Vec<SearchDirectory> = search
        .iter()
        .map(|(path, _)| {
            if std::fs::metadata(path.as_path()).is_err() {
                return Err("Rust search directory disappeared after inventory");
            }
            Ok((path.clone(), None))
        })
        .collect::<Result<_, _>>()?;
    for (_, stem, selected) in lookups {
        match candidates(stem, &direct) {
            Ok(paths) if paths == *selected => {}
            Ok(_) => {
                // A relocated selection never matches its own stem's files,
                // so a preferred name appearing here is a genuine change.
                return Err(CHANGED);
            }
            Err(UNRESOLVED_LIBRARY) if !selected_matches_stem(stem, selected) => {}
            Err(_) => return Err(CHANGED),
        }
    }
    Ok(())
}

/// Whether `paths` were selected by `stem`'s own filename (not relocated).
fn selected_matches_stem(stem: &str, paths: &[NormalizedPath]) -> bool {
    paths.iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(base, _)| base == stem || base.strip_prefix("lib") == Some(stem))
    })
}

fn candidates(stem: &str, dirs: &[SearchDirectory]) -> Result<Vec<NormalizedPath>, &'static str> {
    let mut selected = Vec::new();
    let mut selected_directory = None;
    let names = [
        format!("lib{stem}.rmeta"),
        format!("lib{stem}.rlib"),
        format!("lib{stem}.so"),
        format!("lib{stem}.dylib"),
        format!("{stem}.dll"),
        format!("lib{stem}.dll"),
        format!("{stem}.dll.lib"),
        format!("lib{stem}.dll.lib"),
        format!("lib{stem}.dll.a"),
    ];
    let folded_names = names.each_ref().map(|name| name.to_ascii_lowercase());
    for (dir, inventory) in dirs {
        let mut files = Vec::new();
        for (name, folded) in names.iter().zip(&folded_names) {
            if name.is_ascii()
                && inventory
                    .as_ref()
                    .is_some_and(|inventory| !inventory.names.contains(folded))
            {
                continue;
            }
            let path = dir.join(name);
            #[cfg(test)]
            CANDIDATE_PROBES.with(|probes| probes.set(probes.get() + 1));
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => files.push(path),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("unreadable Rust library candidate"),
            }
        }
        if files.is_empty() {
            continue;
        }
        if selected_directory
            .as_ref()
            .is_some_and(|previous| previous != dir)
        {
            return Err("ambiguous Rust dependency search");
        }
        selected_directory = Some(dir.clone());
        selected.extend(files);
    }
    selected.sort();
    selected.dedup();
    if selected.is_empty() {
        return Err(UNRESOLVED_LIBRARY);
    }
    Ok(selected)
}

fn resolve(
    dependency: &Dependency,
    dirs: &[SearchDirectory],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<Vec<NormalizedPath>, &'static str> {
    let paths = match candidates(&dependency.stem, dirs) {
        Ok(paths) => paths,
        Err(UNRESOLVED_LIBRARY) => {
            return relocated_candidates(dependency, dirs, compiler, compiler_hash, files, probe);
        }
        Err(reason) => return Err(reason),
    };
    if !matches_identity(dependency, &paths, compiler, compiler_hash, files, probe)? {
        return Err("transitive Rust crate identity does not match");
    }
    Ok(paths)
}

fn matches_identity(
    dependency: &Dependency,
    paths: &[NormalizedPath],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<bool, &'static str> {
    // Prefer metadata for inspection: shipped sysroot rlibs may deliberately
    // omit their embedded metadata. Hash all co-located flavors below because
    // rustc can read rmeta for type checking and rlib/dylib bytes for codegen.
    let selected = paths
        .iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "rmeta"))
        .or_else(|| {
            paths
                .iter()
                .find(|path| path.extension().is_some_and(|ext| ext == "rlib"))
        })
        .or_else(|| {
            paths.iter().find(|path| {
                path.extension()
                    .is_some_and(|ext| matches!(ext.to_str(), Some("so" | "dylib" | "dll")))
            })
        })
        .ok_or("missing dependency metadata")?;
    let metadata = library_metadata::inspect(compiler, compiler_hash, selected, files, probe)?;
    Ok(metadata.stem == dependency.stem && metadata.hash == dependency.hash)
}

/// A cache hit may materialize metadata under a different Cargo filename.
/// Rustc can locate those files by crate name and exact embedded hash.
fn relocated_candidates(
    dependency: &Dependency,
    dirs: &[SearchDirectory],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<Vec<NormalizedPath>, &'static str> {
    let (crate_name, _) = dependency.stem.rsplit_once('-').ok_or(UNRESOLVED_LIBRARY)?;
    let mut stems = std::collections::BTreeSet::new();
    for (_, inventory) in dirs {
        let inventory = inventory.as_ref().ok_or(UNRESOLVED_LIBRARY)?;
        for path in inventory.paths.iter() {
            let Some(stem) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.rsplit_once('.'))
                .filter(|(_, extension)| {
                    matches!(*extension, "rmeta" | "rlib" | "so" | "dylib" | "dll")
                })
                .and_then(|(stem, extension)| {
                    if extension == "dll" && stem.starts_with(crate_name) {
                        Some(stem)
                    } else {
                        stem.strip_prefix("lib")
                    }
                })
                .filter(|stem| stem.starts_with(crate_name))
            else {
                continue;
            };
            stems.insert(stem);
            if stems.len() > MAX_RELOCATED_STEMS {
                return Err(UNRESOLVED_LIBRARY);
            }
        }
    }
    let mut selected = None;
    for stem in stems {
        let paths = candidates(stem, dirs)?;
        if matches_identity(dependency, &paths, compiler, compiler_hash, files, probe)?
            && selected.replace(paths).is_some()
        {
            return Err("ambiguous relocated Rust dependency search");
        }
    }
    selected.ok_or(UNRESOLVED_LIBRARY)
}

fn inputs(
    externs: &[ExternCrate],
    dirs: &[NormalizedPath],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<Vec<ExternCrate>, &'static str> {
    // Amortize the default sysroot inventory only across a large fanout. Small
    // graphs and explicit targets retain exact discovery and relocation reuse.
    if externs.len() >= INVENTORY_MIN_EXTERNS {
        for external in externs {
            if external.path.extension().is_some_and(|extension| {
                extension
                    .to_str()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rlib"))
            }) {
                let hash = files
                    .lookup_normalized(&external.path)
                    .map_err(|_| "unreadable Rust library")?;
                library_metadata::regular_archive(&external.path, hash, probe.probe_dir)?;
            }
        }
        if let Some(inputs) =
            super::library_inventory::inputs(dirs, compiler, compiler_hash, files, probe)?
        {
            return Ok(inputs);
        }
    }
    named_inputs(externs, dirs, compiler, compiler_hash, files, probe)
}

fn search_directories(
    dirs: &[NormalizedPath],
    sysroot: NormalizedPath,
    use_inventory: bool,
) -> Vec<SearchDirectory> {
    let mut paths = dirs.to_vec();
    if !paths.contains(&sysroot) {
        paths.push(sysroot);
    }
    let use_inventory = use_inventory && kernal_api::platform::host::target_is_linux();
    paths
        .into_iter()
        .map(|path| {
            // The index only rules out absent names. Always stat candidates
            // so symlinks and permissions retain their normal semantics.
            let inventory = use_inventory.then(|| indexed_names(&path)).flatten();
            (path, inventory)
        })
        .collect()
}

/// Inspect one `--extern`, reading the full metadata where rustc reads it.
///
/// For an rlib with only a metadata stub that is its `.rmeta`, which rustc
/// demands as a second `--extern`. Requiring the same here also means its bytes
/// are already in the cache key. Any doubt about the pair fails closed.
fn inspect_extern(
    external: &ExternCrate,
    externs: &[ExternCrate],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<std::sync::Arc<library_metadata::Metadata>, &'static str> {
    let library = &external.path;
    if library.extension().is_some_and(|ext| ext == "rlib") {
        let lookup = || {
            files
                .lookup_normalized(library)
                .map_err(|_| "unreadable Rust library")
        };
        let digest = lookup()?;
        let stub = super::library_stub::crate_hash(library.as_path())
            .map_err(|_| "unreadable Rust library")?;
        if let Some(hash) = stub {
            let full: NormalizedPath = library.with_extension("rmeta").into();
            if !externs.iter().any(|other| other.path == full) {
                return Err("metadata stub without its full metadata");
            }
            let metadata = library_metadata::inspect(compiler, compiler_hash, &full, files, probe)?;
            if metadata.hash != hash {
                return Err("metadata stub and full metadata differ");
            }
            if lookup()? != digest {
                return Err("Rust library changed during metadata inspection");
            }
            return Ok(metadata);
        }
    }
    library_metadata::inspect(compiler, compiler_hash, library, files, probe)
}

fn named_inputs(
    externs: &[ExternCrate],
    dirs: &[NormalizedPath],
    compiler: &NormalizedPath,
    compiler_hash: ContentHash,
    files: &MetadataCache,
    probe: ProbeContext<'_>,
) -> Result<Vec<ExternCrate>, &'static str> {
    let mut resolved = Vec::new();
    let roots = externs
        .par_iter()
        .map(|external| inspect_extern(external, externs, compiler, compiler_hash, files, probe))
        .collect::<Result<Vec<_>, _>>()?;
    let mut inspected = HashSet::new();
    let mut searches = std::collections::HashMap::new();
    let mut lookups: Vec<(&str, &str, Vec<NormalizedPath>)> = Vec::new();
    for metadata in &roots {
        // Each root carries the complete closure. Workspace links often repeat
        // the same sysroot crates in dozens of roots: verify each identity once
        // per request, while still rechecking directory membership on every hit.
        let dependencies = metadata
            .dependencies
            .iter()
            .filter(|dependency| {
                inspected.insert((
                    metadata.triple.as_str(),
                    dependency.stem.as_str(),
                    dependency.hash,
                ))
            })
            .collect::<Vec<_>>();
        if dependencies.is_empty() {
            continue;
        }
        let search = match searches.entry(metadata.triple.as_str()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let sysroot = library_metadata::target_directory(
                    compiler,
                    compiler_hash,
                    Some(&metadata.triple),
                    probe,
                )?;
                entry.insert(search_directories(
                    dirs,
                    sysroot,
                    dependencies.len() >= INVENTORY_MIN_EXTERNS,
                ))
            }
        };
        // rustc's crate-number table includes the complete external crate
        // closure, not only the producer's direct --extern declarations.
        let groups = dependencies
            .par_iter()
            .map(|dependency| {
                // An unused explicit alias need not participate in rustc's crate
                // lookup. Resolve each named dependency through its search paths.
                resolve(dependency, search, compiler, compiler_hash, files, probe)
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (dependency, paths) in dependencies.iter().zip(&groups) {
            lookups.push((
                metadata.triple.as_str(),
                dependency.stem.as_str(),
                paths.clone(),
            ));
        }
        for paths in groups {
            for path in paths {
                if path
                    .extension()
                    .is_some_and(|extension| extension == "rlib")
                {
                    super::native_inputs::require_regular_archive(path.as_path())?;
                }
                if resolved
                    .iter()
                    .any(|input: &ExternCrate| input.path == path)
                {
                    continue;
                }
                let hash = files
                    .lookup_normalized(&path)
                    .map_err(|_| "unreadable transitive Rust input")?;
                let filename = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("invalid Rust library filename")?;
                // Digest identity prevents concurrent same-basename inputs
                // sharing a dependency mapping, while preserving relocation
                // across target directories/worktrees with identical bytes.
                resolved.push(ExternCrate {
                    name: format!("{INPUT_PREFIX}{filename}:{hash}"),
                    path,
                });
            }
        }
    }
    // A parallel Cargo job can publish a preferred name after the snapshot.
    // Refuse cache reuse if any directory used for a negative lookup changed.
    for (triple, search) in &searches {
        if verify_directory_inventories(search).is_err() {
            // A sibling Cargo unit finishing into the shared `deps/` directory
            // changes its stamp without touching this unit's inputs
            // (zccache#2270). Re-run only the lookups this unit performed,
            // by direct stat, and refuse only if one of them now selects a
            // different file set.
            reverify_lookups(search, lookups.iter().filter(|(t, _, _)| t == triple))?;
        }
    }
    resolved.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(resolved)
}

/// Pathless `--extern` names admitted by
/// [`crate::compiler::is_sysroot_extern`], in argv order without duplicates.
fn sysroot_extern_names(args: &[String]) -> Vec<String> {
    let mut names = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let spec = if arg == "--extern" {
            args.next().map(String::as_str)
        } else {
            arg.strip_prefix("--extern=")
        };
        let Some(spec) = spec.filter(|spec| !spec.contains('=')) else {
            continue;
        };
        if crate::compiler::is_sysroot_extern(spec) {
            let name = spec.strip_prefix("noprelude:").unwrap_or(spec).to_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// The single library rustc selects for a toolchain crate in its default
/// target directory. The sysroot ships exactly one `lib<name>-<hash>` rlib
/// per crate; anything else is refused rather than guessed.
fn sysroot_library(name: &str, sysroot: &NormalizedPath) -> Result<NormalizedPath, &'static str> {
    let prefix = format!("lib{name}-");
    let mut found = None;
    for entry in std::fs::read_dir(sysroot.as_path())
        .map_err(|_| "unreadable default Rust target libraries")?
    {
        let entry = entry.map_err(|_| "unreadable default Rust target libraries")?;
        let path = NormalizedPath::from_dir_entry(&entry);
        let Some(file) = path.file_name().and_then(|file| file.to_str()) else {
            continue;
        };
        if file.starts_with(&prefix) && file.ends_with(".rlib") && found.replace(path).is_some() {
            return Err("ambiguous sysroot Rust library");
        }
    }
    found.ok_or("unresolved sysroot Rust library")
}

/// Resolution runs on the blocking lane, without retaining any data guard.
/// The normal extern-input machinery then verifies these paths on all hit and
/// publication lanes, and the daemon watcher tracks them like explicit inputs.
pub(in crate::daemon::server) async fn complete_context(
    state: &Arc<SharedState>,
    compilation: &crate::compiler::CacheableCompilation,
    result: &mut BuildContextResult,
    cwd: &Path,
    client_env: &[(String, String)],
) -> Result<(), &'static str> {
    let BuildContextResult::Rustc {
        rustc_args,
        rustc_ctx,
        ..
    } = result
    else {
        return Ok(());
    };
    let externs: Vec<_> = rustc_args
        .externs
        .iter()
        .filter(|input| !input.name.starts_with(NATIVE_INPUT_PREFIX))
        .cloned()
        .collect();
    let sysroot_names = sysroot_extern_names(&compilation.original_args);
    if externs.is_empty() && sysroot_names.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let dirs = rustc_args
        .search_paths
        .iter()
        .filter(|path| {
            matches!(
                path.kind,
                crate::depgraph::RustcSearchKind::Dependency
                    | crate::depgraph::RustcSearchKind::All
            )
        })
        .map(|path| &path.path)
        .filter(|path| seen.insert(*path))
        .cloned()
        .collect::<Vec<_>>();
    let compiler = super::rustc_identity_path(compilation, cwd);
    let compiler_hash = rustc_ctx.compiler_hash;
    let inventory_link = rustc_args.crate_types == ["staticlib"]
        && rustc_args.target.is_none()
        && !rustc_args.emit_types.iter().any(|kind| kind == "metadata")
        && !super::library_inventory::candidate(compilation.output_file.as_path());
    library_metadata::set_durable_dir(state.cache_dir.as_path());
    let state = Arc::clone(state);
    let target = rustc_args.target.clone();
    let probe_cwd = NormalizedPath::new(cwd);
    let probe_env = super::super::compiler_spawn::rustup_probe_env(client_env);
    let resolved = kernal_api::async_engine::launch_blocking(move || {
        let files = state.cache_system.metadata();
        let probe = ProbeContext {
            probe_dir: state.depfile_tmpdir.as_path(),
            cwd: probe_cwd.as_path(),
            env: &probe_env,
        };
        let mut sysroot_inputs = Vec::new();
        if !sysroot_names.is_empty() {
            let sysroot = library_metadata::target_directory(
                &compiler,
                compiler_hash,
                target.as_deref(),
                probe,
            )?;
            for name in &sysroot_names {
                let path = sysroot_library(name, &sysroot)?;
                let hash = files
                    .lookup_normalized(&path)
                    .map_err(|_| "unreadable sysroot Rust library")?;
                let filename = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or("invalid Rust library filename")?
                    .to_owned();
                // Rustc resolves the pathless extern in this sysroot. Shipped
                // sysroot rlibs need not carry inspectable metadata, and the
                // closure (std/core/alloc) is the same toolchain the compiler
                // identity already keys, so key the selected bytes only.
                sysroot_inputs.push(ExternCrate {
                    name: format!("{INPUT_PREFIX}{filename}:{hash}"),
                    path,
                });
            }
        }
        let mut resolved = if externs.is_empty() {
            Ok(Vec::new())
        } else if inventory_link {
            inputs(&externs, &dirs, &compiler, compiler_hash, files, probe)
        } else {
            named_inputs(&externs, &dirs, &compiler, compiler_hash, files, probe)
        }?;
        for input in sysroot_inputs {
            if !resolved.iter().any(|known| known.path == input.path) {
                resolved.push(input);
            }
        }
        resolved.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(resolved)
    })
    .await;
    match resolved {
        Ok(Ok(inputs)) => {
            for input in inputs {
                rustc_ctx.extern_crates.push((
                    input.name.clone(),
                    input.path.to_string_lossy().into_owned(),
                ));
                rustc_args.externs.push(input);
            }
            rustc_ctx.extern_crates.sort();
            Ok(())
        }
        Ok(Err(reason)) => Err(reason),
        Err(error) => {
            tracing::debug!(?error, "transitive Rust library inspection task failed");
            Err("Rust library inspection task failed")
        }
    }
}

#[cfg(test)]
#[path = "library_inputs_tests.rs"]
mod tests;

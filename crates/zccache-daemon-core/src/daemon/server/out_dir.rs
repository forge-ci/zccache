//! Rustc `OUT_DIR` uses whose path is only an input lookup location.
//!
//! Rustc dep-info records the value of `env!("OUT_DIR")`, but not its use site.
//! Normalizing it for arbitrary crates would serve stale artifacts when a crate
//! embeds the path itself (#1021).
//!
//! Two ways an `OUT_DIR` value becomes location-independent:
//!
//! * a narrow per-release certificate (below), kept for entries recorded
//!   before the general rule existed;
//! * the general rule (zccache#1955): `OUT_DIR` lies under the context's
//!   path-remapped worktree root and no compiler output contains the absolute
//!   `OUT_DIR` text. The output bytes are the ground truth for "the path was
//!   only used to find inputs" -- a crate that embeds `env!("OUT_DIR")` keeps
//!   the physical value and stays per-worktree. The verdict is learned when
//!   the entry is stored, and a lookup uses the root-relative value only when
//!   that is exactly what the entry recorded.
//!
//! An `OUT_DIR` outside the worktree root (an external `CARGO_TARGET_DIR`) is
//! not covered by the root remap, so it gets its own
//! `--remap-path-prefix=<OUT_DIR>=/zccache-out-dir/build/<unit>/out`
//! (zccache#2359). That keeps `include!`d generated paths out of the outputs,
//! letting the same output-text proof pass across checkouts; the destination
//! is keyed instead of the physical path and mapped back in diagnostics.

use super::*;
use sha2::{Digest, Sha256};

enum SourceAttestation<'a> {
    Listed(&'a [(&'a str, &'a str)]),
    RustTreeSha256(&'a str),
}

struct PathOnlyCertificate<'a> {
    package_name: &'a str,
    version: &'a str,
    sources: SourceAttestation<'a>,
    generated_name: &'a str,
    generated_sha256: &'a str,
    required_includes: &'a [&'a str],
    cache_value: &'a str,
}

#[derive(Debug)]
pub(super) struct CertifiedOutDir {
    pub(super) path: String,
    /// The one generated input a certificate attests, or `None` when the
    /// root-relative rule applies and every dep-info path under `OUT_DIR` is
    /// rebased.
    pub(super) generated_name: Option<&'static str>,
}

/// Identity value for an `OUT_DIR` proven to be an input lookup location
/// under the worktree root. Versioned so a rule change re-keys cleanly.
const ROOT_RELATIVE_OUT_DIR_PREFIX: &str = "zccache:root-relative-out-dir:v1:";
/// Identity value for a Cargo `OUT_DIR` outside the remapped root, proven to
/// be an input lookup location (zccache#2269).
const TARGET_RELATIVE_OUT_DIR_PREFIX: &str = "zccache:target-relative-out-dir:v1:";

const PATH_ONLY_OUT_DIR_VALUE: &str = "zccache:path-only-out-dir:libsqlite3-sys-0.30.1:v1";
const LIBSQLITE3_SYS_SOURCES: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "7efb61223be16f97bb65c4541e0c37b97c624b06356d18041654e30b27fb4114",
    ),
    (
        "src/error.rs",
        "c09656237b7e51eec9cac261de83555e60c401071eeaecb7649f8e94b769c156",
    ),
    (
        "build.rs",
        "11bebc3787657749279375ab2e875e52259f995dce8916b4907103975e2a76ee",
    ),
];
const LIBSQLITE3_SYS_CERTIFICATE: PathOnlyCertificate<'static> = PathOnlyCertificate {
    package_name: "libsqlite3-sys",
    version: "0.30.1",
    sources: SourceAttestation::Listed(LIBSQLITE3_SYS_SOURCES),
    generated_name: "bindgen.rs",
    generated_sha256: "8a77e8d566d1637a551ab4e35837e016f6132aa64e9c92fd07b1039898734559",
    required_includes: &["src/error.rs"],
    cache_value: PATH_ONLY_OUT_DIR_VALUE,
};
const SERDE_CORE_CERTIFICATE: PathOnlyCertificate<'static> = PathOnlyCertificate {
    package_name: "serde_core",
    version: "1.0.228",
    sources: SourceAttestation::RustTreeSha256(
        "cee65f0f50fc6839a93d386652a2c5b75ad44df80c80541b9dba892749042ba1",
    ),
    generated_name: "private.rs",
    generated_sha256: "27ad1b5fb4eebeb1da6419cbfad3ac1922ed1d817fcbab0a1dae1bdfd38d8307",
    required_includes: &[],
    cache_value: "zccache:path-only-out-dir:serde_core-1.0.228:v1",
};
const SERDE_CERTIFICATE: PathOnlyCertificate<'static> = PathOnlyCertificate {
    package_name: "serde",
    version: "1.0.228",
    sources: SourceAttestation::RustTreeSha256(
        "1e12c2c58a2c172af6b651a6e10e1837259adffdb3e4f44fdab39123562b540b",
    ),
    generated_name: "private.rs",
    generated_sha256: "f8e9470772811a1bdcd201fb21e14cbf37a57d192b38cd98f66bd4a83442c26b",
    required_includes: &[],
    cache_value: "zccache:path-only-out-dir:serde-1.0.228:v1",
};
const CERTIFICATES: &[PathOnlyCertificate<'static>] = &[
    LIBSQLITE3_SYS_CERTIFICATE,
    SERDE_CORE_CERTIFICATE,
    SERDE_CERTIFICATE,
];

/// Value used only for zccache artifact identity. The caller must still pass
/// the physical `OUT_DIR` to rustc and preserve its physical dep-info for Cargo.
pub(super) fn rustc_env_dep_cache_value(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
) -> Option<String> {
    if name == "OUT_DIR" {
        if let Some(certificate) = matching_certificate(client_env, source_path, resolved_includes)
        {
            return Some(certificate.cache_value.to_string());
        }
    }
    rustc_env_dep_value(client_env, name).map(str::to_owned)
}

/// Value used for artifact identity when a successful compile is stored.
///
/// Records the root-relative `OUT_DIR` only after proving, from the compiler's
/// own outputs, that the absolute path did not leak into them.
pub(super) fn rustc_env_dep_store_value(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    key_root: Option<&Path>,
    outputs: &[RustcOutputFile],
) -> Option<String> {
    if name == "OUT_DIR"
        && matching_certificate(client_env, source_path, resolved_includes).is_none()
    {
        if let Some(candidate) = root_relative_out_dir_value(client_env, key_root) {
            let physical = rustc_env_dep_value(client_env, "OUT_DIR").unwrap_or_default();
            if outputs_omit_text(outputs, physical) {
                return Some(candidate);
            }
        }
    } else if let Some(candidate) =
        portable_manifest_env_store_value(client_env, name, key_root, outputs)
    {
        return Some(candidate);
    }
    rustc_env_dep_cache_value(client_env, name, source_path, resolved_includes)
}

/// Value used for artifact identity when an existing entry is checked.
///
/// `recorded` is [`recorded_root_relative_env_deps`], resolved by the caller
/// *before* it enters the depgraph: the check paths invoke this from inside a
/// held context guard, and reading the graph again from there deadlocks the
/// compile. Root-relative values are used only when the entry recorded
/// exactly them, i.e. a prior compile proved the path absent from its outputs;
/// every other entry keeps its certificate or physical value.
pub(super) fn rustc_env_dep_lookup_value(
    recorded: &RecordedRootRelativeEnvDeps,
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
) -> Option<String> {
    match name {
        "OUT_DIR" => {
            if let Some(candidate) = recorded.out_dir.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        "CARGO_MANIFEST_DIR" => {
            if let Some(candidate) = recorded.manifest_dir.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        "CARGO_MANIFEST_PATH" => {
            if let Some(candidate) = recorded.manifest_path.as_deref() {
                return Some(candidate.to_owned());
            }
        }
        _ => {}
    }
    rustc_env_dep_cache_value(client_env, name, source_path, resolved_includes)
}

/// `OUT_DIR` relative to the remapped worktree root, or `None` when path
/// remapping is off or `OUT_DIR` lies outside the root (a target dir outside
/// the checkout cannot be rebased, so it keeps its physical identity).
pub(super) fn root_relative_out_dir_value(
    client_env: Option<&[(String, String)]>,
    key_root: Option<&Path>,
) -> Option<String> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let out_dir = Path::new(rustc_env_dep_value(client_env, "OUT_DIR")?);
    if !out_dir.is_absolute() {
        return None;
    }
    if let Some(relative) = key_root.and_then(|root| out_dir.strip_prefix(root).ok()) {
        let relative = crate::core::path::normalize_for_key(relative);
        return (!relative.is_empty()).then(|| format!("{ROOT_RELATIVE_OUT_DIR_PREFIX}{relative}"));
    }
    // zccache#2269: a registry/git dependency's root is its own source
    // directory, while its `OUT_DIR` lives in each checkout's target dir.
    // Cargo names it `<target>/[<triple>/]<profile>/build/<pkg>-<hash>/out`,
    // where `<hash>` already covers the profile, target and build-script
    // unit. The same output-text proof as the root-relative rule applies.
    target_relative_out_dir_suffix(out_dir)
        .map(|suffix| format!("{TARGET_RELATIVE_OUT_DIR_PREFIX}{suffix}"))
}

/// `build/<pkg>-<hash>/out` (Cargo's classic layout) or
/// `build/<pkg>/<hash>/out` (the build-dir layout, zccache#2359) for a Cargo
/// build-script `OUT_DIR`.
pub(super) fn target_relative_out_dir_suffix(out_dir: &Path) -> Option<String> {
    if out_dir.file_name()? != "out" {
        return None;
    }
    let unit = out_dir.parent()?;
    let unit_name = unit.file_name()?.to_str()?;
    let above = unit.parent()?;
    if above.file_name()? == "build" {
        let (_, hash) = unit_name.rsplit_once('-')?;
        return is_cargo_unit_hash(hash).then(|| format!("build/{unit_name}/out"));
    }
    let package = above.file_name()?.to_str()?;
    (is_cargo_unit_hash(unit_name) && above.parent()?.file_name()? == "build")
        .then(|| format!("build/{package}/{unit_name}/out"))
}

fn is_cargo_unit_hash(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Remap destination prefix for a build-script `OUT_DIR` outside the
/// remapped worktree root (zccache#2359). The full destination appends the
/// target-relative suffix, so it is identical across checkouts and distinct
/// per build-script unit.
pub(super) const OUT_DIR_REMAP_TOKEN: &str = "/zccache-out-dir";

/// `(physical OUT_DIR, remap destination)` for a rustc unit whose `OUT_DIR`
/// lies outside `worktree_root` and has Cargo's shape, when path remapping is
/// on. The physical path is what rustc sees; the destination is what lands in
/// outputs and diagnostics instead.
pub(super) fn external_out_dir_remap<'a>(
    client_env: Option<&'a [(String, String)]>,
    worktree_root: &Path,
) -> Option<(&'a str, String)> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let physical = rustc_env_dep_value(client_env, "OUT_DIR")?;
    let out_dir = Path::new(physical);
    if !out_dir.is_absolute() || physical.contains('=') || out_dir.starts_with(worktree_root) {
        return None;
    }
    let suffix = target_relative_out_dir_suffix(out_dir)?;
    Some((physical, format!("{OUT_DIR_REMAP_TOKEN}/{suffix}")))
}

/// The remap destination for this request's `OUT_DIR`, if the auto remap
/// could have been injected; used to map diagnostics back on replay.
pub(super) fn out_dir_remap_destination(
    client_env: Option<&[(String, String)]>,
) -> Option<(String, String)> {
    if !path_remap_auto_enabled(client_env) {
        return None;
    }
    let physical = rustc_env_dep_value(client_env, "OUT_DIR")?;
    let out_dir = Path::new(physical);
    if !out_dir.is_absolute() {
        return None;
    }
    let suffix = target_relative_out_dir_suffix(out_dir)?;
    Some((
        format!("{OUT_DIR_REMAP_TOKEN}/{suffix}"),
        physical.to_owned(),
    ))
}

/// Key spelling of an injected `OUT_DIR` remap value (`<old>=<new>`): the
/// physical source is dropped when it is the `OUT_DIR` the destination names,
/// so two checkouts with different target dirs key the same. `None` for any
/// other remap.
pub(super) fn out_dir_remap_key_value(value: &str) -> Option<String> {
    let (old, new) = value.rsplit_once('=')?;
    let suffix = new.strip_prefix(OUT_DIR_REMAP_TOKEN)?.strip_prefix('/')?;
    let old = Path::new(old);
    (old.is_absolute() && target_relative_out_dir_suffix(old).as_deref() == Some(suffix))
        .then(|| format!("\0zccache-out-dir-remap={new}"))
}

/// Replace a remapped path prefix (the `OUT_DIR` remap destination, or an
/// in-root `OUT_DIR` under the root remap) with the physical path in compiler
/// output, line by line. JSON diagnostic lines match and get the JSON-escaped
/// spelling so Windows separators stay valid. Only whole path components
/// match: `./sub` is not found in `../sub` or `./subway`. `None` when nothing
/// matched.
pub(super) fn unmap_path_prefix(bytes: &[u8], mapped: &str, physical: &str) -> Option<Vec<u8>> {
    let json_escaped = |text: &str| {
        serde_json::to_string(text)
            .ok()
            .map(|quoted| quoted[1..quoted.len() - 1].to_owned())
    };
    let (json_mapped, json_physical) = (json_escaped(mapped)?, json_escaped(physical)?);
    let text_finder = memchr::memmem::Finder::new(mapped.as_bytes());
    let json_finder = memchr::memmem::Finder::new(json_mapped.as_bytes());
    if text_finder.find(bytes).is_none() && json_finder.find(bytes).is_none() {
        return None;
    }
    let mut replaced = false;
    let mut out = Vec::with_capacity(bytes.len() + physical.len());
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let json = line.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'{');
        let (finder, replacement) = if json {
            (&json_finder, json_physical.as_str())
        } else {
            (&text_finder, physical)
        };
        let mut cursor = 0;
        for at in finder.find_iter(line) {
            let end = at + finder.needle().len();
            let mid_path = at
                .checked_sub(1)
                .is_some_and(|before| matches!(line[before], b'.' | b'/' | b'\\'));
            let mid_name = line.get(end).is_some_and(|next| {
                next.is_ascii_alphanumeric() || matches!(next, b'_' | b'-' | b'.')
            });
            if mid_path || mid_name {
                continue;
            }
            out.extend_from_slice(&line[cursor..at]);
            out.extend_from_slice(replacement.as_bytes());
            cursor = end;
            replaced = true;
        }
        out.extend_from_slice(&line[cursor..]);
    }
    replaced.then_some(out)
}

/// Map a recorded dependency path beneath another checkout's `OUT_DIR` for
/// the same build-script unit onto this request's `OUT_DIR`, so a shared
/// entry verifies *this* checkout's generated files (zccache#2269).
/// `None` when the path needs no rebase.
pub(super) fn rebase_into_current_out_dir(
    path: &Path,
    client_env: Option<&[(String, String)]>,
) -> Option<NormalizedPath> {
    let current = Path::new(rustc_env_dep_value(client_env, "OUT_DIR")?);
    if path.starts_with(current) {
        return None;
    }
    let suffix = target_relative_out_dir_suffix(current)?;
    let text = crate::core::path::normalize_for_key(path);
    let marker = format!("/{suffix}/");
    let index = text.find(&marker)?;
    let rest = &text[index + marker.len()..];
    Some(NormalizedPath::new(current.join(rest)))
}

/// True when no compiler output other than dep-info contains `text`, in
/// either slash spelling. Dep-info always names `OUT_DIR` and is rebased on
/// replay; an unreadable output fails closed.
pub(super) fn outputs_omit_text(outputs: &[RustcOutputFile], text: &str) -> bool {
    if text.is_empty() || outputs.is_empty() {
        return false;
    }
    let spellings: Vec<String> = {
        let mut spellings = vec![text.to_owned()];
        let forward = text.replace('\\', "/");
        if forward != text {
            spellings.push(forward);
        }
        spellings
    };
    let finders: Vec<_> = spellings
        .iter()
        .map(|spelling| memchr::memmem::Finder::new(spelling.as_bytes()))
        .collect();
    outputs
        .iter()
        .filter(|output| {
            output
                .path
                .as_path()
                .extension()
                .is_none_or(|ext| ext != "d")
        })
        .all(|output| match std::fs::read(output.path.as_path()) {
            Ok(bytes) => finders.iter().all(|finder| finder.find(&bytes).is_none()),
            Err(_) => false,
        })
}

/// Physical `OUT_DIR` to replay in dep-info when a per-release certificate
/// matched. Absent proof must not authorize any dep-info transformation.
pub(super) fn certified_rustc_out_dir_from_certificate(
    state: &SharedState,
    context_key: &ContextKey,
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
) -> Option<CertifiedOutDir> {
    let path = rustc_env_dep_value(client_env, "OUT_DIR")?.to_owned();
    let includes = state.dep_graph.load().get_includes(context_key)?;
    let certificate = matching_certificate(client_env, source_path, &includes)?;
    Some(CertifiedOutDir {
        path,
        generated_name: Some(certificate.generated_name),
    })
}

fn matching_certificate(
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
) -> Option<&'static PathOnlyCertificate<'static>> {
    CERTIFICATES.iter().find(|certificate| {
        path_only_certificate_matches(client_env, source_path, resolved_includes, certificate)
    })
}

#[cfg(test)]
fn cache_value_with_certificate(
    client_env: Option<&[(String, String)]>,
    name: &str,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    certificate: &PathOnlyCertificate<'_>,
) -> Option<String> {
    if name == "OUT_DIR"
        && path_only_certificate_matches(client_env, source_path, resolved_includes, certificate)
    {
        return Some(certificate.cache_value.to_string());
    }
    rustc_env_dep_value(client_env, name).map(str::to_owned)
}

fn path_only_certificate_matches(
    client_env: Option<&[(String, String)]>,
    source_path: &Path,
    resolved_includes: &[NormalizedPath],
    certificate: &PathOnlyCertificate<'_>,
) -> bool {
    if !path_remap_auto_enabled(client_env)
        || client_env_value(client_env, "CARGO_PKG_NAME") != Some(certificate.package_name)
        || client_env_value(client_env, "CARGO_PKG_VERSION") != Some(certificate.version)
    {
        return false;
    }
    let Some(manifest) = client_env_value(client_env, "CARGO_MANIFEST_DIR") else {
        return false;
    };
    let manifest = Path::new(manifest);
    if !manifest.is_absolute()
        || NormalizedPath::new(source_path) != NormalizedPath::new(manifest.join("src/lib.rs"))
    {
        return false;
    }

    // A patched/future crate version must be audited independently. The
    // Serde packages have many source modules, so pin the complete Rust
    // source tree; libsqlite3-sys pins its three relevant files explicitly.
    match &certificate.sources {
        SourceAttestation::Listed(files) => {
            for &(relative, digest) in *files {
                let Ok(bytes) = std::fs::read(manifest.join(relative)) else {
                    return false;
                };
                if format!("{:x}", Sha256::digest(bytes)) != digest {
                    return false;
                }
            }
        }
        SourceAttestation::RustTreeSha256(expected) => {
            if rust_source_tree_sha256(manifest).as_deref() != Some(*expected) {
                return false;
            }
        }
    }

    let Some(out_dir) = rustc_env_dep_value(client_env, "OUT_DIR") else {
        return false;
    };
    let out_dir = Path::new(out_dir);
    if !out_dir.is_absolute() {
        return false;
    }
    let generated = out_dir.join(certificate.generated_name);
    let generated_path = NormalizedPath::new(&generated);
    if !resolved_includes.contains(&generated_path) {
        return false;
    }
    // The generated file can include another module without spelling OUT_DIR.
    // The dep-info rebase handles only the generated path, so every other
    // resolved include must be covered by the attested package sources.
    if resolved_includes.iter().any(|include| {
        if include == &generated_path {
            return false;
        }
        let attested = match &certificate.sources {
            SourceAttestation::Listed(files) => files.iter().any(|(relative, _)| {
                include == &NormalizedPath::new(manifest.join(relative))
            }),
            SourceAttestation::RustTreeSha256(_) => include
                .as_path()
                .strip_prefix(manifest)
                .ok()
                .is_some_and(|relative| {
                    relative.extension().is_some_and(|extension| extension == "rs")
                        && !relative.components().any(|component| {
                            matches!(component, std::path::Component::Normal(name) if name == "target" || name == ".git")
                        })
                }),
        };
        !attested
    }) {
        return false;
    }
    if certificate
        .required_includes
        .iter()
        .any(|relative| !resolved_includes.contains(&NormalizedPath::new(manifest.join(relative))))
    {
        return false;
    }
    let Ok(generated_bytes) = std::fs::read(&generated) else {
        return false;
    };
    // Exact generated output attestation closes lexical bypasses such as
    // `env ! ("OUT\u{5f}DIR")` that a byte blacklist cannot recognize.
    if format!("{:x}", Sha256::digest(&generated_bytes)) != certificate.generated_sha256 {
        return false;
    }
    // The build script may select/generate different bindings. Their bytes
    // remain in the depgraph key, but refuse a generated macro that could
    // read or embed OUT_DIR independently of the audited source line.
    for forbidden in [
        b"OUT_DIR".as_slice(),
        b"env!".as_slice(),
        b"option_env!".as_slice(),
        b"include!".as_slice(),
        b"include_str!".as_slice(),
        b"include_bytes!".as_slice(),
        b"macro_rules!".as_slice(),
    ] {
        if generated_bytes
            .windows(forbidden.len())
            .any(|window| window == forbidden)
        {
            return false;
        }
    }
    true
}

/// Hash each Rust source's slash-normalized relative name and bytes, sorted
/// by name. Symlinks and unreadable files fail closed. This pins every macro
/// definition in the audited Serde releases, not just their crate root.
fn rust_source_tree_sha256(manifest: &Path) -> Option<String> {
    let mut directories = vec![manifest.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_symlink() {
                return None;
            }
            let path = entry.path();
            if kind.is_dir() {
                if entry.file_name() != "target" && entry.file_name() != ".git" {
                    directories.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let relative = path.strip_prefix(manifest).ok()?;
                files.push((relative.to_string_lossy().replace('\\', "/"), path));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (relative, path) in files {
        hasher.update(relative.as_bytes());
        hasher.update([0]);
        hasher.update(std::fs::read(path).ok()?);
        hasher.update([0]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depgraph::{CacheVerdict, IncludeSearchPaths, ScanResult};
    use zccache_hash::hash_bytes;

    fn write(path: &Path, bytes: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, bytes).expect("fixture file");
    }

    fn context(source: &Path) -> CompileContext {
        CompileContext {
            source_file: NormalizedPath::new(source),
            include_search: IncludeSearchPaths::default(),
            defines: Vec::new(),
            undefines: Vec::new(),
            flags: Vec::new(),
            force_includes: Vec::new(),
            unknown_flags: Vec::new(),
            compiler_hash: hash_bytes(b"out-dir-test-compiler"),
        }
    }

    #[test]
    fn serde_style_source_tree_certificate_rejects_modified_source() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("crate");
        let source = root.join("src/lib.rs");
        let generated = root.join("target/out/private.rs");
        write(
            &source,
            "include!(concat!(env!(\"OUT_DIR\"), \"/private.rs\"));\n",
        );
        write(&root.join("build.rs"), "fn main() {}\n");
        write(&generated, "pub const PRIVATE: u32 = 7;\n");
        let generated_digest = format!("{:x}", Sha256::digest(b"pub const PRIVATE: u32 = 7;\n"));
        let tree_digest = rust_source_tree_sha256(&root).expect("source tree digest");
        let certificate = PathOnlyCertificate {
            package_name: "serde-style-test",
            version: "0.1.0",
            sources: SourceAttestation::RustTreeSha256(&tree_digest),
            generated_name: "private.rs",
            generated_sha256: &generated_digest,
            required_includes: &[],
            cache_value: "zccache:path-only-out-dir:serde-style-test:v1",
        };
        let env = vec![
            ("CARGO_PKG_NAME".to_string(), "serde-style-test".to_string()),
            ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
            (
                "CARGO_MANIFEST_DIR".to_string(),
                root.to_string_lossy().into_owned(),
            ),
            (
                "OUT_DIR".to_string(),
                generated
                    .parent()
                    .expect("out dir")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
        ];
        let includes = [NormalizedPath::new(&generated)];
        assert!(path_only_certificate_matches(
            Some(&env),
            &source,
            &includes,
            &certificate,
        ));
        let sibling = root.join("target/out/sibling.rs");
        write(&generated, "mod sibling;\n");
        write(&sibling, "pub const SIBLING: u32 = 9;\n");
        assert!(
            !path_only_certificate_matches(
                Some(&env),
                &source,
                &[
                    NormalizedPath::new(&generated),
                    NormalizedPath::new(&sibling)
                ],
                &certificate,
            ),
            "a sibling include under OUT_DIR cannot be rebased by this certificate"
        );
        let external = temp.path().join("shared.rs");
        write(&external, "pub const PATH: &str = env!(\"OUT_DIR\");\n");
        write(
            &generated,
            &format!("#[path = \"{}\"] mod shared;\n", external.display()),
        );
        assert!(
            !path_only_certificate_matches(
                Some(&env),
                &source,
                &[
                    NormalizedPath::new(&generated),
                    NormalizedPath::new(&external)
                ],
                &certificate,
            ),
            "an unaudited external module may embed OUT_DIR"
        );
        write(
            &generated,
            r#"pub const PATH: &str = env ! ("OUT\u{5f}DIR");"#,
        );
        assert!(
            !path_only_certificate_matches(Some(&env), &source, &includes, &certificate),
            "generated Rust can spell env! and OUT_DIR without literal substrings"
        );
        write(&source, "pub const PATH: &str = env!(\"OUT_DIR\");\n");
        assert!(!path_only_certificate_matches(
            Some(&env),
            &source,
            &includes,
            &certificate,
        ));
    }

    /// #1749: a certified include-only OUT_DIR use must hit in B, and a
    /// changed generated input must still miss. The same certificate check
    /// is used by the daemon's store, slow-check, and fast-hit paths.
    #[test]
    fn perf_certified_out_dir_include_reuses_sibling_worktree() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = "mod error;\ninclude!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n";
        let error = "pub const ERROR: u32 = 1;\n";
        let build = "fn main() {}\n";
        let source_digest = format!("{:x}", Sha256::digest(source.as_bytes()));
        let error_digest = format!("{:x}", Sha256::digest(error.as_bytes()));
        let build_digest = format!("{:x}", Sha256::digest(build.as_bytes()));
        let generated_digest = format!("{:x}", Sha256::digest(b"pub const GENERATED: u32 = 7;\n"));
        let sources = [
            ("src/lib.rs", source_digest.as_str()),
            ("src/error.rs", error_digest.as_str()),
            ("build.rs", build_digest.as_str()),
        ];
        let certificate = PathOnlyCertificate {
            package_name: "out-dir-test",
            version: "0.1.0",
            sources: SourceAttestation::Listed(&sources),
            generated_name: "generated.rs",
            generated_sha256: &generated_digest,
            required_includes: &["src/error.rs"],
            cache_value: "zccache:path-only-out-dir:test:v1",
        };
        let graph = DepGraph::new();
        let key = ContextKey::from_raw([0x49; 32]);
        let mut roots = Vec::new();
        let mut source_paths = Vec::new();
        let mut generated_paths = Vec::new();
        let mut includes = Vec::new();
        let mut environments = Vec::new();
        for name in ["a", "b"] {
            let root = temp.path().join(name);
            let source_path = root.join("src/lib.rs");
            let generated = root.join("target/out/generated.rs");
            let error_path = root.join("src/error.rs");
            write(&source_path, source);
            write(&error_path, error);
            write(&root.join("build.rs"), build);
            write(&generated, "pub const GENERATED: u32 = 7;\n");
            let current_includes = vec![
                NormalizedPath::new(&error_path),
                NormalizedPath::new(&generated),
            ];
            let env = vec![
                ("CARGO_PKG_NAME".to_string(), "out-dir-test".to_string()),
                ("CARGO_PKG_VERSION".to_string(), "0.1.0".to_string()),
                (
                    "CARGO_MANIFEST_DIR".to_string(),
                    root.to_string_lossy().into_owned(),
                ),
                (
                    "OUT_DIR".to_string(),
                    generated
                        .parent()
                        .expect("out dir")
                        .to_string_lossy()
                        .into_owned(),
                ),
                ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            ];
            assert!(path_only_certificate_matches(
                Some(&env),
                &source_path,
                &current_includes,
                &certificate
            ));
            roots.push(root);
            source_paths.push(source_path);
            generated_paths.push(generated);
            includes.push(current_includes);
            environments.push(env);
        }

        let hash_file = |path: &Path| Some(hash_bytes(&std::fs::read(path).expect("input")));
        let a = graph.register_rustc_with_key_and_root_result(
            key,
            context(&source_paths[0]),
            Some(NormalizedPath::new(&roots[0])),
            Vec::new(),
            None,
        );
        let artifact_a = graph
            .update_with_env(
                &a.map_key,
                ScanResult {
                    resolved: includes[0].clone(),
                    unresolved: Vec::new(),
                    has_computed: false,
                },
                hash_file,
                &["OUT_DIR".to_string()],
                |name| {
                    cache_value_with_certificate(
                        Some(&environments[0]),
                        name,
                        &source_paths[0],
                        &includes[0],
                        &certificate,
                    )
                },
            )
            .expect("warm A");
        let b = graph.register_rustc_with_key_and_root_result(
            key,
            context(&source_paths[1]),
            Some(NormalizedPath::new(&roots[1])),
            Vec::new(),
            None,
        );
        assert!(b.rebased_from_equivalent_root);
        assert!(matches!(
            graph.check_with_env(&b.map_key, |_| true, hash_file, |name| {
                cache_value_with_certificate(
                    Some(&environments[1]),
                    name,
                    &source_paths[1],
                    &includes[1],
                    &certificate,
                )
            }),
            CacheVerdict::Hit { artifact_key } if artifact_key == artifact_a
        ));

        write(
            &source_paths[1],
            "pub const PATH: &str = env!(\"OUT_DIR\");\n",
        );
        assert_eq!(
            cache_value_with_certificate(
                Some(&environments[1]),
                "OUT_DIR",
                &source_paths[1],
                &includes[1],
                &certificate,
            ),
            rustc_env_dep_value(Some(&environments[1]), "OUT_DIR").map(str::to_owned),
            "directly embedding OUT_DIR must keep the physical value"
        );
        write(&source_paths[1], source);

        write(
            &generated_paths[1],
            "pub const PATH: &str = env!(\"OUT_DIR\");\n",
        );
        assert_eq!(
            cache_value_with_certificate(
                Some(&environments[1]),
                "OUT_DIR",
                &source_paths[1],
                &includes[1],
                &certificate,
            ),
            rustc_env_dep_value(Some(&environments[1]), "OUT_DIR").map(str::to_owned),
            "generated source that reads OUT_DIR must not be certified"
        );

        write(&generated_paths[1], "pub const GENERATED: u32 = 8;\n");
        assert!(matches!(
            graph.check_with_env(
                &b.map_key,
                |_| true,
                hash_file,
                |name| {
                    cache_value_with_certificate(
                        Some(&environments[1]),
                        name,
                        &source_paths[1],
                        &includes[1],
                        &certificate,
                    )
                }
            ),
            CacheVerdict::HeadersChanged { .. }
        ));
    }

    fn remap_env(out_dir: &Path) -> Vec<(String, String)> {
        vec![
            ("ZCCACHE_PATH_REMAP".to_string(), "auto".to_string()),
            (
                "OUT_DIR".to_string(),
                out_dir.to_string_lossy().into_owned(),
            ),
        ]
    }

    fn output(path: &Path, bytes: &[u8]) -> RustcOutputFile {
        write(path, std::str::from_utf8(bytes).unwrap_or_default());
        RustcOutputFile {
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path: NormalizedPath::new(path),
            size: bytes.len() as u64,
        }
    }

    /// zccache#1955: two worktrees whose OUT_DIRs differ only by their root
    /// share one identity, as long as the outputs never contain the path.
    #[test]
    fn include_only_out_dir_is_root_relative_across_worktrees() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut values = Vec::new();
        for name in ["a", "b"] {
            let root = temp.path().join(name);
            let out_dir = root.join("target/debug/build/dep-0123/out");
            let rmeta = output(
                &root.join("target/debug/deps/libdep.rmeta"),
                b"no paths here",
            );
            let depinfo = output(
                &root.join("target/debug/deps/dep.d"),
                format!("# env-dep:OUT_DIR={}\n", out_dir.display()).as_bytes(),
            );
            let env = remap_env(&out_dir);
            values.push(rustc_env_dep_store_value(
                Some(&env),
                "OUT_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(&root),
                &[rmeta, depinfo],
            ));
        }
        assert_eq!(values[0], values[1], "{values:?}");
        assert_eq!(
            values[0].as_deref(),
            Some("zccache:root-relative-out-dir:v1:target/debug/build/dep-0123/out")
        );
    }

    /// A crate that embeds `env!("OUT_DIR")` keeps the physical value, so it
    /// can never be served to another worktree.
    #[test]
    fn embedded_out_dir_keeps_the_physical_value() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("a");
        let out_dir = root.join("target/debug/build/dep-0123/out");
        let rmeta = output(
            &root.join("target/debug/deps/libdep.rmeta"),
            format!("const P: &str = \"{}\";", out_dir.display()).as_bytes(),
        );
        let env = remap_env(&out_dir);
        let value = rustc_env_dep_store_value(
            Some(&env),
            "OUT_DIR",
            &root.join("src/lib.rs"),
            &[],
            Some(&root),
            &[rmeta],
        );
        assert_eq!(value.as_deref(), Some(out_dir.to_str().unwrap()));
    }

    /// Fail closed: remap off, OUT_DIR outside the root, or an unreadable
    /// output all keep the physical value.
    #[test]
    fn root_relative_out_dir_requires_remap_root_and_readable_outputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("a");
        let out_dir = root.join("target/out");
        let rmeta = output(&root.join("target/libdep.rmeta"), b"clean");
        let physical = Some(out_dir.to_string_lossy().into_owned());

        let remap_off = vec![(
            "OUT_DIR".to_string(),
            out_dir.to_string_lossy().into_owned(),
        )];
        let store = |env: &[(String, String)], key_root: &Path, outputs: &[RustcOutputFile]| {
            rustc_env_dep_store_value(
                Some(env),
                "OUT_DIR",
                &root.join("src/lib.rs"),
                &[],
                Some(key_root),
                outputs,
            )
        };
        assert_eq!(
            store(&remap_off, &root, std::slice::from_ref(&rmeta)),
            physical
        );
        let elsewhere = temp.path().join("elsewhere");
        assert_eq!(
            store(
                &remap_env(&out_dir),
                &elsewhere,
                std::slice::from_ref(&rmeta)
            ),
            physical
        );
        let missing = RustcOutputFile {
            name: "libgone.rmeta".to_string(),
            path: NormalizedPath::new(root.join("target/libgone.rmeta")),
            size: 0,
        };
        assert_eq!(
            store(&remap_env(&out_dir), &root, &[rmeta, missing]),
            physical
        );
    }

    /// zccache#2269: a registry crate (root = its source dir) built in two
    /// checkouts records the same target-relative `OUT_DIR`, and a recorded
    /// generated file is verified at this checkout's `OUT_DIR`.
    #[test]
    fn registry_out_dir_is_target_relative_across_checkouts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let registry = temp.path().join("registry/dep-1.0.0");
        let mut values = Vec::new();
        for checkout in ["a/target", "b-longer/target/proof-1"] {
            let out_dir = temp
                .path()
                .join(checkout)
                .join("debug/build/dep-0123456789abcdef/out");
            let rmeta = output(&temp.path().join(checkout).join("libdep.rmeta"), b"clean");
            values.push(rustc_env_dep_store_value(
                Some(&remap_env(&out_dir)),
                "OUT_DIR",
                &registry.join("src/lib.rs"),
                &[],
                Some(&registry),
                &[rmeta],
            ));
        }
        assert_eq!(values[0], values[1]);
        assert_eq!(
            values[0].as_deref(),
            Some("zccache:target-relative-out-dir:v1:build/dep-0123456789abcdef/out")
        );
        let current = temp
            .path()
            .join("b/target/debug/build/dep-0123456789abcdef/out");
        let recorded = temp
            .path()
            .join("a/target/debug/build/dep-0123456789abcdef/out/gen/x.rs");
        assert_eq!(
            rebase_into_current_out_dir(&recorded, Some(&remap_env(&current))),
            Some(NormalizedPath::new(current.join("gen/x.rs")))
        );
        assert_eq!(
            rebase_into_current_out_dir(&current.join("x.rs"), Some(&remap_env(&current))),
            None
        );
    }
}

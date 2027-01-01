//! Cache verdict computation: `check`, `check_diagnostic`, `try_fast_hit`.
//!
//! Carved out of `mod.rs` to keep each file under the 1k-LOC guard.

use std::path::Path;
use std::sync::atomic::Ordering;

use zccache_core::NormalizedPath;
use zccache_hash::ContentHash;

use super::super::context::{
    compute_artifact_key_with, compute_rustc_artifact_key_with_root_with,
    fold_rustc_env_deps_into_artifact_key, ArtifactKey, ContextKey,
};
use super::super::snapshot::now_unix_ms;
use super::{
    collect_rustc_env_hashes, collect_rustc_extern_hashes, drifted_paths, format_drift_for_log,
    CacheVerdict, ContextEntry, ContextState, DepGraph,
};

fn rust_module_alternative_may_exist(path: &Path) -> bool {
    if path.extension() != Some(std::ffi::OsStr::new("rs")) {
        return false;
    }
    let alternative = if path.file_name() == Some(std::ffi::OsStr::new("mod.rs")) {
        let Some(directory) = path.parent().filter(|parent| parent.file_name().is_some()) else {
            return true;
        };
        let mut name = directory.file_name().unwrap_or_default().to_os_string();
        name.push(".rs");
        NormalizedPath::new(directory).with_file_name(name)
    } else {
        NormalizedPath::new(path).with_extension("").join("mod.rs")
    };
    !matches!(
        std::fs::symlink_metadata(alternative),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn input_matches(
    path: &NormalizedPath,
    recorded: &[(NormalizedPath, ContentHash)],
    get_hash: &impl Fn(&Path) -> Option<ContentHash>,
    is_fresh: &impl Fn(&Path) -> bool,
) -> bool {
    // A measured hash is stronger evidence than watcher silence. In
    // particular, an event may still be queued when the caller hashes an edit.
    match get_hash(path) {
        Some(current) => recorded
            .iter()
            .any(|(p, hash)| p == path && *hash == current),
        None => is_fresh(path),
    }
}

/// zccache#2275: a warm rustc context whose recomputed key differs while
/// every recorded source/module hash still matches and no env-dep moved.
///
/// The remaining key input is the `--extern` set, so only a dependency's
/// bytes changed (another target directory built it differently). The
/// include set rustc reads cannot depend on an extern that no recorded file
/// changed for, and the key covers the current extern hashes, so the key for
/// the current inputs is a legitimate lookup key, exactly like the env-dep
/// case. Returning `Cold` instead skipped the lookup: alternating two target
/// directories recompiled every time and journaled `context_not_found`.
///
/// The recorded hashes must be present, so an empty post-restart snapshot
/// (which `drifted_paths` cannot judge) keeps the conservative recompile.
fn extern_only_change(has_rustc_externs: bool, entry: &ContextEntry) -> bool {
    has_rustc_externs && entry.artifact_key.is_some() && !entry.last_file_hashes.is_empty()
}

impl DepGraph {
    /// [`Self::check_rustc_metadata_compat_diagnostic_with_env`] without an
    /// env lookup. For contexts with recorded env-deps this conservatively
    /// misses (safe direction); rustc callers should use the `_with_env`
    /// variant.
    pub fn check_rustc_metadata_compat_diagnostic<F, G>(
        &self,
        compat_key: &ContextKey,
        current_externs: &[(String, NormalizedPath)],
        is_fresh: F,
        get_hash: G,
    ) -> (CacheVerdict, String, Option<ContextKey>)
    where
        F: Fn(&Path) -> bool,
        G: Fn(&Path) -> Option<ContentHash>,
    {
        self.check_rustc_metadata_compat_diagnostic_with_env(
            compat_key,
            current_externs,
            is_fresh,
            get_hash,
            |_| None,
        )
    }

    pub fn check_rustc_metadata_compat_diagnostic_with_env<F, G, E>(
        &self,
        compat_key: &ContextKey,
        current_externs: &[(String, NormalizedPath)],
        is_fresh: F,
        get_hash: G,
        env_value: E,
    ) -> (CacheVerdict, String, Option<ContextKey>)
    where
        F: Fn(&Path) -> bool,
        G: Fn(&Path) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        let Some(actual_key) = self
            .rustc_check_metadata_compat
            .get(compat_key)
            .map(|entry| *entry)
        else {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility alias not registered".to_string(),
                None,
            );
        };

        let Some(candidate_externs) = self.rustc_extern_inputs(&actual_key) else {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility candidate has no extern inputs".to_string(),
                Some(actual_key),
            );
        };

        let entry = match self.contexts.get(&actual_key) {
            Some(e) => e,
            None => {
                return (
                    CacheVerdict::Cold,
                    "rustc metadata compatibility candidate context missing".to_string(),
                    Some(actual_key),
                );
            }
        };

        if entry.state == ContextState::Cold {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility candidate is cold".to_string(),
                Some(actual_key),
            );
        }
        if entry.has_computed_includes {
            return (
                CacheVerdict::NeedsPreprocessor,
                "rustc metadata compatibility candidate needs preprocessor".to_string(),
                Some(actual_key),
            );
        }
        let Some(artifact_key) = entry.artifact_key else {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility candidate has no artifact key".to_string(),
                Some(actual_key),
            );
        };

        let fresh_or_hash_match = |path: &NormalizedPath| {
            input_matches(path, &entry.last_file_hashes, &get_hash, &is_fresh)
        };

        if !fresh_or_hash_match(&entry.context.source_file) {
            return (
                CacheVerdict::HeadersChanged {
                    changed: vec![entry.context.source_file.clone()],
                },
                "rustc metadata compatibility source changed".to_string(),
                Some(actual_key),
            );
        }
        for header in &entry.resolved_includes {
            if !fresh_or_hash_match(header) {
                return (
                    CacheVerdict::HeadersChanged {
                        changed: vec![header.clone()],
                    },
                    format!(
                        "rustc metadata compatibility header changed: {}",
                        header.display()
                    ),
                    Some(actual_key),
                );
            }
        }
        for fi in &entry.context.force_includes {
            if !fresh_or_hash_match(fi) {
                return (
                    CacheVerdict::HeadersChanged {
                        changed: vec![fi.clone()],
                    },
                    format!(
                        "rustc metadata compatibility force-include changed: {}",
                        fi.display()
                    ),
                    Some(actual_key),
                );
            }
        }

        let Some(mut current_hashes) = collect_rustc_extern_hashes(current_externs, &get_hash)
        else {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility current extern hash missing".to_string(),
                Some(actual_key),
            );
        };
        let Some(mut candidate_hashes) = collect_rustc_extern_hashes(&candidate_externs, &get_hash)
        else {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility candidate extern hash missing".to_string(),
                Some(actual_key),
            );
        };
        current_hashes.sort_by(|a, b| a.0.cmp(&b.0));
        candidate_hashes.sort_by(|a, b| a.0.cmp(&b.0));
        if current_hashes != candidate_hashes {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility extern content differs".to_string(),
                Some(actual_key),
            );
        }

        // zccache#1021: the compat candidate serves its STORED artifact
        // key, so a changed env-dep value must refuse the alias instead of
        // shipping the artifact compiled under the old value.
        if !entry.rustc_env_deps.is_empty() {
            let current = collect_rustc_env_hashes(&entry.rustc_env_deps, &env_value);
            if current != entry.rustc_env_deps {
                return (
                    CacheVerdict::Cold,
                    "rustc metadata compatibility env-dep values changed".to_string(),
                    Some(actual_key),
                );
            }
        }

        // Comparing current and candidate externs is insufficient when both
        // name the same file that changed since the candidate was compiled.
        // Reuse the canonical artifact-key proof, releasing this DashMap
        // guard before that helper queries the context again.
        drop(entry);
        if self
            .try_fast_hit_for_artifact_with_env(
                &actual_key,
                &artifact_key.hash().to_hex(),
                &get_hash,
                &env_value,
            )
            .is_none()
        {
            return (
                CacheVerdict::Cold,
                "rustc metadata compatibility candidate inputs changed".to_string(),
                Some(actual_key),
            );
        }
        (
            CacheVerdict::Hit { artifact_key },
            "rustc metadata compatibility hit".to_string(),
            Some(actual_key),
        )
    }

    /// Check if a compilation can use cached output.
    ///
    /// `is_fresh` is called for each file path. It should query Layer 1
    /// (fscache) and return `true` if the file has not changed since last
    /// known state.
    ///
    /// `get_hash` retrieves the content hash for a file from Layer 1.
    pub fn check<F, G>(&self, key: &ContextKey, is_fresh: F, get_hash: G) -> CacheVerdict
    where
        F: Fn(&Path) -> bool,
        G: Fn(&Path) -> Option<ContentHash>,
    {
        self.check_with_env(key, is_fresh, get_hash, |_| None)
    }

    /// [`Self::check`] with an env lookup for rustc env-dep folding
    /// (zccache#1021). `env_value` resolves the CURRENT value of an env
    /// variable the crate read via `env!()`/`option_env!()` at its last
    /// compile; a changed value produces a different artifact key and a
    /// forced recompile instead of a stale hit.
    pub fn check_with_env<F, G, E>(
        &self,
        key: &ContextKey,
        is_fresh: F,
        get_hash: G,
        env_value: E,
    ) -> CacheVerdict
    where
        F: Fn(&Path) -> bool,
        G: Fn(&Path) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        let Some(key) = self.resolve_instance_key(key) else {
            // Diagnostic (#1154 / PR #1198): distinguish the three Cold exits.
            tracing::debug!(key = %key.hash().to_hex(), "check: cold (resolve_instance_key failed)");
            self.misses.fetch_add(1, Ordering::Relaxed);
            return CacheVerdict::Cold;
        };
        self.checks.fetch_add(1, Ordering::Relaxed);

        let rustc_externs = self.rustc_extern_inputs(&key);
        let mut entry = match self.contexts.get_mut(&key) {
            Some(e) => e,
            None => {
                tracing::debug!(key = %key.hash().to_hex(), "check: cold (no context entry for resolved key)");
                self.misses.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::Cold;
            }
        };

        entry.last_accessed_unix_ms = self.record_context_access(key, now_unix_ms());

        if entry.state == ContextState::Cold || entry.artifact_key.is_none() {
            tracing::debug!(
                key = %key.hash().to_hex(),
                artifact_key = ?entry.artifact_key.map(|k| k.hash().to_hex()),
                "check: cold (entry state is Cold or artifact key missing)"
            );
            self.misses.fetch_add(1, Ordering::Relaxed);
            return CacheVerdict::Cold;
        }

        if entry.has_computed_includes {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return CacheVerdict::NeedsPreprocessor;
        }

        // A measured hash takes precedence. Journal evidence is used only
        // when no hash was supplied. Matching hashes also preserve warm reuse
        // after restart, when the in-memory journal has no history.
        let fresh_or_hash_match = |path: &NormalizedPath| {
            input_matches(path, &entry.last_file_hashes, &get_hash, &is_fresh)
        };

        // Check source file freshness.
        let source_fresh = fresh_or_hash_match(&entry.context.source_file);

        // Check all headers.
        let mut changed_headers = Vec::new();
        for header in &entry.resolved_includes {
            if !fresh_or_hash_match(header) {
                changed_headers.push(header.clone());
            }
        }
        // Also check force-included files (PCH, -include).
        for fi in &entry.context.force_includes {
            if !fresh_or_hash_match(fi) {
                changed_headers.push(fi.clone());
            }
        }

        if !changed_headers.is_empty() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            entry.state = ContextState::Stale;
            return CacheVerdict::HeadersChanged {
                changed: changed_headers,
            };
        }

        // All headers fresh. Compute artifact key (using &Path to avoid NormalizedPath clones).
        // Issue #578: pre-size to avoid the ~10 reallocations that grow-from-zero
        // triggers for a typical 600-header cpp compile.
        let mut file_hashes: Vec<(&Path, ContentHash)> = Vec::with_capacity(
            1 + entry.resolved_includes.len() + entry.context.force_includes.len(),
        );

        if let Some(h) = get_hash(&entry.context.source_file) {
            file_hashes.push((&entry.context.source_file, h));
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return CacheVerdict::Cold;
        }

        for header in &entry.resolved_includes {
            if let Some(h) = get_hash(header) {
                file_hashes.push((header, h));
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::Cold;
            }
        }
        // Hash force-included files (PCH content must affect artifact key).
        for fi in &entry.context.force_includes {
            if let Some(h) = get_hash(fi) {
                file_hashes.push((fi, h));
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::Cold;
            }
        }

        // Set when a recorded rustc env-dep value differs from the current one.
        let mut env_snapshot = None;
        let artifact_key = if let Some(externs) = rustc_externs.as_deref() {
            let Some(mut extern_hashes) = collect_rustc_extern_hashes(externs, &get_hash) else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::Cold;
            };
            let base = compute_rustc_artifact_key_with_root_with(
                &entry.logical_key,
                &mut file_hashes,
                &mut extern_hashes,
                entry.key_root.as_deref(),
                |path, key_root| self.cached_normalize_key_path(path, key_root),
            );
            let mut env_hashes = collect_rustc_env_hashes(&entry.rustc_env_deps, &env_value);
            let changed = env_hashes != entry.rustc_env_deps;
            let folded = fold_rustc_env_deps_into_artifact_key(base, &mut env_hashes);
            if changed {
                env_snapshot = Some(env_hashes);
            }
            folded
        } else {
            compute_artifact_key_with(
                &entry.logical_key,
                &mut file_hashes,
                entry.key_root.as_deref(),
                |path, key_root| self.cached_normalize_key_path(path, key_root),
            )
        };

        if source_fresh {
            // Ultra-fast path: nothing changed at all.
            if entry.artifact_key == Some(artifact_key) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::Hit { artifact_key };
            }

            // Source is fresh-by-journal but the recomputed artifact key
            // doesn't match the one stored at last `update()`. Either a
            // file's hash drifted (watcher missed the event but the
            // content actually changed) or the `entry.artifact_key` was
            // unset to start with (`warm_context_with_no_artifact`).
            //
            // Issue #449: when a header file has drifted, the include set
            // it transitively pulls in may have shifted too — but
            // `entry.resolved_includes` still reflects the OLD set from
            // the previous `update()`. The read-side `artifact_key`
            // derived from that stale set is not a trustworthy lookup key
            // for the *current* source state, even though by blake3 a
            // matching stored artifact would have been compiled from the
            // same byte-stream set. Force a recompile + re-scan so the
            // depgraph refreshes `resolved_includes` and the artifact
            // gets stored under the write-side key derived from the
            // post-compile dependency set.
            let drifted = drifted_paths(
                &entry.last_file_hashes,
                file_hashes.iter().map(|(p, h)| (*p, h)),
            );
            if !drifted.is_empty() {
                self.misses.fetch_add(1, Ordering::Relaxed);
                entry.state = ContextState::Stale;
                return CacheVerdict::HeadersChanged { changed: drifted };
            }

            // Only a recorded rustc env-dep value moved: the key computed
            // from the CURRENT values is a legitimate lookup key (an earlier
            // build under these values may be stored). A miss compiles.
            if let Some(snapshot) = env_snapshot {
                entry.rustc_env_deps = snapshot;
                self.set_artifact_key(key, &mut entry, Some(artifact_key));
                self.hits.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::SourceChanged { artifact_key };
            }

            // zccache#2275: only an extern's bytes moved. See
            // `extern_only_change`.
            if extern_only_change(rustc_externs.is_some(), &entry) {
                self.set_artifact_key(key, &mut entry, Some(artifact_key));
                self.hits.fetch_add(1, Ordering::Relaxed);
                return CacheVerdict::SourceChanged { artifact_key };
            }

            self.misses.fetch_add(1, Ordering::Relaxed);
            CacheVerdict::Cold
        } else {
            // Fast path: only source changed, headers all fresh.
            if let Some(snapshot) = env_snapshot {
                entry.rustc_env_deps = snapshot;
            }
            self.set_artifact_key(key, &mut entry, Some(artifact_key));
            self.hits.fetch_add(1, Ordering::Relaxed);
            CacheVerdict::SourceChanged { artifact_key }
        }
    }

    /// Check if a compilation can use cached output, with diagnostic reason.
    ///
    /// Same logic as [`check()`](Self::check) but returns a reason string
    /// explaining why the verdict was reached (useful for session logs).
    pub fn check_diagnostic<F, G>(
        &self,
        key: &ContextKey,
        is_fresh: F,
        get_hash: G,
    ) -> (CacheVerdict, String)
    where
        F: Fn(&Path) -> bool,
        G: Fn(&Path) -> Option<ContentHash>,
    {
        self.check_diagnostic_with_env(key, is_fresh, get_hash, |_| None)
    }

    /// [`Self::check_diagnostic`] with an env lookup for rustc env-dep
    /// folding (zccache#1021). See [`Self::check_with_env`].
    pub fn check_diagnostic_with_env<F, G, E>(
        &self,
        key: &ContextKey,
        is_fresh: F,
        get_hash: G,
        env_value: E,
    ) -> (CacheVerdict, String)
    where
        F: Fn(&Path) -> bool,
        G: Fn(&Path) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        let Some(key) = self.resolve_instance_key(key) else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return (CacheVerdict::Cold, "context_key not registered".to_string());
        };
        self.checks.fetch_add(1, Ordering::Relaxed);

        let rustc_externs = self.rustc_extern_inputs(&key);
        let mut entry = match self.contexts.get_mut(&key) {
            Some(e) => e,
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return (CacheVerdict::Cold, "context_key not registered".to_string());
            }
        };

        entry.last_accessed_unix_ms = self.record_context_access(key, now_unix_ms());

        if entry.state == ContextState::Cold || entry.artifact_key.is_none() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return (
                CacheVerdict::Cold,
                "context cold or artifact key missing".to_string(),
            );
        }

        if entry.has_computed_includes {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return (
                CacheVerdict::NeedsPreprocessor,
                "has computed includes, needs preprocessor".to_string(),
            );
        }

        // See `check()` above for the rationale — content-hash fallback
        // catches the post-restart empty-journal case where every header
        // would otherwise look "changed".
        let fresh_or_hash_match = |path: &NormalizedPath| {
            input_matches(path, &entry.last_file_hashes, &get_hash, &is_fresh)
        };

        // Check source file freshness.
        let source_fresh = fresh_or_hash_match(&entry.context.source_file);

        // Check all headers.
        let mut changed_headers = Vec::new();
        for header in &entry.resolved_includes {
            if !fresh_or_hash_match(header) {
                changed_headers.push(header.clone());
            }
        }
        // Also check force-included files (PCH, -include).
        for fi in &entry.context.force_includes {
            if !fresh_or_hash_match(fi) {
                changed_headers.push(fi.clone());
            }
        }

        if !changed_headers.is_empty() {
            self.misses.fetch_add(1, Ordering::Relaxed);
            entry.state = ContextState::Stale;
            let names: Vec<String> = changed_headers
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            return (
                CacheVerdict::HeadersChanged {
                    changed: changed_headers,
                },
                format!("headers changed: [{}]", names.join(", ")),
            );
        }

        // All headers fresh. Compute artifact key.
        // Issue #578: pre-size to avoid grow-from-zero reallocations.
        let mut file_hashes = Vec::with_capacity(
            1 + entry.resolved_includes.len() + entry.context.force_includes.len(),
        );

        if let Some(h) = get_hash(&entry.context.source_file) {
            file_hashes.push((entry.context.source_file.clone(), h));
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return (
                CacheVerdict::Cold,
                format!(
                    "source hash missing: {}",
                    entry.context.source_file.display()
                ),
            );
        }

        for header in &entry.resolved_includes {
            if let Some(h) = get_hash(header) {
                file_hashes.push((header.clone(), h));
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return (
                    CacheVerdict::Cold,
                    format!("header hash missing: {}", header.display()),
                );
            }
        }
        // Hash force-included files (PCH content must affect artifact key).
        for fi in &entry.context.force_includes {
            if let Some(h) = get_hash(fi) {
                file_hashes.push((fi.clone(), h));
            } else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return (
                    CacheVerdict::Cold,
                    format!("force-include hash missing: {}", fi.display()),
                );
            }
        }

        let mut rustc_env_changed = false;
        let mut env_snapshot = None;
        let artifact_key = if let Some(externs) = rustc_externs.as_deref() {
            let Some(mut extern_hashes) = collect_rustc_extern_hashes(externs, &get_hash) else {
                self.misses.fetch_add(1, Ordering::Relaxed);
                return (CacheVerdict::Cold, "rustc extern hash missing".to_string());
            };
            let base = compute_rustc_artifact_key_with_root_with(
                &entry.logical_key,
                &mut file_hashes,
                &mut extern_hashes,
                entry.key_root.as_deref(),
                |path, key_root| self.cached_normalize_key_path(path, key_root),
            );
            let mut env_hashes = collect_rustc_env_hashes(&entry.rustc_env_deps, &env_value);
            rustc_env_changed = env_hashes != entry.rustc_env_deps;
            let folded = fold_rustc_env_deps_into_artifact_key(base, &mut env_hashes);
            if rustc_env_changed {
                env_snapshot = Some(env_hashes);
            }
            folded
        } else {
            compute_artifact_key_with(
                &entry.logical_key,
                &mut file_hashes,
                entry.key_root.as_deref(),
                |path, key_root| self.cached_normalize_key_path(path, key_root),
            )
        };

        if source_fresh {
            if entry.artifact_key == Some(artifact_key) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                let hex = &artifact_key.hash().to_hex()[..8];
                return (
                    CacheVerdict::Hit { artifact_key },
                    format!("hit: artifact_key={hex}"),
                );
            }
            // Source is "fresh" by watcher but artifact key differs.
            let old_hex = entry
                .artifact_key
                .as_ref()
                .map(|k| k.hash().to_hex()[..8].to_string())
                .unwrap_or_else(|| "none".to_string());

            let drifted = drifted_paths(
                &entry.last_file_hashes,
                file_hashes.iter().map(|(p, h)| (p, h)),
            );
            let file_count = file_hashes.len();

            // Issue #449: header (or source) content drifted under a
            // journal that still claims everything is fresh. The read-side
            // `artifact_key` is derived from `entry.resolved_includes`
            // which captures the *previous* compile's transitive include
            // set — that set may no longer match the current source state
            // (the changed header could have gained or lost an
            // `#include`). Returning `Hit` here would point the pipeline
            // at a predicted key that, when it coincidentally matches a
            // stored artifact, can serve a `.obj` whose compile didn't
            // actually use the current source state. Force the pipeline
            // through the cold-miss path: recompile, re-scan, re-store
            // under the write-side key derived from the post-compile
            // dependency set.
            if !drifted.is_empty() {
                self.misses.fetch_add(1, Ordering::Relaxed);
                entry.state = ContextState::Stale;
                let drift_info = format_drift_for_log(&drifted);
                return (
                    CacheVerdict::HeadersChanged { changed: drifted },
                    format!(
                        "drift: was={old_hex}, files={file_count}{drift_info} \
                         (journal reported fresh; recompile forced to refresh \
                         resolved_includes and store under the write-side key)"
                    ),
                );
            }

            if rustc_env_changed {
                // Only a recorded env-dep value moved: the key computed from
                // the CURRENT values is a legitimate lookup key (an earlier
                // build under these values may be stored). A miss compiles.
                self.hits.fetch_add(1, Ordering::Relaxed);
                self.set_artifact_key(key, &mut entry, Some(artifact_key));
                if let Some(snapshot) = env_snapshot {
                    entry.rustc_env_deps = snapshot;
                }
                return (
                    CacheVerdict::SourceChanged { artifact_key },
                    "rustc env dependency values changed; looking up the key for the current values"
                        .to_string(),
                );
            }

            if extern_only_change(rustc_externs.is_some(), &entry) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                self.set_artifact_key(key, &mut entry, Some(artifact_key));
                return (
                    CacheVerdict::SourceChanged { artifact_key },
                    format!(
                        "rustc extern inputs changed (was={old_hex}); looking up the key for the current externs"
                    ),
                );
            }

            self.misses.fetch_add(1, Ordering::Relaxed);
            (
                CacheVerdict::Cold,
                format!(
                    "artifact key missing or stale (was={old_hex}, files={file_count}); recompile forced",
                ),
            )
        } else {
            self.set_artifact_key(key, &mut entry, Some(artifact_key));
            if let Some(snapshot) = env_snapshot {
                entry.rustc_env_deps = snapshot;
            }
            self.hits.fetch_add(1, Ordering::Relaxed);
            (
                CacheVerdict::SourceChanged { artifact_key },
                "source content changed".to_string(),
            )
        }
    }

    /// Fast-path artifact key check: recompute the key from caller-provided
    /// hashes and compare against the stored key.  Returns `Some(key)` when
    /// they match (common cache-hit case), `None` otherwise.
    ///
    /// Compared to `check_diagnostic`, this method:
    /// - Uses a **shared** DashMap read (no write lock)
    /// - Skips redundant per-file journal freshness checks (caller already
    ///   stat-verified every file during the hash phase)
    /// - Avoids `NormalizedPath` clones by working with references into the entry
    ///
    /// Call this *after* hashing and *before* `check_diagnostic`.  On `None`,
    /// fall back to the full `check_diagnostic` for miss-reason diagnostics.
    pub fn try_fast_hit<G>(&self, key: &ContextKey, get_hash: G) -> Option<ArtifactKey>
    where
        G: Fn(&Path) -> Option<ContentHash>,
    {
        self.try_fast_hit_with_env(key, get_hash, |_| None)
    }

    /// [`Self::try_fast_hit`] with an env lookup for rustc env-dep folding
    /// (zccache#1021). See [`Self::check_with_env`].
    pub fn try_fast_hit_with_env<G, E>(
        &self,
        key: &ContextKey,
        get_hash: G,
        env_value: E,
    ) -> Option<ArtifactKey>
    where
        G: Fn(&Path) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        self.try_fast_hit_expected_with_env(key, None, |path| get_hash(path.as_path()), env_value)
    }

    /// Prove reuse of a particular fast entry's artifact, rather than just
    /// the graph's current artifact. Refused entries never count as hits.
    pub fn try_fast_hit_for_artifact_with_env<G, E>(
        &self,
        key: &ContextKey,
        expected_artifact: &str,
        get_hash: G,
        env_value: E,
    ) -> Option<ArtifactKey>
    where
        G: Fn(&Path) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        self.try_fast_hit_for_artifact_with_normalized_inputs(
            key,
            expected_artifact,
            |path| get_hash(path.as_path()),
            env_value,
        )
    }

    /// Validate a fast entry while borrowing the graph's normalized inputs.
    ///
    /// Callers with a normalized-path metadata cache or request memo can reuse
    /// each input's cached comparison key instead of normalizing it again for
    /// every translation unit. Fresh hashes and artifact identity are still
    /// checked exactly as by [`Self::try_fast_hit_for_artifact_with_env`].
    pub fn try_fast_hit_for_artifact_with_normalized_inputs<G, E>(
        &self,
        key: &ContextKey,
        expected_artifact: &str,
        get_hash: G,
        env_value: E,
    ) -> Option<ArtifactKey>
    where
        G: Fn(&NormalizedPath) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        self.try_fast_hit_expected_with_env(key, Some(expected_artifact), get_hash, env_value)
    }

    fn try_fast_hit_expected_with_env<G, E>(
        &self,
        key: &ContextKey,
        expected_artifact: Option<&str>,
        get_hash: G,
        env_value: E,
    ) -> Option<ArtifactKey>
    where
        G: Fn(&NormalizedPath) -> Option<ContentHash>,
        E: Fn(&str) -> Option<String>,
    {
        let key = self.resolve_instance_key(key)?;
        let rustc_externs = self.rustc_extern_inputs(&key);
        let entry = self.contexts.get(&key)?;

        if entry.state == ContextState::Cold || entry.has_computed_includes {
            return None;
        }

        let stored_key = entry.artifact_key.as_ref()?;
        // Hold the shared context guard across identity and input validation.
        // A newer graph artifact cannot authorize an older fast entry.
        if expected_artifact.is_some_and(|expected| stored_key.hash().to_hex() != expected) {
            return None;
        }

        let computed =
            self.hash_snapshot_key(&entry, rustc_externs.as_deref(), &get_hash, &env_value)?;

        if computed == *stored_key {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(computed)
        } else {
            None
        }
    }

    /// Probe a Rust artifact for a previously compiled input snapshot.
    /// The caller must still find and restore the resulting artifact. Its
    /// key covers the compiler context, exact dependency path set, current
    /// content hashes, resolved externs and recorded environment dependencies.
    pub fn prior_rustc_snapshot_key(
        &self,
        key: &ContextKey,
        get_hash: impl Fn(&Path) -> Option<ContentHash>,
        env_value: impl Fn(&str) -> Option<String>,
    ) -> Option<ArtifactKey> {
        let key = self.resolve_instance_key(key)?;
        let externs = self.rustc_extern_inputs(&key)?;
        let entry = self.contexts.get(&key)?;
        if entry.state == ContextState::Cold || entry.has_computed_includes {
            return None;
        }
        // Rust's dep-info lists the chosen module file, but omits the
        // alternative spelling that must remain absent for that resolution.
        if entry
            .resolved_includes
            .iter()
            .any(|include| rust_module_alternative_may_exist(include.as_path()))
        {
            return None;
        }
        self.hash_snapshot_key(
            &entry,
            Some(&externs),
            &|path| get_hash(path.as_path()),
            &env_value,
        )
    }

    fn hash_snapshot_key(
        &self,
        entry: &ContextEntry,
        rustc_externs: Option<&[(String, NormalizedPath)]>,
        get_hash: &impl Fn(&NormalizedPath) -> Option<ContentHash>,
        env_value: &impl Fn(&str) -> Option<String>,
    ) -> Option<ArtifactKey> {
        // Build file_hashes using references — zero NormalizedPath clones.
        let cap = 1 + entry.resolved_includes.len() + entry.context.force_includes.len();
        let mut file_hashes: Vec<(&Path, ContentHash)> = Vec::with_capacity(cap);

        file_hashes.push((
            &entry.context.source_file,
            get_hash(&entry.context.source_file)?,
        ));
        for header in &entry.resolved_includes {
            file_hashes.push((header.as_path(), get_hash(header)?));
        }
        for fi in &entry.context.force_includes {
            file_hashes.push((fi.as_path(), get_hash(fi)?));
        }

        Some(if let Some(externs) = rustc_externs {
            let mut extern_hashes = externs
                .iter()
                .map(|(name, path)| get_hash(path).map(|hash| (name.clone(), hash)))
                .collect::<Option<Vec<_>>>()?;
            let base = compute_rustc_artifact_key_with_root_with(
                &entry.logical_key,
                &mut file_hashes,
                &mut extern_hashes,
                entry.key_root.as_deref(),
                |path, key_root| self.cached_normalize_key_path(path, key_root),
            );
            let mut env_hashes = collect_rustc_env_hashes(&entry.rustc_env_deps, env_value);
            fold_rustc_env_deps_into_artifact_key(base, &mut env_hashes)
        } else {
            compute_artifact_key_with(
                &entry.logical_key,
                &mut file_hashes,
                entry.key_root.as_deref(),
                |path, key_root| self.cached_normalize_key_path(path, key_root),
            )
        })
    }
}

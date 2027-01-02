//! Compile request orchestration and terminal response handling.
use super::{
    await_artifact_publication_if_needed, begin_prepared_request, cc_requires_worktree_salt,
    certified_rustc_dep_info, clippy_conf_changed, diag_path_remap_state,
    discover_request_system_includes, hash_and_verify, hash_file, invalidate_depgraph_artifact,
    invalidate_missing_depgraph_artifact, journal_proves_fresh,
    materialize_cached_compile_hit_offloaded, maybe_store_rustc_error_artifact,
    miss_reason_for_verdict, parse_single_compile_request, prepare_request_arguments,
    record_context_key, record_dylint_input_hash, record_miss_reason, record_native_cpu_family,
    record_session_stat, request_cache_input_paths, run_compile_exec, run_compiler_direct,
    rust_remap_gate, rustc_context_key_root, rustc_env_dep_value, rustc_expected_outputs,
    store_successful_compile, try_depgraph_cached_hit, try_fast_hit, try_request_cache_hit,
    wait_for_startup_depgraph_load, write_session_log, Arc, BuildContextResult, CachedHitFailure,
    CachedHitPhases, CompileExecOutcome, CompileExecRequest, CompileExecResult, CompileRequest,
    DependencyDiscoveryMode, DepgraphHitProbe, FastHitProbe, HashSourceOutcome, HashVerifyInput,
    HashVerifyOutcome, NormalizedPath, OwnedCachedHitMaterializeRequest, ParsedRequestArguments,
    ParsedSingleRequest, Passthrough, Path, RequestCacheHitProbe, Response, RustRemapGate,
    StagedCompilePlan, StoreOutcomeRequest, SystemIncludesOutcome, UserDepFlags,
};

/// Handle a Compile request: parse args, check depgraph, run compiler or return cached.
pub(in crate::daemon::server::handle_compile) async fn handle_compile_request(
    req: CompileRequest<'_>,
) -> Response {
    let CompileRequest {
        state_arc,
        session_id,
        args,
        cwd,
        compiler_path,
        client_env,
        stdin,
    } = req;
    let executor_request = super::remote_exec::capture(args, client_env.as_deref());
    let state = state_arc;
    let compile_start = std::time::Instant::now();
    let request_started = std::time::SystemTime::now();
    let ParsedRequestArguments {
        sid,
        client_env,
        dependency_mode,
        worktree_root,
        effective_args,
        injected_args,
        request_cache_key_root,
    } = match prepare_request_arguments(
        state,
        session_id,
        compiler_path,
        args,
        cwd,
        client_env,
        &stdin,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };

    // Share one journal clock across this request's file hashes.
    let snap_clock = state.cache_system.current_clock();
    // Reuse a fresh entry for this exact compiler/args/root request.
    if let Some(response) = try_request_cache_hit(RequestCacheHitProbe {
        state,
        sid: &sid,
        compiler_path,
        effective_args: &effective_args,
        cwd,
        request_cache_key_root: &request_cache_key_root,
        client_env: client_env.as_deref(),
        compile_start,
        snap_clock,
    })
    .await
    {
        return response;
    }

    let (compiler, lineage, want_rust_miss_profile) =
        begin_prepared_request(state, &sid, session_id, compiler_path);

    let SystemIncludesOutcome {
        includes: system_includes,
        system_includes_ns,
        system_watch_ns,
        ..
    } = match discover_request_system_includes(
        state,
        &sid,
        &compiler,
        &lineage,
        want_rust_miss_profile,
        args,
        cwd,
        &client_env,
        &stdin,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(response) => return *response,
    };

    state.sessions.touch(&sid);
    let passthrough = Passthrough::new(args, &effective_args, injected_args);
    let ParsedSingleRequest {
        compilation,
        build_result,
        context_start: t1,
        cwd_path,
        source_path,
        output_path,
        client_env,
        stdin,
        parse_args_ns,
    } = match parse_single_compile_request(
        state_arc,
        state,
        &sid,
        &compiler,
        &effective_args,
        passthrough,
        cwd,
        worktree_root.as_ref(),
        system_includes,
        client_env,
        stdin,
        compile_start,
        dependency_mode,
    )
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };

    wait_for_startup_depgraph_load(state, &sid).await;

    record_native_cpu_family(&build_result);
    let default_key_root = worktree_root.clone().unwrap_or_else(|| cwd_path.clone());
    // Issue #474: PCH (output ends in .pch / .gch) and MSVC compiles must
    // get a per-worktree cache key — the compiler embeds absolute paths in
    // the artifact in a form the `-ffile-prefix-map` family can't scrub.
    // See `keys::requires_worktree_in_key` for the truth table.
    let source_mode_for_key = if matches!(
        compilation
            .output_file
            .as_path()
            .extension()
            .and_then(|e| e.to_str()),
        Some("pch") | Some("gch")
    ) {
        crate::compiler::SourceMode::Header
    } else {
        crate::compiler::SourceMode::Normal
    };
    // Issue #489: PCH/MSVC artifacts embed absolute paths the path-remap
    // family can't scrub, so the request-level cache must refuse to share
    // their entries across worktrees regardless of how root-relative the
    // captured paths look. `requires_worktree_in_key` is the single source
    // of truth — we mirror it here into both the context-key salt and the
    // request-cache `worktree_bound` flag so the two cache layers agree.
    let worktree_bound = cc_requires_worktree_salt(
        compilation.family,
        source_mode_for_key,
        &effective_args,
        default_key_root.as_path(),
    );
    let worktree_salt = if worktree_bound {
        Some(default_key_root.as_path())
    } else {
        None
    };
    let (
        ctx,
        dep_flags,
        rustc_args_opt,
        context_key,
        rustc_metadata_compat_key,
        worktree_equivalent_context,
        registered_context_state,
    ) = match build_result {
        BuildContextResult::Cc { mut ctx, dep_flags } => {
            dependency_mode.apply_to_cc_context(&mut ctx, &dep_flags);
            super::super::pch_gate::salt_pch_key(
                &mut ctx,
                source_mode_for_key,
                cwd,
                &effective_args,
            );
            DependencyDiscoveryMode::apply_user_depfile_content_to_cc_context(
                &mut ctx,
                &dep_flags,
                &compilation.original_args,
                Some(default_key_root.as_path()),
            );
            let registration = state.dep_graph.load().register_with_root_and_salt_result(
                ctx.clone(),
                Some(default_key_root.clone()),
                worktree_salt,
            );
            (
                ctx,
                dep_flags,
                None,
                registration.map_key,
                None,
                registration.rebased_from_equivalent_root,
                registration.state,
            )
        }
        BuildContextResult::Rustc {
            rustc_ctx,
            compat_ctx,
            rustc_args,
            ..
        } => {
            let remap_gate =
                rust_remap_gate(&rustc_args.remap_path_prefixes, worktree_root.as_ref());
            write_session_log(
                &state.sessions,
                &sid,
                &format!("[DIAG] {}", remap_gate.as_str()),
            );
            let rustc_key_root =
                rustc_context_key_root(&rustc_args.remap_path_prefixes, worktree_root.as_ref());
            if crate::compiler::is_dylint_driver(&compiler_path.to_string_lossy()) {
                super::super::super::inner_trace::record_ns(
                    match rust_remap_gate(&rustc_args.remap_path_prefixes, worktree_root.as_ref()) {
                        RustRemapGate::Ok => "dylint_remap_gate_ok",
                        RustRemapGate::Missing => "dylint_remap_gate_missing",
                        RustRemapGate::OldOutsideRoot => "dylint_remap_gate_old_outside_root",
                        RustRemapGate::Malformed => "dylint_remap_gate_malformed",
                    },
                    0,
                );
                super::super::super::inner_trace::record_ns(
                    if rustc_key_root.is_some() {
                        "dylint_key_root_present"
                    } else {
                        "dylint_key_root_missing"
                    },
                    0,
                );
                record_dylint_input_hash("context_compiler", rustc_ctx.compiler_hash.as_bytes());
                record_dylint_input_hash(
                    "context_source",
                    rustc_ctx.source_file.as_path().to_string_lossy().as_bytes(),
                );
                record_dylint_input_hash(
                    "context_codegen",
                    format!("{:?}", rustc_ctx.codegen_flags).as_bytes(),
                );
                record_dylint_input_hash(
                    "context_externs",
                    format!("{:?}", rustc_ctx.extern_crates).as_bytes(),
                );
                record_dylint_input_hash(
                    "context_unknown",
                    format!("{:?}", rustc_ctx.unknown_flags).as_bytes(),
                );
                record_dylint_input_hash(
                    "context_remap",
                    format!("{:?}", rustc_ctx.remap_path_prefixes).as_bytes(),
                );
                record_dylint_input_hash(
                    "context_env",
                    format!("{:?}", rustc_ctx.env_vars).as_bytes(),
                );
            }
            let key = rustc_ctx.context_key_with_root(rustc_key_root.as_deref());
            let compat_key =
                rustc_ctx.check_metadata_compat_key_with_root(rustc_key_root.as_deref());
            let compat_map_key = compat_key.map(|compat_key| {
                crate::depgraph::DepGraph::rustc_metadata_compat_map_key(
                    compat_key,
                    &compat_ctx.source_file,
                    rustc_key_root.as_ref(),
                )
            });
            let published_compat_key = rustc_args
                .emit_types
                .iter()
                .any(|emit| emit == "link")
                .then_some(compat_key)
                .flatten();
            let rustc_externs = rustc_args
                .externs
                .iter()
                .map(|ext| (ext.name.clone(), ext.path.clone()))
                .collect();
            let registration = state
                .dep_graph
                .load()
                .register_rustc_with_key_and_root_result(
                    key,
                    compat_ctx.clone(),
                    rustc_key_root.clone(),
                    rustc_externs,
                    published_compat_key,
                );
            (
                compat_ctx,
                UserDepFlags::default(),
                Some(rustc_args),
                registration.map_key,
                compat_map_key,
                registration.rebased_from_equivalent_root,
                registration.state,
            )
        }
    };
    let is_rustc = rustc_args_opt.is_some();
    record_context_key(&context_key);
    // Make cross-worktree registration decisions visible in the existing
    // opt-in inner trace. A `context_not_found` journal reason
    // alone cannot distinguish "no equivalent context was indexed" from
    // "an equivalent context was found but was itself cold". The six
    // categorical phase names keep the disabled path allocation-free and
    // let a production trace prove that boundary without logging source
    // paths or compiler arguments.
    super::super::super::inner_trace::record_context_registration(
        worktree_equivalent_context,
        registered_context_state,
    );
    let rustc_extern_paths: Vec<NormalizedPath> = rustc_args_opt
        .as_ref()
        .map(|rustc_args| {
            rustc_args
                .externs
                .iter()
                .map(|ext| ext.path.clone())
                .collect()
        })
        .unwrap_or_default();
    let rustc_current_externs: Vec<(String, NormalizedPath)> = rustc_args_opt
        .as_ref()
        .map(|rustc_args| {
            rustc_args
                .externs
                .iter()
                .map(|ext| (ext.name.clone(), ext.path.clone()))
                .collect()
        })
        .unwrap_or_default();
    let rust_profile_enabled = is_rustc
        && zccache_core::config::EnvKey::ZccacheProfileRustMiss
            .get_os()
            .is_some();
    let rust_profile_mode = rustc_args_opt
        .as_ref()
        .map(|rustc_args| {
            if rustc_args.emit_types.iter().any(|emit| emit == "link") {
                super::super::miss_profile::RustProfileMode::Build
            } else {
                super::super::miss_profile::RustProfileMode::Check
            }
        })
        .unwrap_or(super::super::miss_profile::RustProfileMode::Other);
    let build_context_ns = t1.elapsed().as_nanos() as u64;

    // Ultra-fast context cache: per-file freshness lets us skip source/header
    // hashing and depgraph checks for a previously verified context.
    if let Some(response) = try_fast_hit(FastHitProbe {
        state,
        sid: &sid,
        context_key,
        source_path: &source_path,
        output_path: &output_path,
        cwd_path: &cwd_path,
        ctx: &ctx,
        compiler_path,
        effective_args: &effective_args,
        cwd,
        request_cache_key_root: &request_cache_key_root,
        client_env: client_env.as_deref(),
        // Issue #643: only the C/C++ path has on-disk depfile contracts
        // we cache. Rustc emits its own dep-info via a different
        // mechanism handled by the rustc miss/hit paths.
        dep_flags: if is_rustc { None } else { Some(&dep_flags) },
        is_rustc,
        worktree_equivalent_context,
        worktree_bound,
        compile_start,
        parse_args_ns,
        build_context_ns,
    })
    .await
    {
        return response;
    }

    // ── Slow path: hash + depgraph verify ────────────────────────────
    //
    let HashVerifyOutcome {
        mut hash_map,
        hash_source_ns,
        hash_headers_ns,
        depgraph_check_ns,
        verdict,
        diag_reason,
    } = match hash_and_verify(HashVerifyInput {
        state,
        sid: &sid,
        context_key,
        source_path: &source_path,
        ctx: &ctx,
        rustc_extern_paths: &rustc_extern_paths,
        client_env: client_env.as_deref(),
        snap_clock,
    }) {
        HashSourceOutcome::Ready(outcome) => outcome,
        HashSourceOutcome::Fallback => {
            return passthrough
                .run(state, &compiler, cwd, &sid, &client_env, &stdin)
                .await;
        }
    };

    let executor_manifest = super::remote_exec::prepare(
        state,
        &context_key,
        &ctx,
        &compiler,
        &effective_args,
        client_env.as_deref(),
        matches!(verdict, crate::depgraph::CacheVerdict::Hit { .. }),
        executor_request,
    );

    write_session_log(
        &state.sessions,
        &sid,
        &format!(
            "[DIAG] depgraph_check: {} -> {} ctx={} verdict={} reason={} key_root={} path_remap={}",
            source_path.display(),
            output_path.display(),
            &context_key.hash().to_hex()[..8],
            match &verdict {
                crate::depgraph::CacheVerdict::Hit { .. } => "Hit",
                crate::depgraph::CacheVerdict::SourceChanged { .. } => "SourceChanged",
                crate::depgraph::CacheVerdict::HeadersChanged { .. } => "HeadersChanged",
                crate::depgraph::CacheVerdict::Cold => "Cold",
                crate::depgraph::CacheVerdict::NeedsPreprocessor => "NeedsPreprocessor",
            },
            diag_reason,
            default_key_root.display(),
            diag_path_remap_state(client_env.as_deref(), worktree_root.is_some()),
        ),
    );
    record_miss_reason(miss_reason_for_verdict(&verdict, &diag_reason));
    match verdict {
        crate::depgraph::CacheVerdict::Hit { artifact_key } => {
            let artifact_key_hex = artifact_key.hash().to_hex();
            let failure = match try_depgraph_cached_hit(DepgraphHitProbe {
                state,
                sid: &sid,
                context_key,
                artifact_key_hex: &artifact_key_hex,
                source_path: &source_path,
                output_path: &output_path,
                cwd_path: &cwd_path,
                ctx: &ctx,
                compiler_path,
                effective_args: &effective_args,
                cwd,
                request_cache_key_root: &request_cache_key_root,
                client_env: client_env.as_deref(),
                // Issue #643: see `FastHitProbe` site above for rationale.
                dep_flags: if is_rustc { None } else { Some(&dep_flags) },
                is_rustc,
                worktree_equivalent_context,
                worktree_bound,
                compile_start,
                parse_args_ns,
                build_context_ns,
                hash_source_ns,
                hash_headers_ns,
                depgraph_check_ns,
            })
            .await
            {
                Ok(response) => {
                    record_session_stat(&state.sessions, &sid, |t| {
                        t.record_depgraph_hit_artifact_hit();
                    });
                    return response;
                }
                Err(failure) => failure,
            };
            // Artifact key computed but no artifact stored yet, or payload delivery
            // failed. Fall through to compile.
            record_session_stat(&state.sessions, &sid, |t| {
                t.record_depgraph_hit_artifact_miss();
            });
            let (reason, failure_name) = failure.miss_bucket();
            record_miss_reason(reason);
            write_session_log(
                &state.sessions,
                &sid,
                &format!("[DIAG] {failure_name}: key={artifact_key_hex}"),
            );
            // Drop the stale depgraph entry pointing at the missing
            // payload so the next lookup for this source does not
            // re-fire the same wasted-hit dance. `invalidate_missing_
            // depgraph_artifact` logs `cleared=N` so the
            // regression test in `daemon_rustc_restore_test.rs` can
            // assert the expected cleared count of 1; an earlier
            // version of this branch invalidated inline too, racing
            // the helper to `cleared=0` and breaking the test.
            if let CachedHitFailure::CacheBlobMissing(evidence) = &failure {
                invalidate_missing_depgraph_artifact(state, &sid, &artifact_key_hex, evidence);
            }
            if matches!(failure, CachedHitFailure::DepfileInvalid) {
                invalidate_depgraph_artifact(state, &sid, &artifact_key_hex);
            }
        }
        crate::depgraph::CacheVerdict::SourceChanged { artifact_key } => {
            let artifact_key_hex = artifact_key.hash().to_hex();
            if let Ok(response) = try_depgraph_cached_hit(DepgraphHitProbe {
                state,
                sid: &sid,
                context_key,
                artifact_key_hex: &artifact_key_hex,
                source_path: &source_path,
                output_path: &output_path,
                cwd_path: &cwd_path,
                ctx: &ctx,
                compiler_path,
                effective_args: &effective_args,
                cwd,
                request_cache_key_root: &request_cache_key_root,
                client_env: client_env.as_deref(),
                // Issue #643: see `FastHitProbe` site above for rationale.
                dep_flags: if is_rustc { None } else { Some(&dep_flags) },
                is_rustc,
                worktree_equivalent_context,
                worktree_bound,
                compile_start,
                parse_args_ns,
                build_context_ns,
                hash_source_ns,
                hash_headers_ns,
                depgraph_check_ns,
            })
            .await
            {
                return response;
            }
            record_session_stat(&state.sessions, &sid, |t| {
                t.record_depgraph_other_miss(&diag_reason);
            });
            write_session_log(
                &state.sessions,
                &sid,
                &format!("[DIAG] artifact_not_found: key={artifact_key_hex}"),
            );
        }
        crate::depgraph::CacheVerdict::Cold => {
            record_session_stat(&state.sessions, &sid, |t| {
                if diag_reason == "cold_skip" {
                    t.record_depgraph_cold_skip();
                    // #2462: was this context there before the session?
                    if t.depgraph_mark.is_some_and(|mark| {
                        state.dep_graph.load().registered_before(&context_key, mark)
                    }) {
                        t.record_depgraph_cold_skip_known();
                    }
                } else {
                    t.record_depgraph_other_miss(&diag_reason);
                }
            });
            // Need to compile and scan includes
        }
        crate::depgraph::CacheVerdict::HeadersChanged { .. }
        | crate::depgraph::CacheVerdict::NeedsPreprocessor => {
            record_session_stat(&state.sessions, &sid, |t| {
                t.record_depgraph_other_miss(&diag_reason);
            });
            // Need to compile and scan includes
        }
    }

    // Cache miss — invalidate fast-hit cache for this context
    if is_rustc {
        if let (Some(compat_key), Some(rustc_args)) =
            (rustc_metadata_compat_key, rustc_args_opt.as_deref())
        {
            let check_style_request = !rustc_args.emit_types.iter().any(|emit| emit == "link");
            if check_style_request {
                // Issue #401: take `hash_map` here (rustc compat branch only)
                // so cc/cpp can still hand the populated map to
                // `StoreOutcomeRequest.pre_hashed`. For rustc we never
                // pass `pre_hashed` (the `pre_hash_task` path is used
                // instead), so leaving an empty map behind is benign.
                let compat_hash_map = std::cell::RefCell::new(std::mem::take(&mut hash_map));
                let get_hash = |p: &Path| {
                    let path = NormalizedPath::new(p);
                    if let Some(hash) = compat_hash_map.borrow().get(&path).copied() {
                        return Some(hash);
                    }
                    let hash = hash_file(&state.cache_system, &path, snap_clock).ok()?;
                    compat_hash_map.borrow_mut().insert(path, hash);
                    Some(hash)
                };
                let is_fresh = |p: &Path| {
                    let path = NormalizedPath::new(p);
                    journal_proves_fresh(state.cache_system.journal(), &path, snap_clock)
                };
                let (compat_verdict, compat_reason, actual_context_key) = state
                    .dep_graph
                    .load()
                    .check_rustc_metadata_compat_diagnostic_with_env(
                        &compat_key,
                        &rustc_current_externs,
                        is_fresh,
                        get_hash,
                        |name| rustc_env_dep_value(client_env.as_deref(), name).map(str::to_owned),
                    );
                write_session_log(
                    &state.sessions,
                    &sid,
                    &format!(
                        "[DIAG] rustc_emit_compat_check: {} -> {} compat_ctx={} verdict={} reason={}",
                        source_path.display(),
                        output_path.display(),
                        &compat_key.hash().to_hex()[..8],
                        match &compat_verdict {
                            crate::depgraph::CacheVerdict::Hit { .. } => "Hit",
                            crate::depgraph::CacheVerdict::SourceChanged { .. } => "SourceChanged",
                            crate::depgraph::CacheVerdict::HeadersChanged { .. } => "HeadersChanged",
                            crate::depgraph::CacheVerdict::Cold => "Cold",
                            crate::depgraph::CacheVerdict::NeedsPreprocessor => "NeedsPreprocessor",
                        },
                        compat_reason,
                    ),
                );
                if let crate::depgraph::CacheVerdict::Hit { artifact_key } = compat_verdict {
                    let artifact_key_hex = artifact_key.hash().to_hex();
                    let requested_outputs = rustc_expected_outputs(
                        rustc_args,
                        output_path.as_path(),
                        cwd,
                        client_env.as_deref(),
                    );
                    let dylint_hash = client_env.as_deref().and_then(|env| {
                        env.iter().find_map(|(name, value)| {
                            (name == "ZCCACHE_DYLINT_CACHE_INPUT_HASH").then_some(value.as_str())
                        })
                    });
                    let verdict_keys = crate::depgraph::RustcVerdictContract {
                        dylint_input_hash: dylint_hash,
                        args: rustc_args,
                    }
                    .keys(&artifact_key_hex);
                    await_artifact_publication_if_needed(
                        state,
                        &artifact_key_hex,
                        Some(&verdict_keys),
                        Some(&requested_outputs),
                    )
                    .await;
                    if let Ok(response) =
                        materialize_cached_compile_hit_offloaded(OwnedCachedHitMaterializeRequest {
                            state: Arc::clone(state),
                            sid,
                            artifact_key_hex: artifact_key_hex.clone(),
                            verdict_keys: Some(verdict_keys),
                            source_path: source_path.clone(),
                            output_path: output_path.clone(),
                            secondary_output_dir: output_path
                                .parent()
                                .unwrap_or(cwd_path.as_path())
                                .into(),
                            current_depfile_dest: crate::daemon::server::rustc_depfile_output_path(
                                rustc_args, cwd,
                            ),
                            current_rustc_dep_info: certified_rustc_dep_info(
                                state,
                                actual_context_key.as_ref().unwrap_or(&context_key),
                                client_env.as_deref(),
                                &source_path,
                            ),
                            depfile_key_root: None,
                            compile_start,
                            hit_label: "HIT_RUSTC_EMIT_COMPAT",
                            cached_error_label: "CACHED_ERROR_RUSTC_EMIT_COMPAT",
                            record_compilation: false,
                            downgrade_output_metadata: true,
                            mtime_floor_paths: request_cache_input_paths(
                                state,
                                actual_context_key.as_ref().unwrap_or(&context_key),
                                &source_path,
                                &ctx,
                            ),
                            rustc_metadata_compat_outputs: Some(requested_outputs),
                            rustc_archive_hardlink_eligible: Some(
                                rustc_args
                                    .crate_types
                                    .iter()
                                    .any(|kind| matches!(kind.as_str(), "lib" | "rlib")),
                            ),
                            materialization_mode: state.materialization_mode(client_env.as_deref()),
                            pch_mtime_replay: super::super::pch_gate::replay_enabled_for(
                                client_env.as_deref(),
                            ),
                            phases: CachedHitPhases {
                                parse_args_ns,
                                build_context_ns,
                                hash_source_ns,
                                hash_headers_ns,
                                depgraph_check_ns,
                                request_cache_lookup_ns: 0,
                                cross_root_validate_ns: 0,
                            },
                        })
                        .await
                    {
                        if !matches!(response, Response::Error { .. }) {
                            record_session_stat(&state.sessions, &sid, |t| {
                                t.record_depgraph_hit_artifact_hit();
                            });
                        }
                        return response;
                    }
                    record_session_stat(&state.sessions, &sid, |t| {
                        t.record_depgraph_hit_artifact_miss();
                    });
                    write_session_log(
                        &state.sessions,
                        &sid,
                        &format!(
                            "[DIAG] rustc_emit_compat_artifact_not_found: key={artifact_key_hex}"
                        ),
                    );
                }
            }
        }
    }

    state.fast_hit_cache.remove(&context_key);

    // Cache miss — run the compiler
    write_session_log(
        &state.sessions,
        &sid,
        &format!(
            "[MISS] {} -> {} (reason: {diag_reason})",
            source_path.display(),
            output_path.display()
        ),
    );

    let _pch_overlay = match super::super::pch_overlay::prepare_loaded_pch_overlay(
        state,
        &sid,
        &ctx.force_includes,
        default_key_root.as_path(),
        client_env.as_deref(),
        &effective_args,
        super::super::pch_gate::is_pch_output(&output_path),
    ) {
        Ok(view) => view,
        Err(refusal) => {
            return Response::Error {
                message: format!("PCH input validation failed; rebuild the PCH: {refusal}"),
            }
        }
    };
    let mut execution_args = effective_args.clone();
    if let Some(view) = &_pch_overlay {
        view.append_args(&mut execution_args);
    }

    let exec_result = run_compile_exec(CompileExecRequest {
        state_arc,
        compiler: &compiler,
        effective_args: &execution_args,
        pch_overlay: _pch_overlay.as_ref().map(|view| view.path()),
        cwd,
        cwd_path: &cwd_path,
        source_path: &source_path,
        output_path: &output_path,
        compilation: &compilation,
        dep_flags: &dep_flags,
        rustc_args_opt: rustc_args_opt.as_deref(),
        rustc_extern_paths: &rustc_extern_paths,
        is_rustc,
        client_env: &client_env,
        lineage: &lineage,
        compile_start,
        snap_clock,
        dependency_mode,
        stdin: &stdin,
        executor_manifest,
    })
    .await;
    let CompileExecOutcome {
        exit_code,
        stdout,
        stderr,
        depfile_strategy,
        dependency_scan,
        pre_hashed: exec_pre_hashed,
        compiler_priority_decision,
        pre_exec_ns,
        break_outputs_ns,
        compiler_process_ns,
        compiler_exec_ns,
        compiler_prep_ns,
        post_exec_ns,
        mut staged_plan,
        resource_admission: _resource_admission,
    } = match exec_result {
        CompileExecResult::Ok(outcome) => outcome,
        CompileExecResult::Error(resp) => return resp,
        // Only a failed C/C++ PCH include scan lands here.
        CompileExecResult::Uncached => {
            drop(_pch_overlay);
            return run_compiler_direct(
                state,
                &compiler,
                args,
                cwd,
                &state.sessions,
                &sid,
                &client_env,
                &stdin,
                state.depfile_tmpdir.as_path(),
            )
            .await;
        }
    };
    let (artifact_stdout, artifact_stderr, response_stdout, response_stderr) =
        if let Some(plan) = staged_plan.as_ref() {
            let artifact_stdout = Arc::new(plan.canonicalize_output_bytes(stdout.as_slice()));
            let artifact_stderr = Arc::new(plan.canonicalize_output_bytes(stderr.as_slice()));
            let response_stdout = Arc::new(plan.rehydrate_output_bytes(artifact_stdout.as_slice()));
            let response_stderr = Arc::new(plan.rehydrate_output_bytes(artifact_stderr.as_slice()));
            (
                artifact_stdout,
                artifact_stderr,
                response_stdout,
                response_stderr,
            )
        } else {
            (
                Arc::clone(&stdout),
                Arc::clone(&stderr),
                Arc::clone(&stdout),
                Arc::clone(&stderr),
            )
        };

    if let Some(result) = super::verify_exec::uncached_fault_result(
        state_arc,
        &mut staged_plan,
        exit_code,
        &response_stdout,
        &response_stderr,
        state.non_rustc_materialization_mode(client_env.as_deref()),
    )
    .await
    {
        return result;
    }
    if exit_code != 0 {
        if let Some(plan) = staged_plan.as_ref() {
            let _ = plan.cleanup();
        }
    }

    if exit_code != 0 {
        state.stats.record_error();
        record_session_stat(&state.sessions, &sid, |t| t.record_error());
        if let Some(rustc_args) = rustc_args_opt.as_ref().filter(|args| {
            crate::embedded::executor::execution() != crate::embedded::CompileExecution::Remote
                && !clippy_conf_changed(
                    args,
                    &compilation.compiler,
                    &cwd_path,
                    client_env.as_deref().unwrap_or_default(),
                )
        }) {
            let dylint_input_hash = client_env.as_deref().and_then(|env| {
                env.iter().find_map(|(name, value)| {
                    (name == "ZCCACHE_DYLINT_CACHE_INPUT_HASH").then_some(value.as_str())
                })
            });
            if let Some(artifact_key_hex) = maybe_store_rustc_error_artifact(
                state,
                &context_key,
                &source_path,
                &cwd_path,
                &ctx,
                rustc_args,
                dylint_input_hash,
                &artifact_stdout,
                &artifact_stderr,
                exit_code,
                snap_clock,
                request_started,
            )
            .await
            {
                write_session_log(
                    &state.sessions,
                    &sid,
                    &format!(
                        "[CACHED_ERROR_STORE] {} key={}",
                        source_path.display(),
                        &artifact_key_hex[..8]
                    ),
                );
            }
        }
    }
    // Bind imported PCH byte identities to the PCH actually produced, before
    // its companion is collected alongside the ordinary artifact payloads.
    if exit_code == 0 && super::super::pch_gate::is_pch_output(&output_path) {
        let produced = staged_plan.as_ref().map_or(output_path.as_path(), |plan| {
            plan.primary_staged().as_path()
        });
        if let Err(error) = super::super::pch_provenance::record_pch_imports_for_output(
            produced,
            output_path.as_path(),
            _pch_overlay.as_ref().map(|view| view.path()),
        ) {
            return Response::Error {
                message: format!("failed to record PCH import provenance: {error}"),
            };
        }
    }

    if exit_code == 0 {
        let synchronous_persist = staged_plan.is_some();
        let rustc_dylint_input_hash = client_env.as_deref().and_then(|env| {
            env.iter().find_map(|(name, value)| {
                (name == "ZCCACHE_DYLINT_CACHE_INPUT_HASH").then_some(value.as_str())
            })
        });
        if let std::ops::ControlFlow::Break(response) =
            store_successful_compile(StoreOutcomeRequest {
                state_arc,
                sid: &sid,
                context_key: &context_key,
                source_path: &source_path,
                output_path: &output_path,
                compiler_output_path: staged_plan
                    .as_ref()
                    .map_or_else(|| output_path.clone(), |plan| plan.primary_staged().clone()),
                staged_output_paths: staged_plan.as_ref().map(StagedCompilePlan::output_paths),
                staged_plan,
                synchronous_persist,
                cwd_path: &cwd_path,
                depfile_key_root: &default_key_root,
                worktree_bound,
                ctx: &ctx,
                compilation: &compilation,
                dependency_mode,
                rustc_args_opt: rustc_args_opt.as_deref(),
                rustc_dylint_input_hash,
                rustc_extern_paths: &rustc_extern_paths,
                client_env: client_env.as_deref(),
                is_rustc,
                rust_profile_enabled,
                rust_profile_mode,
                stdout: Arc::clone(&artifact_stdout),
                stderr: Arc::clone(&artifact_stderr),
                exit_code,
                depfile_strategy,
                compiler_dependency_scan: dependency_scan,
                // Reuse hashes already covered by compiler/resource admission.
                pre_hashed: if is_rustc {
                    exec_pre_hashed
                } else if hash_map.is_empty() {
                    None
                } else {
                    Some(hash_map)
                },
                compiler_priority_decision,
                compile_start,
                request_started,
                snap_clock,
                compiler_exec_ns,
                compiler_process_ns,
                compiler_prep_ns,
                post_exec_ns,
                pre_exec_ns,
                system_includes_ns,
                system_watch_ns,
                parse_args_ns,
                build_context_ns,
                hash_source_ns,
                hash_headers_ns,
                depgraph_check_ns,
                break_outputs_ns,
                resource_admission: _resource_admission,
            })
            .await
        {
            return response;
        }
    }

    Response::CompileResult {
        exit_code,
        stdout: response_stdout,
        stderr: response_stderr,
        cached: false,
    }
}

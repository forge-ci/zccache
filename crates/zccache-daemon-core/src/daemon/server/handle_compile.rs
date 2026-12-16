//! Compile request pipeline facade.
//!
//! The hot compile path is split into focused submodules so soldr-facing
//! changes can target request preparation, cached-hit materialization, or miss
//! execution without editing one giant handler.

mod cached_hit;
pub(super) use cached_hit::cached_depfile_payload_present;
mod error_cache;
mod hit_branches;
mod miss_profile;
mod miss_store;
pub(super) mod pch_gate;
pub(super) mod pch_overlay;
pub(super) mod pch_overlay_aliases;
pub(super) mod pch_provenance;
mod pipeline;
mod request;
mod rustc_index;

use super::*;
use request::CompileRequest;

// Re-export the link miss profile so `handle_link` can emit phase data
// without owning a copy of the struct. Issue #535 — the ephemeral link
// path needs the same per-phase counters the compile path already
// emits, gated on the same `ZCCACHE_PROFILE_CC_MISS` env.
pub(super) use miss_profile::{
    emit_cc_multi_miss_profile, emit_link_miss_profile, CcMultiMissProfile, LinkMissProfile,
};

pub(super) async fn handle_compile(
    state_arc: &Arc<SharedState>,
    session_id: &str,
    args: &[String],
    cwd: &Path,
    compiler_path: &Path,
    client_env: Option<Vec<(String, String)>>,
    stdin: Vec<u8>,
) -> Response {
    if let Some(response) = state_arc.check_request_mode(client_env.as_deref()) {
        return response;
    }
    let _active_request = state_arc.begin_cache_request();
    // zccache#2359: an external `OUT_DIR` is remapped onto a per-unit
    // destination, which the cache stores verbatim. Map it back to this
    // request's physical `OUT_DIR` on the way out, live or replayed.
    let out_dir_unmap = compiler_is_rustc_like(compiler_path)
        .then(|| out_dir_remap_destination(client_env.as_deref()))
        .flatten();
    // Boxed: the pipeline future is large, and wrapping it in an output scope
    // below must not double its footprint on the polling thread's stack.
    let request = Box::pin(pipeline::handle_compile_request(CompileRequest {
        state_arc,
        session_id,
        args,
        cwd,
        compiler_path,
        client_env,
        stdin,
    }));
    let Some((destination, physical)) = out_dir_unmap else {
        return request.await;
    };
    let unmap = {
        let (destination, physical) = (destination.clone(), physical.clone());
        move |bytes: &[u8]| unmap_out_dir_destination(bytes, &destination, &physical)
    };
    let mut response = match crate::daemon::compile_output::current() {
        Some(context) => {
            let context = context.with_rewrite(Arc::new(unmap));
            crate::daemon::compile_output::scope(context, request).await
        }
        None => request.await,
    };
    if let Response::CompileResult { stdout, stderr, .. } = &mut response {
        for stream in [stdout, stderr] {
            if let Some(bytes) = unmap_out_dir_destination(stream, &destination, &physical) {
                *stream = Arc::new(bytes);
            }
        }
    }
    response
}

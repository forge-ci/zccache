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
    let physical_out_dir = compiler_is_rustc_like(compiler_path)
        .then(|| external_out_dir_for_remap(client_env.as_deref(), None).map(str::to_owned))
        .flatten();
    let mut response = pipeline::handle_compile_request(CompileRequest {
        state_arc,
        session_id,
        args,
        cwd,
        compiler_path,
        client_env,
        stdin,
    })
    .await;
    if let (Some(out_dir), Response::CompileResult { stdout, stderr, .. }) =
        (physical_out_dir.as_deref(), &mut response)
    {
        if let Some(unmapped) = unmap_out_dir_token_in_bytes(stdout.as_slice(), out_dir) {
            *stdout = Arc::new(unmapped);
        }
        if let Some(unmapped) = unmap_out_dir_token_in_bytes(stderr.as_slice(), out_dir) {
            *stderr = Arc::new(unmapped);
        }
    }
    response
}

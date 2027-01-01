//! Run a compile the cache refused, keeping the worktree remap (#2464).
//!
//! A refused library still feeds its dependents: its `.rmeta`/`.rlib` bytes
//! are part of every dependent's key. Run without the remap a cached unit
//! gets, a crate that `include!`s from `OUT_DIR` embeds its checkout path and
//! no dependent can hit in a sibling worktree.
//!
//! Only the injected remap flags are added; everything else the client sent,
//! including an unexpanded `@argfile`, reaches the compiler untouched. C/C++
//! and units nothing links against (test harnesses, binaries, `cdylib`s,
//! probes) run exactly as requested.

use super::super::super::*;
use crate::daemon::compile_output::with_output_rewrite;
use std::borrow::Cow;

/// The client's command line plus the remap flags zccache would have injected.
#[derive(Clone, Copy)]
pub(super) struct Passthrough<'a> {
    raw: &'a [String],
    effective: &'a [String],
    injected: usize,
}

/// What actually runs, and how to undo the remap in its diagnostics.
#[derive(Debug, PartialEq, Eq)]
struct Invocation<'a> {
    args: Cow<'a, [String]>,
    /// `(remapped OUT_DIR, physical OUT_DIR)` for an in-root `OUT_DIR`. The
    /// external one is mapped back for every compile in `handle_compile`.
    out_dir: Option<(String, String)>,
}

impl<'a> Passthrough<'a> {
    /// `injected` counts the flags `effective_compile_args` added to the
    /// expanded client arguments to produce `effective`.
    pub(super) fn new(raw: &'a [String], effective: &'a [String], injected: usize) -> Self {
        Self {
            raw,
            effective,
            injected,
        }
    }

    fn invocation(
        self,
        compiler_path: &Path,
        cwd: &Path,
        client_env: Option<&[(String, String)]>,
    ) -> Invocation<'a> {
        let as_requested = Invocation {
            args: Cow::Borrowed(self.raw),
            out_dir: None,
        };
        if self.injected == 0 || !compiler_is_rustc_like(compiler_path) {
            return as_requested;
        }
        // `RUSTC_WORKSPACE_WRAPPER` drivers take the inner rustc first and
        // only recognize it there, so flags go after it.
        let is_dylint = crate::compiler::is_dylint_driver(&compiler_path.to_string_lossy());
        let inner_rustc = usize::from(if is_dylint {
            crate::compiler::dylint_inner_rustc_args(&compiler_path.to_string_lossy(), self.raw)
                .is_ok()
        } else {
            self.raw.first().is_some_and(|arg| {
                !arg.starts_with('@') && zccache_core::key_env::is_plain_rustc(arg)
            })
        });
        if is_dylint && inner_rustc == 0 {
            return as_requested;
        }
        if !has_rust_dependents(self.effective, cwd) {
            return as_requested;
        }

        let at = usize::from(is_dylint);
        let injected = &self.effective[at..at + self.injected];
        let mut args = Vec::with_capacity(self.raw.len() + injected.len());
        args.extend_from_slice(&self.raw[..inner_rustc]);
        args.extend_from_slice(injected);
        args.extend_from_slice(&self.raw[inner_rustc..]);
        Invocation {
            args: Cow::Owned(args),
            out_dir: remapped_in_root_out_dir(injected, client_env),
        }
    }

    /// Run the compiler uncached and report real paths in its output.
    pub(super) async fn run(
        self,
        state: &SharedState,
        compiler: &NormalizedPath,
        cwd: &Path,
        sid: &SessionId,
        client_env: &Option<Vec<(String, String)>>,
        stdin: &[u8],
    ) -> Response {
        let Invocation { args, out_dir } = self.invocation(compiler, cwd, client_env.as_deref());
        let compile = Box::pin(run_compiler_direct(
            state,
            compiler,
            &args,
            cwd,
            &state.sessions,
            sid,
            client_env,
            stdin,
            state.depfile_tmpdir.as_path(),
        ));
        let Some((mapped, physical)) = out_dir else {
            return compile.await;
        };
        with_output_rewrite(
            Arc::new(move |bytes: &[u8]| unmap_path_prefix(bytes, &mapped, &physical)),
            compile,
        )
        .await
    }
}

/// Whether another Rust crate can take this unit's output as an `--extern`.
fn has_rust_dependents(args: &[String], cwd: &Path) -> bool {
    !args.iter().any(|arg| arg == "--test")
        && crate::depgraph::parse_rustc_args(args, cwd)
            .crate_types
            .iter()
            .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"))
}

/// The spelling the injected `<root>=.` remap gives an `OUT_DIR` under that
/// root, paired with the physical directory.
fn remapped_in_root_out_dir(
    injected: &[String],
    client_env: Option<&[(String, String)]>,
) -> Option<(String, String)> {
    let physical = rustc_env_dep_value(client_env, "OUT_DIR")?;
    let relative = injected
        .iter()
        .filter_map(|arg| arg.strip_suffix("=."))
        .find_map(|root| Path::new(physical).strip_prefix(root).ok())
        .filter(|relative| !relative.as_os_str().is_empty())?;
    let mapped = format!(
        ".{}{}",
        std::path::MAIN_SEPARATOR,
        relative.to_string_lossy()
    );
    Some((mapped, physical.to_owned()))
}

#[cfg(test)]
#[path = "passthrough_tests.rs"]
mod tests;

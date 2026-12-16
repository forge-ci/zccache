#![feature(rustc_private, default_field_values)]
extern crate rustc_abi;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_index;
extern crate rustc_middle;
extern crate rustc_mir_dataflow;

#[allow(dead_code)]
#[path = "../../../crates/zccache-core/src/config/env_key.rs"]
mod env_key;

mod blocking_transfer;
mod checked_transfer;
mod cleanup_owners;
mod completed_future;
mod dead_drop_edges;
mod detach_policy;
mod drop_paths;
mod drop_variants;
mod dyn_sources;
mod effects;
mod guard_analysis;
mod guard_escapes;
mod guard_initialization;
mod guard_types;
mod index_clear_policy;
mod ordered_drop;
mod output_policy;
mod runtime_mir;
extern crate rustc_lint;
extern crate rustc_lint_defs;
extern crate rustc_session;
extern crate rustc_span;

dylint_linting::dylint_library!();

rustc_lint_defs::declare_lint! {
    /// Confine recursive deletion to cleanup owners and keep it outside exclusion.
    pub BAN_SWEEP_UNDER_EXCLUSION,
    Deny,
    "recursive cleanup must run outside publication and store exclusion"
}
use rustc_errors::DiagDecorator;
use rustc_hir::{def::Res, Expr, ExprKind};
use rustc_lint::{LateContext, LintContext};
use rustc_span::{FileName, RemapPathScopeComponents, Span};

#[derive(Default)]
struct BanSweepUnderExclusion<'tcx> {
    effects: effects::Cache<'tcx>,
}
rustc_lint_defs::impl_lint_pass!(BanSweepUnderExclusion<'_> => [BAN_SWEEP_UNDER_EXCLUSION]);

#[unsafe(no_mangle)]
pub fn register_lints(_: &rustc_session::Session, store: &mut rustc_lint::LintStore) {
    store.register_lints(&[BAN_SWEEP_UNDER_EXCLUSION]);
    store.register_late_lint_pass(Box::new(|_| Box::new(BanSweepUnderExclusion::default())));
}

impl<'tcx> rustc_lint::LateLintPass<'tcx> for BanSweepUnderExclusion<'tcx> {
    fn check_fn(
        &mut self,
        cx: &LateContext<'tcx>,
        _: rustc_hir::intravisit::FnKind<'tcx>,
        _: &'tcx rustc_hir::FnDecl<'tcx>,
        body: &'tcx rustc_hir::Body<'tcx>,
        span: Span,
        owner: rustc_hir::def_id::LocalDefId,
    ) {
        if checks_guards(cx, span) {
            output_policy::check_fn(cx, body, owner.to_def_id());
            guard_analysis::check(cx, owner, &mut self.effects);
        }
    }

    fn check_pat(&mut self, cx: &LateContext<'tcx>, pat: &'tcx rustc_hir::Pat<'tcx>) {
        if checks_guards(cx, pat.span) {
            index_clear_policy::check_pat(cx, pat);
            output_policy::check_pat(cx, pat);
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let filename = filename(cx, expr.span);
        let ui = cx.sess().opts.unstable_opts.ui_testing;
        let production = filename.contains("crates/zccache-daemon-core/src/daemon/")
            || filename.contains("crates/zccache-artifact/src/kv/");
        if !ui
            && (!production
                || cx.sess().is_test_crate()
                || filename.contains("/tests/")
                || filename.ends_with("_tests.rs"))
        {
            return;
        }
        index_clear_policy::check_expr(cx, expr);
        output_policy::check_expr(cx, expr);
        guard_escapes::check(cx, expr);
        let definition = match expr.kind {
            ExprKind::Path(path) => match cx.qpath_res(&path, expr.hir_id) {
                Res::Def(_, definition) => definition,
                _ => return,
            },
            ExprKind::MethodCall(..) => {
                match cx.typeck_results().type_dependent_def_id(expr.hir_id) {
                    Some(definition) => definition,
                    None => return,
                }
            }
            _ => return,
        };
        let path = cx.get_def_path(definition);
        let direct = matches!(expr.kind, ExprKind::MethodCall(..))
            || matches!(cx.tcx.parent_hir_node(expr.hir_id),
            rustc_hir::Node::Expr(Expr { kind: ExprKind::Call(callee, _), .. }) if callee.hir_id == expr.hir_id);
        if detach_policy::cursor_open(cx, definition) {
            if !direct || !detach_policy::approved_caller(cx, &filename) {
                emit(
                    cx,
                    expr.span,
                    "immediate detach enumeration belongs to the bounded Clear detach owners",
                );
            }
            return;
        }
        let drain = cx.tcx.crate_name(definition.krate).as_str() == "zccache_core"
            && path
                .iter()
                .any(|part| part.as_str() == "PublicationBarrier")
            && path.last().is_some_and(|part| part.as_str() == "drain_for");
        if drain {
            if !direct || !approved_drain_owner(cx, &filename) {
                emit(
                    cx,
                    expr.span,
                    "publication drains belong only to bounded checkpoint and shutdown owners",
                );
            }
            return;
        }
        let raw = matches!(
            cx.tcx.crate_name(definition.krate).as_str(),
            "std" | "tokio"
        ) && path.iter().any(|part| part.as_str() == "fs")
            && path
                .last()
                .is_some_and(|part| matches!(part.as_str(), "remove_dir_all" | "remove_dir"));
        if !raw {
            return;
        }
        // Even an approved owner may not export an erased raw function item.
        if direct && cleanup_owners::approved(cx, &filename) {
            return;
        }
        emit(
            cx,
            expr.span,
            "raw tree deletion belongs to a typed cleanup owner",
        );
    }
}

fn checks_guards(cx: &LateContext<'_>, span: Span) -> bool {
    let file = filename(cx, span);
    cx.sess().opts.unstable_opts.ui_testing
        || (!cx.sess().is_test_crate()
            && (file.contains("crates/zccache-daemon-core/src/daemon/")
                || file.contains("crates/zccache-artifact/src/kv/")))
}

fn enclosing_function(cx: &LateContext<'_>) -> Option<rustc_hir::def_id::DefId> {
    let Some(body) = cx.enclosing_body else {
        return None;
    };
    let mut owner = cx.tcx.hir_body_owner_def_id(body).to_def_id();
    while !matches!(
        cx.tcx.def_kind(owner),
        rustc_hir::def::DefKind::Fn | rustc_hir::def::DefKind::AssocFn
    ) {
        let Some(parent) = cx.tcx.opt_parent(owner) else {
            return None;
        };
        owner = parent;
    }
    Some(owner)
}

fn approved_drain_owner(cx: &LateContext<'_>, filename: &str) -> bool {
    let Some(owner) = enclosing_function(cx) else {
        return false;
    };
    let path = canonical_path(cx, owner);
    (path == "zccache_daemon_core::daemon::server::wal::drain_durable_state_for_shutdown"
        && filename.ends_with("/server/wal.rs"))
        || (path == "zccache_daemon_core::daemon::server::embedded::flush_embedded_state"
            && filename.ends_with("/server/embedded.rs"))
}

fn filename(cx: &LateContext<'_>, span: Span) -> String {
    match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real) => real
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real.path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        other => other
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    }
    .replace('\\', "/")
}

fn emit(cx: &LateContext<'_>, span: Span, message: &str) {
    emit_explained(cx, span, message, Vec::new());
}

/// `ZCCACHE_DYLINT_EXPLAIN=1` attaches the effect and held-guard notes. They
/// stay opt-in so the UI fixtures keep their stable primary diagnostics.
fn emit_explained(cx: &LateContext<'_>, span: Span, message: &str, notes: Vec<String>) {
    let explain = crate::env_key::EnvKey::ZccacheDylintExplain
        .get_os()
        .is_some_and(|value| value == "1");
    cx.opt_span_lint(
        BAN_SWEEP_UNDER_EXCLUSION,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(message.to_owned());
            if explain {
                for note in notes {
                    diag.note(note);
                }
            }
        }),
    );
}

#[cfg(test)]
mod ui_test_support {
    include!("../../ui_test_support.rs");
}
#[cfg(test)]
mod ui_dependencies;

#[test]
fn ui() {
    let trace = std::env::temp_dir().join(format!(
        "zccache-1964-mir-targets-{}-{}.log",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    std::fs::File::create_new(&trace).unwrap();
    let previous_trace = crate::env_key::EnvKey::ZccacheDylintExplainTrace.get_os();
    crate::env_key::EnvKey::ZccacheDylintExplainTrace.set_var(&trace);
    ui_test_support::run(env!("CARGO_PKG_NAME"), env!("CARGO_MANIFEST_DIR"));
    let summaries = std::fs::read_to_string(&trace).unwrap();
    assert_eq!(
        summaries
            .lines()
            .filter(|line| line.starts_with("MIR targets ") && line.ends_with("invoke"))
            .count(),
        1,
        "the generic callback body must be analyzed once across all three instantiations: {}\n{summaries}",
        trace.display()
    );
    assert_eq!(
        summaries
            .lines()
            .filter(|line| { line.starts_with("drop analysis ") && line.ends_with("CycleCleanup") })
            .count(),
        1,
        "a complete destructor summary must be reused across recursive roots: {}\n{summaries}",
        trace.display()
    );
    assert_eq!(
        summaries
            .lines()
            .filter(|line| { line.starts_with("drop analysis ") && line.ends_with("DagSweep") })
            .count(),
        1,
        "a complete leaf destructor in a cyclic DAG must be reused across roots: {}\n{summaries}",
        trace.display()
    );
    assert_eq!(
        summaries
            .lines()
            .filter(|line| { line.starts_with("drop analysis ") && line.ends_with("Dag22") })
            .count(),
        4,
        "incomplete drop summaries in a cyclic DAG must be memoized within each root (drop(first), drop(second), and 2 unwind fields), then discarded: {}\n{summaries}",
        trace.display()
    );
    assert_eq!(
        summaries
            .lines()
            .filter(|line| { line.starts_with("dyn sources ") && line.contains("MemoCycleB") })
            .count(),
        3,
        "partial dyn summaries must be reused within each root, then discarded: {}\n{summaries}",
        trace.display()
    );
    assert_eq!(
        summaries
            .lines()
            .filter(|line| line.starts_with("MIR targets ") && line.ends_with("traced_callback"))
            .count(),
        1,
        "parallel UI compilers must preserve complete trace records: {}\n{summaries}",
        trace.display()
    );
    assert_eq!(
        summaries
            .lines()
            .filter(|line| {
                line.strip_prefix("MIR targets trace_contention_")
                    .is_some_and(|suffix| {
                        suffix.len() == 2 && suffix.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
            .count(),
        32,
        "parallel UI compilers must preserve every helper trace record: {}\n{summaries}",
        trace.display()
    );
    match previous_trace {
        Some(value) => crate::env_key::EnvKey::ZccacheDylintExplainTrace.set_var(value),
        None => crate::env_key::EnvKey::ZccacheDylintExplainTrace.remove_var(),
    }
    let _directory =
        ui_test_support::CurrentDirGuard::set(std::path::Path::new(env!("CARGO_MANIFEST_DIR")));
    let flags = ui_dependencies::dependency_flags(std::time::Duration::from_secs(300));
    dylint_testing::ui::Test::src_base(env!("CARGO_PKG_NAME"), "examples")
        .rustc_flags(flags.clone())
        .run();
    dylint_testing::ui::Test::src_base(env!("CARGO_PKG_NAME"), "ui_contract")
        .rustc_flags(flags)
        .run();
}

fn canonical_path(cx: &LateContext<'_>, definition: rustc_hir::def_id::DefId) -> String {
    cx.get_def_path(definition)
        .iter()
        .map(|part| part.as_str().to_string())
        .collect::<Vec<_>>()
        .join("::")
}

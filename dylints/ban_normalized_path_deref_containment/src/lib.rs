#![feature(rustc_private)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_middle;
extern crate rustc_span;

use rustc_errors::DiagDecorator;
use rustc_hir::{Expr, ExprKind, UnOp};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::ty;
use rustc_span::{FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// Rejects `NormalizedPath` method syntax when rustc resolves it to a raw
    /// `std::path::Path` containment method through `Deref`.
    pub BAN_NORMALIZED_PATH_DEREF_CONTAINMENT,
    Deny,
    "use NormalizedPath's inherent normalized containment methods"
}

const RAW_METHODS: &[&str] = &[
    "std::path::Path::starts_with",
    "std::path::Path::strip_prefix",
];
const ALLOWLIST: &str = include_str!("allowlist.txt");

impl<'tcx> LateLintPass<'tcx> for BanNormalizedPathDerefContainment {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let filename = normalized_filename(cx, expr.span);
        if is_allowlisted(&filename) {
            return;
        }
        let receiver = match expr.kind {
            ExprKind::MethodCall(_, receiver, _, _) => {
                let Some(def_id) = cx.typeck_results().type_dependent_def_id(expr.hir_id) else { return; };
                if !is_raw_method(cx, def_id) { return; }
                receiver
            }
            ExprKind::Call(callee, arguments) => {
                let ExprKind::Path(qpath) = callee.kind else { return; };
                let rustc_hir::def::Res::Def(_, def_id) = cx.qpath_res(&qpath, callee.hir_id) else { return; };
                if !is_raw_method(cx, def_id) { return; }
                let Some(receiver) = arguments.first() else { return; };
                receiver
            }
            _ => return,
        };

        // Deliberately inspect the receiver before method adjustments. The
        // adjusted type is `&Path` after autoderef and loses the evidence that
        // the call originated on NormalizedPath.
        if is_tainted(cx, receiver, &filename) { emit(cx, expr); }
    }
}

fn emit(cx: &LateContext<'_>, expr: &Expr<'_>) {
    cx.opt_span_lint(BAN_NORMALIZED_PATH_DEREF_CONTAINMENT, Some(expr.span), DiagDecorator(|diag| {
        diag.primary_message("raw Path containment bypasses NormalizedPath identity semantics; call the inherent NormalizedPath method");
    }));
}

fn is_raw_method(cx: &LateContext<'_>, def_id: rustc_hir::def_id::DefId) -> bool {
    RAW_METHODS.iter().any(|method| cx.tcx.def_path_str(def_id).ends_with(method))
}

fn is_tainted(cx: &LateContext<'_>, expr: &Expr<'_>, filename: &str) -> bool {
    if let ty::Adt(adt, _) = cx.typeck_results().expr_ty(expr).peel_refs().kind() {
        let path = cx.tcx.def_path_str(adt.did());
        if path.ends_with("zccache_core::path::NormalizedPath")
            || ((filename.starts_with("ui/") || filename.contains("/ui/")) && path.ends_with("NormalizedPath"))
        { return true; }
    }
    match expr.kind {
        ExprKind::AddrOf(_, _, value) | ExprKind::Unary(UnOp::Deref, value) => is_tainted(cx, value, filename),
        ExprKind::MethodCall(segment, receiver, _, _) if matches!(segment.ident.name.as_str(), "as_path" | "as_ref") => is_tainted(cx, receiver, filename),
        _ => false,
    }
}

fn normalized_filename(cx: &LateContext<'_>, span: Span) -> String {
    let filename = match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real_filename) => real_filename
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real_filename
                    .path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        filename => filename
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    };
    filename.replace('\\', "/")
}

fn is_allowlisted(filename: &str) -> bool {
    ALLOWLIST
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|allowed| filename.ends_with(allowed))
}

#[cfg(test)]
mod ui_test_support {
    include!("../../ui_test_support.rs");
}

#[test]
fn ui() {
    ui_test_support::run(env!("CARGO_PKG_NAME"), env!("CARGO_MANIFEST_DIR"));
}

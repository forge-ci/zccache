#![feature(rustc_private, default_field_values)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_lint_defs;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

dylint_linting::dylint_library!();

use std::collections::HashSet;

use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::{DefId, LocalDefId};
use rustc_hir::intravisit::{FnKind, Visitor};
use rustc_hir::{
    AmbigArg, Body, Expr, ExprKind, FieldDef, FnDecl, FnRetTy, ImplItem, ImplItemKind, Item,
    ItemKind, LetStmt, Node, Pat, PatKind, TraitItem, TraitItemKind, Ty, TyKind,
};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::ty::{self, Ty as MidTy, TypeVisitableExt};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

rustc_lint_defs::declare_lint! {
    /// ### What it does
    ///
    /// Bans `std::path::PathBuf` outside the narrow `NormalizedPath` conversion
    /// boundary (`crates/zccache-core/src/path.rs`).
    ///
    /// Catches explicit `PathBuf` types, generic containers carrying `PathBuf`,
    /// type aliases and associated-type projections resolving to `PathBuf`,
    /// inferred `PathBuf`-producing expressions (`.to_path_buf()`, `Path::join()`,
    /// `.with_extension()`, `.with_file_name()`, `DirEntry::path()`,
    /// `std::env::{current_dir,current_exe,temp_dir}()`,
    /// `std::fs::{canonicalize,read_link}()`, `NormalizedPath::into_path_buf()`,
    /// `.into()`), fields holding a `PathBuf`, and inferred bindings / closure
    /// parameters. There is no exemption for build scripts.
    ///
    /// ### Why is this bad?
    ///
    /// Raw `PathBuf` values do not carry zccache's normalization invariant, which
    /// has caused Windows-only cache key and watcher mismatches.
    pub BAN_STD_PATHBUF,
    Deny,
    "ban std::path::PathBuf outside crates/zccache-core/src/path.rs"
}

#[derive(Default)]
struct BanStdPathbuf {
    reported: HashSet<Span>,
}

rustc_lint_defs::impl_lint_pass!(BanStdPathbuf => [BAN_STD_PATHBUF]);

#[unsafe(no_mangle)]
pub fn register_lints(_: &rustc_session::Session, store: &mut rustc_lint::LintStore) {
    store.register_lints(&[BAN_STD_PATHBUF]);
    store.register_late_lint_pass(Box::new(|_| Box::new(BanStdPathbuf::default())));
}

const PATHBUF_DEF_PATH: &[&str] = &["std", "path", "PathBuf"];
const ALLOWLIST: &str = include_str!("allowlist.txt");

impl BanStdPathbuf {
    fn emit(&mut self, cx: &LateContext<'_>, span: Span) {
        if !self.reported.insert(span) {
            return;
        }
        cx.opt_span_lint(
            BAN_STD_PATHBUF,
            Some(span),
            DiagDecorator(|diag| {
                diag.primary_message(
                    "use zccache_core::path::NormalizedPath instead of std::path::PathBuf",
                );
            }),
        );
    }

    fn check_semantic_hir_ty<'tcx>(
        &mut self,
        cx: &LateContext<'tcx>,
        hir_ty: &'tcx Ty<'tcx>,
        sem_ty: MidTy<'tcx>,
    ) {
        if should_skip(cx, hir_ty.span) {
            return;
        }
        if ty_contains_pathbuf(cx, sem_ty) && !hir_ty_explicitly_flagged(cx, hir_ty) {
            self.emit(cx, hir_ty.span);
        }
    }
}

impl<'tcx> LateLintPass<'tcx> for BanStdPathbuf {
    fn check_ty(&mut self, cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx, AmbigArg>) {
        if should_skip(cx, ty.span) {
            return;
        }

        if let TyKind::Path(qpath) = ty.kind {
            let res = cx.qpath_res(&qpath, ty.hir_id);
            if res_is_pathbuf(cx, res) || res_is_pathbuf_alias(cx, res) {
                self.emit(cx, ty.span);
            }
        }
    }

    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
        if should_skip(cx, item.span) {
            return;
        }
        let hir_ty = match item.kind {
            ItemKind::TyAlias(_, _, ty)
            | ItemKind::Const(_, _, ty, _)
            | ItemKind::Static(_, _, ty, _) => ty,
            _ => return,
        };
        let sem_ty = cx
            .tcx
            .type_of(item.owner_id.def_id)
            .instantiate_identity()
            .skip_norm_wip();
        self.check_semantic_hir_ty(cx, hir_ty, sem_ty);
    }

    fn check_field_def(&mut self, cx: &LateContext<'tcx>, field: &'tcx FieldDef<'tcx>) {
        if should_skip(cx, field.ty.span) {
            return;
        }
        let sem_ty = cx
            .tcx
            .type_of(field.def_id)
            .instantiate_identity()
            .skip_norm_wip();
        self.check_semantic_hir_ty(cx, field.ty, sem_ty);
    }

    fn check_trait_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx TraitItem<'tcx>) {
        if should_skip(cx, item.span) {
            return;
        }
        match item.kind {
            TraitItemKind::Fn(sig, rustc_hir::TraitFn::Required(_)) => {
                let fn_sig = cx
                    .tcx
                    .fn_sig(item.owner_id.def_id)
                    .instantiate_identity()
                    .skip_binder();
                for (sem_ty, hir_ty) in fn_sig.inputs().iter().zip(sig.decl.inputs) {
                    self.check_semantic_hir_ty(cx, hir_ty, *sem_ty);
                }
                if let FnRetTy::Return(ret_ty) = sig.decl.output {
                    self.check_semantic_hir_ty(cx, ret_ty, fn_sig.output());
                }
            }
            TraitItemKind::Const(hir_ty, _) => {
                let sem_ty = cx
                    .tcx
                    .type_of(item.owner_id.def_id)
                    .instantiate_identity()
                    .skip_norm_wip();
                self.check_semantic_hir_ty(cx, hir_ty, sem_ty);
            }
            TraitItemKind::Type(_, Some(hir_ty)) => {
                let sem_ty = cx
                    .tcx
                    .type_of(item.owner_id.def_id)
                    .instantiate_identity()
                    .skip_norm_wip();
                self.check_semantic_hir_ty(cx, hir_ty, sem_ty);
            }
            _ => {}
        }
    }

    fn check_impl_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx ImplItem<'tcx>) {
        if should_skip(cx, item.span) {
            return;
        }
        match item.kind {
            ImplItemKind::Const(hir_ty, _) | ImplItemKind::Type(hir_ty) => {
                let sem_ty = cx
                    .tcx
                    .type_of(item.owner_id.def_id)
                    .instantiate_identity()
                    .skip_norm_wip();
                self.check_semantic_hir_ty(cx, hir_ty, sem_ty);
            }
            ImplItemKind::Fn(..) => {}
        }
    }

    fn check_fn(
        &mut self,
        cx: &LateContext<'tcx>,
        kind: FnKind<'tcx>,
        decl: &'tcx FnDecl<'tcx>,
        body: &'tcx Body<'tcx>,
        span: Span,
        id: LocalDefId,
    ) {
        if should_skip(cx, span) {
            return;
        }
        if matches!(kind, FnKind::Closure) {
            let Some(typeck) = cx.typeck_results else {
                return;
            };
            for (param, hir_ty) in body.params.iter().zip(decl.inputs) {
                let pat_ty = typeck.pat_ty(param.pat);
                if matches!(hir_ty.kind, TyKind::Infer(_)) {
                    if !should_skip(cx, param.pat.span) && ty_contains_pathbuf(cx, pat_ty) {
                        self.emit(cx, param.pat.span);
                    }
                } else {
                    self.check_semantic_hir_ty(cx, hir_ty, pat_ty);
                }
            }
            if let FnRetTy::Return(ret_ty) = decl.output {
                let body_ty = typeck.expr_ty(body.value);
                self.check_semantic_hir_ty(cx, ret_ty, body_ty);
            }
            return;
        }

        let fn_sig = cx.tcx.fn_sig(id).instantiate_identity().skip_binder();
        for (sem_ty, hir_ty) in fn_sig.inputs().iter().zip(decl.inputs) {
            self.check_semantic_hir_ty(cx, hir_ty, *sem_ty);
        }
        if let FnRetTy::Return(ret_ty) = decl.output {
            self.check_semantic_hir_ty(cx, ret_ty, fn_sig.output());
        }
    }

    fn check_local(&mut self, cx: &LateContext<'tcx>, local: &'tcx LetStmt<'tcx>) {
        if should_skip(cx, local.span) {
            return;
        }
        let Some(hir_ty) = local.ty else {
            return;
        };
        let Some(typeck) = cx.typeck_results else {
            return;
        };
        let pat_ty = typeck.pat_ty(local.pat);
        self.check_semantic_hir_ty(cx, hir_ty, pat_ty);
    }

    fn check_pat(&mut self, cx: &LateContext<'tcx>, pat: &'tcx Pat<'tcx>) {
        if !matches!(pat.kind, PatKind::Binding(..)) || should_skip(cx, pat.span) {
            return;
        }
        let Some(typeck) = cx.typeck_results else {
            return;
        };

        // Walk past enclosing pattern destructuring to determine whether this
        // binding already has an explicit type annotation checked elsewhere.
        for (_, node) in cx.tcx.hir_parent_iter(pat.hir_id) {
            match node {
                Node::Pat(_) => continue,
                Node::Param(_) => return,
                Node::LetStmt(local) => {
                    if local.ty.is_some() {
                        return;
                    }
                    break;
                }
                _ => break,
            }
        }

        let pat_ty = typeck.pat_ty(pat);
        if ty_contains_pathbuf(cx, pat_ty) {
            self.emit(cx, pat.span);
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if should_skip(cx, expr.span) {
            return;
        }

        if let ExprKind::Path(qpath) = expr.kind {
            let res = cx.qpath_res(&qpath, expr.hir_id);
            if res_is_pathbuf_assoc(cx, res) {
                self.emit(cx, expr.span);
            }
            return;
        }

        let Some(typeck) = cx.typeck_results else {
            return;
        };

        match expr.kind {
            ExprKind::MethodCall(_, receiver, _, _) => {
                let expr_ty = typeck.expr_ty(expr);
                if ty_contains_pathbuf(cx, expr_ty) {
                    let recv_ty = typeck.expr_ty(receiver);
                    if !ty_contains_pathbuf(cx, recv_ty) {
                        self.emit(cx, expr.span);
                    }
                }
            }
            // A foreign struct's field hands out a raw path without a call.
            ExprKind::Field(base, _) => {
                if ty_contains_pathbuf(cx, typeck.expr_ty(expr))
                    && !ty_contains_pathbuf(cx, typeck.expr_ty(base))
                {
                    self.emit(cx, expr.span);
                }
            }
            ExprKind::Call(callee, args) => {
                if let ExprKind::Path(qpath) = callee.kind {
                    if let rustc_hir::QPath::TypeRelative(qself, _) = qpath {
                        if hir_ty_explicitly_flagged(cx, qself) {
                            return;
                        }
                    }
                    let res = cx.qpath_res(&qpath, callee.hir_id);
                    if res_is_pathbuf_assoc(cx, res) {
                        return;
                    }
                    if matches!(res, Res::Def(DefKind::Ctor(..), _))
                        && args
                            .iter()
                            .any(|arg| ty_contains_pathbuf(cx, typeck.expr_ty(arg)))
                    {
                        return;
                    }
                }
                let expr_ty = typeck.expr_ty(expr);
                if ty_contains_pathbuf(cx, expr_ty) {
                    self.emit(cx, expr.span);
                }
            }
            _ => {}
        }
    }
}

struct ExplicitPathBufFinder<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    found: bool,
}

impl<'tcx> Visitor<'tcx> for ExplicitPathBufFinder<'_, 'tcx> {
    fn visit_ty(&mut self, ty: &'tcx Ty<'tcx, AmbigArg>) {
        if self.found {
            return;
        }
        if let TyKind::Path(qpath) = ty.kind {
            let res = self.cx.qpath_res(&qpath, ty.hir_id);
            if res_is_pathbuf(self.cx, res) || res_is_pathbuf_alias(self.cx, res) {
                self.found = true;
                return;
            }
        }
        rustc_hir::intravisit::walk_ty(self, ty);
    }
}

fn hir_ty_explicitly_flagged<'tcx>(cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx>) -> bool {
    let mut finder = ExplicitPathBufFinder { cx, found: false };
    if let Some(ambig) = ty.try_as_ambig_ty() {
        finder.visit_ty(ambig);
    }
    finder.found
}

fn should_skip(cx: &LateContext<'_>, span: Span) -> bool {
    span.in_external_macro(cx.sess().source_map()) || is_allowlisted(cx, span)
}

fn is_allowlisted(cx: &LateContext<'_>, span: Span) -> bool {
    let callsite = span.source_callsite();
    let filename = match cx.sess().source_map().span_to_filename(callsite) {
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
    path_is_allowlisted(&filename)
}

fn path_is_allowlisted(path: &str) -> bool {
    let normalized = normalize_slashes(path);
    ALLOWLIST
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|allowed| normalized == allowed || normalized.ends_with(&format!("/{allowed}")))
}

fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

fn ty_contains_pathbuf<'tcx>(cx: &LateContext<'tcx>, ty: MidTy<'tcx>) -> bool {
    let mut visited = Vec::new();
    ty_contains_pathbuf_with_env(cx, cx.typing_env(), ty, &mut visited)
}

fn ty_contains_pathbuf_with_env<'tcx>(
    cx: &LateContext<'tcx>,
    typing_env: ty::TypingEnv<'tcx>,
    ty: MidTy<'tcx>,
    visited: &mut Vec<MidTy<'tcx>>,
) -> bool {
    if visited.contains(&ty) {
        return false;
    }
    visited.push(ty);

    let normalized = if matches!(ty.kind(), ty::Alias(..)) && !ty.has_param() {
        cx.tcx
            .try_normalize_erasing_regions(typing_env, ty::Unnormalized::new_wip(ty))
            .unwrap_or(ty)
    } else {
        ty
    };
    if normalized != ty && ty_contains_pathbuf_with_env(cx, typing_env, normalized, visited) {
        return true;
    }

    for arg in normalized.walk() {
        let Some(inner) = arg.as_type() else {
            continue;
        };
        if inner != normalized
            && matches!(inner.kind(), ty::Alias(..))
            && !inner.has_param()
            && ty_contains_pathbuf_with_env(cx, typing_env, inner, visited)
        {
            return true;
        }
        if let ty::Adt(adt_def, _) = inner.kind() {
            if is_pathbuf_def_id(cx, adt_def.did()) {
                return true;
            }
        }
    }
    false
}

fn res_is_pathbuf(cx: &LateContext<'_>, res: Res) -> bool {
    match res {
        Res::Def(_, def_id) => is_pathbuf_def_id(cx, def_id),
        _ => false,
    }
}

fn res_is_pathbuf_alias<'tcx>(cx: &LateContext<'tcx>, res: Res) -> bool {
    let Res::Def(DefKind::TyAlias, def_id) = res else {
        return false;
    };
    let alias_ty = cx
        .tcx
        .type_of(def_id)
        .instantiate_identity()
        .skip_norm_wip();
    let typing_env = ty::TypingEnv::non_body_analysis(cx.tcx, def_id);
    let mut visited = Vec::new();
    ty_contains_pathbuf_with_env(cx, typing_env, alias_ty, &mut visited)
}

fn is_pathbuf_def_id(cx: &LateContext<'_>, def_id: DefId) -> bool {
    let def_path = cx.get_def_path(def_id);
    def_path.len() == PATHBUF_DEF_PATH.len()
        && def_path
            .iter()
            .zip(PATHBUF_DEF_PATH.iter())
            .all(|(actual, expected)| *actual == Symbol::intern(expected))
}

fn res_is_pathbuf_assoc(cx: &LateContext<'_>, res: Res) -> bool {
    match res {
        Res::Def(_, def_id) => {
            let def_path = cx.get_def_path(def_id);
            def_path.len() > PATHBUF_DEF_PATH.len()
                && def_path
                    .iter()
                    .take(PATHBUF_DEF_PATH.len())
                    .zip(PATHBUF_DEF_PATH.iter())
                    .all(|(actual, expected)| *actual == Symbol::intern(expected))
        }
        _ => false,
    }
}

#[test]
fn allowlist_matches_exact_boundary_only() {
    assert!(path_is_allowlisted("crates/zccache-core/src/path.rs"));
    assert!(path_is_allowlisted(
        "/checkout/crates/zccache-core/src/path.rs"
    ));
    assert!(path_is_allowlisted(
        r"C:\checkout\crates\zccache-core\src\path.rs"
    ));
    assert!(!path_is_allowlisted(
        "crates/evil_crates/zccache-core/src/path.rs"
    ));
    assert!(!path_is_allowlisted("crates/zccache-ipc/src/platform.rs"));
    assert!(!path_is_allowlisted("crates/zccache-cli/src/lib.rs"));
    assert!(!path_is_allowlisted("crates/zccache/build.rs"));
}

#[cfg(test)]
mod ui_test_support {
    include!("../../ui_test_support.rs");
}

#[test]
fn ui() {
    ui_test_support::run(env!("CARGO_PKG_NAME"), env!("CARGO_MANIFEST_DIR"));
}

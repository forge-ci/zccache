//! `ban_db_open_in_loop` (zccache#2443, ported from soldr#5148): a database
//! handle is opened once per owner and reused, never once per loop iteration.
//!
//! Opening `fjall::Database` replays its journals and takes the store's
//! exclusive lock file; opening a `rusqlite::Connection` re-reads the schema and
//! re-applies pragmas. Per-iteration opens multiply that cost by the loop count
//! and, for fjall, race the lock against the previous iteration's handle.
//! soldr measured 10-40x a reused write for SQLite (soldr#980 and soldr#4534
//! were `SQLITE_BUSY` storms of this shape). The daemon's `FjallMetadataStore`
//! is opened once and shared (`open_daemon_kv`); this lint keeps it that way.
//!
//! The lint recognises the *shape* of an open rather than a list of names:
//!
//! 1. **Opener shape** -- a call whose return value (with `Result` / `Option`
//!    peeled) owns a `fjall::Database` or `rusqlite::Connection`, transitively
//!    through fields or generic arguments, while none of its inputs already
//!    owns one. `FjallMetadataStore::open` matches through its `db` field; the
//!    input rule keeps transfers (`Option::take`, newtype constructors) out.
//! 2. **Wrapper shape** -- a call to a free function `f` whose module also
//!    defines an `f_in` that takes a handle: `f(path)` opens internally,
//!    `f_in(&handle)` reuses.
//! 3. **Local helper shape** -- a call to a function of the crate being
//!    checked whose body (closures included) makes an opener or wrapper call,
//!    directly or through another such helper. Methods taking `&self` or
//!    `&mut self` are exempt: they are owners that open lazily and keep the
//!    handle (`SharedState::kv_store` caches behind a lock).
//!
//! `Arc` / `Rc` are shared handles, not opens: a getter returning a clone of
//! one (`current_durable_kv()`) is reuse, so the ownership walk stops there.
//! Intentional per-iteration opens are listed, with a reason, in
//! `src/allowlist.txt`.
//!
//! Any shape is reported when it sits lexically inside a `loop`, `for` or
//! `while` body, or inside a closure passed to an `Iterator` / rayon adaptor,
//! within the same function. Test sources are out of scope: reopen-after-crash
//! tests open in loops on purpose.

#![feature(rustc_private, default_field_values)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_middle;
extern crate rustc_span;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::{DefId, LocalDefId};
use rustc_hir::intravisit::{self, Visitor};
use rustc_hir::{Expr, ExprKind, Node};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::hir::nested_filter;
use rustc_middle::ty::{self, Ty, TyCtxt, TypeckResults};
use rustc_span::symbol::Symbol;
use rustc_span::{FileName, RemapPathScopeComponents};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects opening a database handle (`fjall::Database`, including through
    /// `FjallMetadataStore`, or `rusqlite::Connection`) inside a loop body or an
    /// iterator closure (zccache#2443).
    ///
    /// ### Why is this bad?
    ///
    /// Each open replays journals or re-reads the schema and takes the store's
    /// lock. Per-iteration opens multiply that by the loop count and contend
    /// with the previous iteration's handle.
    ///
    /// ### Example
    ///
    /// ```rust,ignore
    /// for repo in repos {
    ///     FjallMetadataStore::open_default(&kv_dir)?.put_depgraph_entry(&repo, k, v)?;
    /// }
    /// ```
    ///
    /// Use instead:
    ///
    /// ```rust,ignore
    /// let store = FjallMetadataStore::open_default(&kv_dir)?;
    /// for repo in repos {
    ///     store.put_depgraph_entry(&repo, k, v)?;
    /// }
    /// ```
    pub BAN_DB_OPEN_IN_LOOP,
    Deny,
    "open a database handle once outside the loop and reuse it (zccache#2443)"
}

/// Handle types whose construction is an open: `(crate root, type name)`.
const HANDLE_TYPES: &[(&str, &str)] = &[("fjall", "Database"), ("rusqlite", "Connection")];

/// How deep the ownership walk follows fields and generic arguments.
const MAX_OWNERSHIP_DEPTH: usize = 6;

/// Shared-ownership pointers: holding a clone is reuse of an opened handle.
const SHARED_POINTERS: &[&str] = &["Arc", "Rc", "Weak"];

/// Source files whose per-iteration opens are intentional, matched against
/// the tail of the path. Each entry carries its reason.
const ALLOWLIST: &str = include_str!("allowlist.txt");

thread_local! {
    /// Functions of the crate being checked that open a handle on every call,
    /// with the call that makes them do so. Filled by `check_crate` before any
    /// expression is checked.
    static OPENS_PER_CALL: RefCell<HashMap<LocalDefId, String>> = RefCell::new(HashMap::new());
}

impl<'tcx> LateLintPass<'tcx> for BanDbOpenInLoop {
    fn check_crate(&mut self, cx: &LateContext<'tcx>) {
        let opens = if cx.tcx.sess.is_test_crate() {
            HashMap::new()
        } else {
            opens_per_call(cx)
        };
        OPENS_PER_CALL.with(|cell| *cell.borrow_mut() = opens);
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !matches!(expr.kind, ExprKind::Call(..) | ExprKind::MethodCall(..)) {
            return;
        }
        let filename = source_filename(cx, expr);
        if !is_in_scope(&filename, cx.tcx.sess.is_test_crate()) || is_allowlisted(&filename) {
            return;
        }
        let typeck = cx.typeck_results();
        let Some(context) = repeating_context(cx, typeck, expr) else {
            return;
        };
        let Some(callee) = call_def_id(typeck, expr) else {
            return;
        };
        let reason = direct_open_reason(cx, typeck, expr, callee).or_else(|| {
            let local = callee.as_local()?;
            OPENS_PER_CALL.with(|cell| {
                cell.borrow()
                    .get(&local)
                    .map(|via| format!("opens a database handle on every call ({via})"))
            })
        });
        let Some(reason) = reason else {
            return;
        };
        let callee_name = cx.tcx.def_path_str(callee);
        // Keep the substring "ui" out of this message: compiletest normalizes
        // the fixture directory name and would rewrite it to `$DIR` mid-word.
        cx.opt_span_lint(
            BAN_DB_OPEN_IN_LOOP,
            Some(expr.span),
            DiagDecorator(move |diag| {
                diag.primary_message(format!(
                    "`{callee_name}` {reason}, inside {context}; open the handle once outside \
                     the loop and reuse it (zccache#2443)"
                ));
            }),
        );
    }
}

/// The functions of this crate that open a handle on every call, following
/// calls between local functions to a fixed point.
fn opens_per_call(cx: &LateContext<'_>) -> HashMap<LocalDefId, String> {
    let tcx = cx.tcx;
    let mut opens: HashMap<LocalDefId, String> = HashMap::new();
    let mut callers_of: HashMap<LocalDefId, Vec<LocalDefId>> = HashMap::new();
    for owner in tcx.hir_body_owners() {
        if !matches!(tcx.def_kind(owner), DefKind::Fn | DefKind::AssocFn)
            || is_owner_method(tcx, owner)
        {
            continue;
        }
        let mut collector = CallCollector {
            cx,
            typeck: tcx.typeck(owner),
            direct: None,
            local_callees: Vec::new(),
        };
        collector.visit_body(tcx.hir_body_owned_by(owner));
        for callee in collector.local_callees {
            callers_of.entry(callee).or_default().push(owner);
        }
        if let Some(reason) = collector.direct {
            opens.insert(owner, reason);
        }
    }
    let mut work: Vec<LocalDefId> = opens.keys().copied().collect();
    let mut seen: HashSet<LocalDefId> = work.iter().copied().collect();
    while let Some(callee) = work.pop() {
        let via = format!("via `{}`", tcx.def_path_str(callee.to_def_id()));
        for caller in callers_of.get(&callee).into_iter().flatten() {
            if seen.insert(*caller) && !is_owner_method(tcx, *caller) {
                opens.entry(*caller).or_insert_with(|| via.clone());
                work.push(*caller);
            }
        }
    }
    opens
}

/// A method whose receiver borrows `self` owns its handle and may open it
/// lazily (directly or behind interior mutability); calling it in a loop
/// reuses the handle it keeps.
fn is_owner_method(tcx: TyCtxt<'_>, def_id: LocalDefId) -> bool {
    if tcx.def_kind(def_id) != DefKind::AssocFn
        || !tcx.associated_item(def_id.to_def_id()).is_method()
    {
        return false;
    }
    let sig = tcx.fn_sig(def_id).skip_binder().skip_binder();
    sig.inputs()
        .first()
        .is_some_and(|receiver| matches!(receiver.kind(), ty::Ref(..)))
}

struct CallCollector<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    direct: Option<String>,
    local_callees: Vec<LocalDefId>,
}

impl<'tcx> Visitor<'tcx> for CallCollector<'_, 'tcx> {
    type NestedFilter = nested_filter::OnlyBodies;

    fn maybe_tcx(&mut self) -> Self::MaybeTyCtxt {
        self.cx.tcx
    }

    fn visit_expr(&mut self, expr: &'tcx Expr<'tcx>) {
        if let Some(callee) = call_def_id(self.typeck, expr) {
            if self.direct.is_none() {
                self.direct = direct_open_reason(self.cx, self.typeck, expr, callee)
                    .map(|_| format!("via `{}`", self.cx.tcx.def_path_str(callee)));
            }
            if let Some(local) = callee.as_local() {
                self.local_callees.push(local);
            }
        }
        intravisit::walk_expr(self, expr);
    }
}

/// Why a call opens a handle by itself: the wrapper or opener shape.
fn direct_open_reason<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    expr: &'tcx Expr<'tcx>,
    callee: DefId,
) -> Option<String> {
    if let Some(reuse) = reuse_sibling(cx, callee) {
        return Some(format!(
            "opens a handle per call; call `{reuse}` with a handle opened once"
        ));
    }
    is_opener(cx, typeck, expr).then(|| "returns a freshly opened database handle".to_string())
}

/// Production sources of every workspace crate plus the fixtures. Tests open
/// stores in loops on purpose (reopen-after-crash and soak tests).
fn is_in_scope(filename: &str, is_test_crate: bool) -> bool {
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        return true;
    }
    if is_test_crate {
        return false;
    }
    let in_crate_src = filename.contains("crates/") && filename.contains("/src/");
    let is_test_only = filename.contains("/tests/")
        || filename.ends_with("_tests.rs")
        || filename.ends_with("/tests.rs");
    in_crate_src && !is_test_only
}

/// Describe the nearest enclosing construct that runs `expr` repeatedly, if
/// any, without leaving the enclosing function.
fn repeating_context<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> Option<&'static str> {
    let mut child = expr.hir_id;
    for (parent_id, node) in cx.tcx.hir_parent_iter(expr.hir_id) {
        match node {
            Node::Item(_) | Node::ImplItem(_) | Node::TraitItem(_) | Node::ForeignItem(_) => {
                return None;
            }
            Node::Expr(parent) => match parent.kind {
                ExprKind::Loop(..) => return Some("a loop body"),
                ExprKind::MethodCall(_, _, args, _)
                    if args.iter().any(|arg| {
                        arg.hir_id == child && matches!(arg.kind, ExprKind::Closure(..))
                    }) && is_iterator_adaptor(cx, typeck, parent) =>
                {
                    return Some("an iterator closure");
                }
                _ => {}
            },
            _ => {}
        }
        child = parent_id;
    }
    None
}

fn is_iterator_adaptor<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    call: &'tcx Expr<'tcx>,
) -> bool {
    let Some(def_id) = typeck.type_dependent_def_id(call.hir_id) else {
        return false;
    };
    let path = cx.get_def_path(def_id);
    let first = path.first().map(Symbol::as_str);
    matches!(first, Some("core" | "std" | "rayon"))
        && path.iter().any(|segment| {
            matches!(
                segment.as_str(),
                "Iterator" | "ParallelIterator" | "IndexedParallelIterator"
            )
        })
}

fn call_def_id<'tcx>(typeck: &'tcx TypeckResults<'tcx>, expr: &'tcx Expr<'tcx>) -> Option<DefId> {
    match expr.kind {
        ExprKind::MethodCall(..) => typeck.type_dependent_def_id(expr.hir_id),
        ExprKind::Call(callee, _) => match callee.kind {
            ExprKind::Path(qpath) => match typeck.qpath_res(&qpath, callee.hir_id) {
                Res::Def(DefKind::Fn | DefKind::AssocFn, def_id) => Some(def_id),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// The `f_in` sibling of a free function `f`, when its module defines one
/// that takes a handle. The handle check keeps unrelated `_in` names out
/// (`f_in(dir)` meaning "in this directory").
fn reuse_sibling(cx: &LateContext<'_>, callee: DefId) -> Option<String> {
    if cx.tcx.def_kind(callee) != DefKind::Fn {
        return None;
    }
    let name = cx.tcx.item_name(callee);
    if name.as_str().ends_with("_in") {
        return None;
    }
    let module = cx.tcx.parent(callee);
    if cx.tcx.def_kind(module) != DefKind::Mod {
        return None;
    }
    let wanted = format!("{}_in", name.as_str());
    let children = match module.as_local() {
        Some(local) => cx.tcx.module_children_local(local),
        None => cx.tcx.module_children(module),
    };
    let sibling = children
        .iter()
        .find(|child| child.ident.name.as_str() == wanted)?
        .res
        .opt_def_id()
        .filter(|def_id| cx.tcx.def_kind(*def_id) == DefKind::Fn)?;
    let takes_handle = cx
        .tcx
        .fn_sig(sibling)
        .skip_binder()
        .skip_binder()
        .inputs()
        .iter()
        .any(|input| owns_handle(cx, input.peel_refs(), 0));
    takes_handle.then(|| format!("{}_in", cx.tcx.def_path_str(callee)))
}

/// Whether the call returns a newly owned handle: its peeled return type owns
/// one and none of its inputs already did.
fn is_opener<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> bool {
    let returned = peel_result_option(cx, typeck.expr_ty(expr));
    if !owns_handle(cx, returned, 0) {
        return false;
    }
    let inputs: Vec<&Expr<'_>> = match expr.kind {
        ExprKind::Call(_, args) => args.iter().collect(),
        ExprKind::MethodCall(_, receiver, args, _) => {
            std::iter::once(receiver).chain(args.iter()).collect()
        }
        _ => return false,
    };
    !inputs
        .iter()
        .any(|input| owns_handle(cx, typeck.expr_ty(input).peel_refs(), 0))
}

fn peel_result_option<'tcx>(cx: &LateContext<'tcx>, mut ty: Ty<'tcx>) -> Ty<'tcx> {
    loop {
        let ty::Adt(adt, args) = ty.kind() else {
            return ty;
        };
        let path = cx.get_def_path(adt.did());
        let is_wrapper = matches!(path.first().map(Symbol::as_str), Some("core" | "std"))
            && matches!(path.last().map(Symbol::as_str), Some("Result" | "Option"));
        let Some(inner) = args.types().next().filter(|_| is_wrapper) else {
            return ty;
        };
        ty = inner;
    }
}

/// True for a [`HANDLE_TYPES`] type. A local module of the crate's name counts
/// too, which is how the fixtures model crates they cannot depend on.
fn is_handle_type(cx: &LateContext<'_>, def_id: DefId) -> bool {
    let path = cx.get_def_path(def_id);
    let root = if def_id.is_local() {
        path.get(1)
    } else {
        path.first()
    };
    let (Some(root), Some(last)) = (root, path.last()) else {
        return false;
    };
    HANDLE_TYPES
        .iter()
        .any(|(krate, name)| root.as_str() == *krate && last.as_str() == *name)
}

/// Whether `ty` owns a handle through fields or generic arguments. References
/// and raw pointers do not own.
fn owns_handle<'tcx>(cx: &LateContext<'tcx>, ty: Ty<'tcx>, depth: usize) -> bool {
    if depth > MAX_OWNERSHIP_DEPTH {
        return false;
    }
    match ty.kind() {
        ty::Adt(adt, args) => {
            if is_handle_type(cx, adt.did()) {
                return true;
            }
            let path = cx.get_def_path(adt.did());
            let std_root = matches!(
                path.first().map(Symbol::as_str),
                Some("core" | "std" | "alloc")
            );
            if std_root
                && path
                    .last()
                    .is_some_and(|name| SHARED_POINTERS.contains(&name.as_str()))
            {
                return false;
            }
            if args.types().any(|arg| owns_handle(cx, arg, depth + 1)) {
                return true;
            }
            // std/core internals reach their element types through raw
            // pointers; the generic-argument walk above already covers them.
            if std_root {
                return false;
            }
            adt.all_fields().any(|field| {
                owns_handle(cx, field.ty(cx.tcx, *args).skip_normalization(), depth + 1)
            })
        }
        ty::Tuple(items) => items.iter().any(|item| owns_handle(cx, item, depth + 1)),
        ty::Array(item, _) | ty::Slice(item) => owns_handle(cx, *item, depth + 1),
        _ => false,
    }
}

fn is_allowlisted(filename: &str) -> bool {
    ALLOWLIST
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .any(|entry| filename.ends_with(entry))
}

fn source_filename(cx: &LateContext<'_>, expr: &Expr<'_>) -> String {
    let name = match cx.sess().source_map().span_to_filename(expr.span) {
        FileName::Real(real) => real
            .path(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string_lossy()
            .into_owned(),
        other => other
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    };
    name.replace('\\', "/")
}

#[cfg(test)]
mod ui_test_support {
    include!("../../ui_test_support.rs");
}

#[test]
fn ui() {
    ui_test_support::run(env!("CARGO_PKG_NAME"), env!("CARGO_MANIFEST_DIR"));
}

#[test]
fn scope_is_production_sources_and_fixtures() {
    assert!(is_in_scope(
        "/repo/crates/zccache-daemon-core/src/daemon/server/kv_checkpoint.rs",
        false
    ));
    assert!(is_in_scope("ui/disallowed.rs", true));
    assert!(!is_in_scope(
        "/repo/crates/zccache-core/src/kv_store_tests.rs",
        false
    ));
    assert!(!is_in_scope("/repo/crates/zccache/tests/kv.rs", false));
    assert!(!is_in_scope(
        "/repo/crates/zccache-daemon-core/src/daemon/server/kv_checkpoint.rs",
        true
    ));
}

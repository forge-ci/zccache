#![feature(rustc_private, default_field_values)]

extern crate rustc_ast;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_lint_defs;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

dylint_linting::dylint_library!();

use rustc_ast::LitKind;
use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{
    BinOpKind, Expr, ExprKind, Item, ItemKind, Pat, PatExprKind, PatKind, VariantData,
};
use rustc_lint::{LateContext, LateLintPass, Lint, LintContext};
use rustc_middle::ty::{self, Ty};
use rustc_span::{FileName, RemapPathScopeComponents, Span};

rustc_lint_defs::declare_lint! {
    /// A struct field named like a closed set (`status`, `link_mode`, ...)
    /// must hold a domain enum, not a string: a typo in a string compiles and
    /// silently never matches.
    pub BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
    Deny,
    "use a domain enum instead of a string for a closed-set struct field"
}
rustc_lint_defs::declare_lint! {
    /// Target triples are classified once by `zccache_core::host::TargetTriple`,
    /// not by substring checks that misread ABI variants.
    pub BAN_RAW_TARGET_TRIPLE_STRING_OPS,
    Deny,
    "use zccache_core::host::TargetTriple instead of target-triple string checks"
}
rustc_lint_defs::declare_lint! {
    /// The host OS and architecture come from `zccache_core::host`, not from
    /// comparing `std::env::consts` strings.
    pub BAN_RAW_STD_ENV_CONSTS_CMP,
    Deny,
    "use zccache_core::host::TargetOs instead of comparing std::env::consts"
}

struct StringlyTypes;
rustc_lint_defs::impl_lint_pass!(StringlyTypes => [
    BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
    BAN_RAW_TARGET_TRIPLE_STRING_OPS,
    BAN_RAW_STD_ENV_CONSTS_CMP
]);

#[unsafe(no_mangle)]
pub fn register_lints(_: &rustc_session::Session, store: &mut rustc_lint::LintStore) {
    store.register_lints(&[
        BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
        BAN_RAW_TARGET_TRIPLE_STRING_OPS,
        BAN_RAW_STD_ENV_CONSTS_CMP,
    ]);
    store.register_late_lint_pass(Box::new(|_| Box::new(StringlyTypes)));
}

const CLOSED_SET_WORDS: &[&str] = &[
    "mode", "kind", "state", "status", "outcome", "format", "backend", "tier", "verdict", "triple",
];

/// Fields that stay strings, one `path<TAB>struct<TAB>field<TAB>reason` each.
const FIELD_EDGES: &str = include_str!("field_edges.txt");

/// The single owner of target-triple parsing.
const TRIPLE_OWNER: &str = "crates/zccache-core/src/host.rs";

const TRIPLE_FRAGMENTS: &[&str] = &[
    "pc-windows",
    "-windows-msvc",
    "-windows-gnu",
    "apple-darwin",
    "unknown-linux",
    "-linux-gnu",
    "-linux-musl",
];

/// Whole suffixes that classify a triple by ABI.
const TRIPLE_SUFFIXES: &[&str] = &["-msvc", "-gnu", "-musl", "-gnullvm", "-darwin"];

const ARCH_PREFIXES: &[&str] = &["x86_64-", "aarch64-"];

impl<'tcx> LateLintPass<'tcx> for StringlyTypes {
    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
        let ItemKind::Struct(ident, _, VariantData::Struct { fields, .. }) = item.kind else {
            return;
        };
        if cx.sess().is_test_crate() || item.span.from_expansion() {
            return;
        }
        let file = source_filename(cx, item.span);
        if !is_in_scope(&file) {
            return;
        }
        for field in fields {
            let name = field.ident.name.as_str();
            let Some(word) = closed_set_word(name) else {
                continue;
            };
            let field_ty = cx
                .tcx
                .type_of(field.def_id)
                .instantiate_identity()
                .skip_norm_wip();
            if is_stringly(cx, field_ty) && !is_field_edge(&file, ident.name.as_str(), name) {
                emit(
                    cx,
                    BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
                    field.span,
                    format!(
                        "struct field `{name}` holds the closed set `{word}` as a string; \
                         use a domain enum"
                    ),
                );
            }
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !matches!(
            expr.kind,
            ExprKind::Binary(..) | ExprKind::Match(..) | ExprKind::MethodCall(..)
        ) || cx.sess().is_test_crate()
        {
            return;
        }
        let file = source_filename(cx, expr.span);
        if !is_in_scope(&file) || file.ends_with(TRIPLE_OWNER) {
            return;
        }
        check_triple_ops(cx, expr);
        check_env_consts(cx, expr);
    }
}

fn check_triple_ops(cx: &LateContext<'_>, expr: &Expr<'_>) {
    match expr.kind {
        ExprKind::MethodCall(segment, _, [arg], _) => {
            let method = segment.ident.name.as_str();
            if let Some(text) = str_literal(arg) {
                if is_triple_check(method, &text) {
                    emit_triple(cx, expr.span, &text);
                }
            }
        }
        ExprKind::Binary(op, lhs, rhs) if matches!(op.node, BinOpKind::Eq | BinOpKind::Ne) => {
            for text in [lhs, rhs].into_iter().filter_map(str_literal) {
                if has_triple_fragment(&text) {
                    emit_triple(cx, expr.span, &text);
                }
            }
        }
        ExprKind::Match(_, arms, _) => {
            for arm in arms {
                check_triple_pat(cx, arm.pat);
            }
        }
        _ => {}
    }
}

fn check_triple_pat(cx: &LateContext<'_>, pat: &Pat<'_>) {
    match pat.kind {
        PatKind::Expr(expr) => {
            if let PatExprKind::Lit { lit, .. } = expr.kind {
                if let LitKind::Str(symbol, _) = lit.node {
                    if has_triple_fragment(symbol.as_str()) {
                        emit_triple(cx, pat.span, symbol.as_str());
                    }
                }
            }
        }
        PatKind::Or(pats) | PatKind::Tuple(pats, _) | PatKind::TupleStruct(_, pats, _) => {
            for pat in pats {
                check_triple_pat(cx, pat);
            }
        }
        _ => {}
    }
}

fn check_env_consts(cx: &LateContext<'_>, expr: &Expr<'_>) {
    let hit = match expr.kind {
        ExprKind::Binary(op, lhs, rhs) if matches!(op.node, BinOpKind::Eq | BinOpKind::Ne) => {
            env_const(cx, lhs).or_else(|| env_const(cx, rhs))
        }
        ExprKind::Match(scrutinee, _, _) => env_const(cx, scrutinee),
        ExprKind::MethodCall(segment, receiver, _, _)
            if matches!(
                segment.ident.name.as_str(),
                "eq_ignore_ascii_case" | "contains" | "starts_with" | "ends_with"
            ) =>
        {
            env_const(cx, receiver)
        }
        _ => None,
    };
    if let Some(name) = hit {
        emit(
            cx,
            BAN_RAW_STD_ENV_CONSTS_CMP,
            expr.span,
            format!(
                "string comparison against `std::env::consts::{name}`; use `zccache_core::host`"
            ),
        );
    }
}

fn env_const(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<&'static str> {
    match expr.peel_drop_temps().kind {
        ExprKind::AddrOf(_, _, inner) => env_const(cx, inner),
        ExprKind::Tup(items) => items.iter().find_map(|item| env_const(cx, item)),
        ExprKind::Path(path) => {
            let Res::Def(_, def_id) = cx.qpath_res(&path, expr.hir_id) else {
                return None;
            };
            let path = cx.get_def_path(def_id);
            let path: Vec<_> = path.iter().map(|part| part.as_str()).collect();
            match path.as_slice() {
                [.., "env", "consts", "OS"] => Some("OS"),
                [.., "env", "consts", "ARCH"] => Some("ARCH"),
                [.., "env", "consts", "FAMILY"] => Some("FAMILY"),
                _ => None,
            }
        }
        _ => None,
    }
}

fn str_literal(expr: &Expr<'_>) -> Option<String> {
    match expr.peel_drop_temps().kind {
        ExprKind::AddrOf(_, _, inner) => str_literal(inner),
        ExprKind::Lit(lit) => match lit.node {
            LitKind::Str(symbol, _) => Some(symbol.as_str().to_owned()),
            _ => None,
        },
        _ => None,
    }
}

fn has_triple_fragment(text: &str) -> bool {
    TRIPLE_FRAGMENTS.iter().any(|part| text.contains(part))
}

fn is_triple_check(method: &str, text: &str) -> bool {
    match method {
        "contains" | "eq_ignore_ascii_case" => has_triple_fragment(text),
        "starts_with" => has_triple_fragment(text) || ARCH_PREFIXES.contains(&text),
        "ends_with" => has_triple_fragment(text) || TRIPLE_SUFFIXES.contains(&text),
        _ => false,
    }
}

/// `String`, `&str`, `Cow<str>` and `Box<str>`, directly or inside `Option`.
/// This reads resolved types, so an alias cannot hide one.
fn is_stringly<'tcx>(cx: &LateContext<'tcx>, field: Ty<'tcx>) -> bool {
    match field.kind() {
        ty::Str => true,
        ty::Ref(_, inner, _) => is_stringly(cx, *inner),
        ty::Adt(adt, args) => {
            let path = cx.get_def_path(adt.did());
            match path.last().map(|name| name.as_str()) {
                Some("String") => true,
                Some("Option" | "Cow" | "Box") => args
                    .types()
                    .next()
                    .is_some_and(|inner| is_stringly(cx, inner)),
                _ => false,
            }
        }
        _ => false,
    }
}

fn closed_set_word(field: &str) -> Option<&'static str> {
    CLOSED_SET_WORDS.iter().copied().find(|word| {
        field == *word
            || field
                .strip_suffix(word)
                .is_some_and(|prefix| prefix.ends_with('_'))
    })
}

struct FieldEdge<'a> {
    path: &'a str,
    owner: &'a str,
    field: &'a str,
}

fn field_edges() -> impl Iterator<Item = FieldEdge<'static>> {
    FIELD_EDGES
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| match line.split('\t').collect::<Vec<_>>()[..] {
            [path, owner, field, reason] if !reason.trim().is_empty() => {
                Some(FieldEdge { path, owner, field })
            }
            _ => None,
        })
}

fn is_field_edge(file: &str, owner: &str, field: &str) -> bool {
    field_edges().any(|edge| {
        edge.owner == owner
            && edge.field == field
            && (file == edge.path || file.ends_with(&format!("/{}", edge.path)))
    })
}

fn emit_triple(cx: &LateContext<'_>, span: Span, text: &str) {
    emit(
        cx,
        BAN_RAW_TARGET_TRIPLE_STRING_OPS,
        span,
        format!(
            "target-triple string check `{text}`; parse with `zccache_core::host::TargetTriple`"
        ),
    );
}

fn emit(cx: &LateContext<'_>, lint: &'static Lint, span: Span, message: String) {
    cx.opt_span_lint(
        lint,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn is_in_scope(file: &str) -> bool {
    if file.starts_with("ui/") || file.contains("/ui/") {
        return true;
    }
    let in_sources =
        (file.starts_with("crates/") || file.contains("/crates/")) && file.contains("/src/");
    let is_test = file.contains("/tests/")
        || file.contains("/zccache-test-support/")
        || file.ends_with("/tests.rs")
        || file.ends_with("_test.rs")
        || file.ends_with("_tests.rs");
    in_sources && !is_test
}

fn source_filename(cx: &LateContext<'_>, span: Span) -> String {
    let name = match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real) => real.local_path().map_or_else(
            || {
                real.path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            },
            |path| path.to_string_lossy().into_owned(),
        ),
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
fn closed_set_words_match_whole_name_parts() {
    assert_eq!(closed_set_word("mode"), Some("mode"));
    assert_eq!(closed_set_word("link_mode"), Some("mode"));
    assert_eq!(closed_set_word("target_triple"), Some("triple"));
    for open in ["chmod", "estate", "reformat", "mode_flag", "crate_name"] {
        assert_eq!(closed_set_word(open), None, "{open}");
    }
}

#[test]
fn triple_checks_ignore_unrelated_suffixes() {
    assert!(is_triple_check("ends_with", "-msvc"));
    assert!(is_triple_check("contains", "-linux-musl"));
    assert!(is_triple_check("starts_with", "aarch64-"));
    assert!(!is_triple_check("ends_with", ".json"));
    assert!(!is_triple_check("push_str", "x86_64-pc-windows-msvc"));
}

/// The list may only shrink: every row must still name a string field.
#[test]
fn field_edges_are_unique_and_live() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let rows = FIELD_EDGES
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .count();
    assert_eq!(
        field_edges().count(),
        rows,
        "each row needs four tab-separated columns"
    );
    let mut seen = std::collections::BTreeSet::new();
    for FieldEdge { path, owner, field } in field_edges() {
        assert!(
            seen.insert((path, owner, field)),
            "duplicate row: {path} {owner} {field}"
        );
        let source = std::fs::read_to_string(root.join(path)).expect(path);
        let start = [" {", "<"]
            .iter()
            .find_map(|end| source.find(&format!("struct {owner}{end}")))
            .unwrap_or_else(|| panic!("stale row: no struct {owner} in {path}"));
        let live = source[start..]
            .lines()
            .skip(1)
            .map(str::trim)
            .take_while(|line| !line.starts_with('}'))
            .any(|line| {
                let line = line
                    .trim_start_matches("pub ")
                    .trim_start_matches("pub(crate) ")
                    .trim_start_matches("pub(super) ");
                line.strip_prefix(field)
                    .and_then(|rest| rest.strip_prefix(':'))
                    .is_some_and(|ty| ty.contains("String") || ty.contains("str"))
            });
        assert!(
            live,
            "stale row: {owner}.{field} in {path} is no longer a string"
        );
    }
}

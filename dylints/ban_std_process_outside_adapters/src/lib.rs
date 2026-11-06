#![feature(rustc_private)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_span;

use rustc_errors::DiagDecorator;
use rustc_hir::{def::Res, AmbigArg, Expr, ExprKind, Ty, TyKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Bans `std::process::{Command, Child, ExitStatus}` outside the approved
    /// platform adapters and the explicit legacy allowlist, including
    /// module-qualified calls (`std::process::Command::new`), imported items
    /// (`use std::process::Child`), UFCS calls and function items.
    ///
    /// ### Why is this bad?
    ///
    /// `std::process` exposes the raw mechanism, not the semantics zccache
    /// needs. A raw `Command` has no lifetime containment, no window/console
    /// presentation policy, no bounded output capture and no exit
    /// classification; `Child` and `ExitStatus` carry host-shaped termination
    /// data that differs between Windows and Unix. kernal-api owns those
    /// capabilities (`spawn_sync`, `PlatformChild`, `ProcessSession`,
    /// `ProcessOutput`, `exit_code`, crash-context classification). Spawning
    /// directly re-derives the semantics per call site, which is where the
    /// leaked-child and Windows-only exit-code bugs come from.
    ///
    /// ### Known problems
    ///
    /// The workspace predates the kernal-api integration, so many files still
    /// construct `Command` and hand around `Child`. Those files are
    /// allowlisted per file and the allowlist is burned down incrementally.
    /// The allowlist is file-granular: it does not stop a *new* `std::process`
    /// call inside an already-listed file.
    ///
    /// ### Example
    ///
    /// ```rust,ignore
    /// let output = std::process::Command::new("clang").output()?;
    /// ```
    ///
    /// Use instead:
    ///
    /// ```rust,ignore
    /// let output = kernal_api::platform::process::run_bounded_command(..)?; // kernal-api capability
    /// ```
    pub BAN_STD_PROCESS_OUTSIDE_ADAPTERS,
    Deny,
    "ban std::process::{Command,Child,ExitStatus} outside the approved platform adapters"
}

/// Resolved `std::process` definitions the lint refuses. Matching is by
/// resolved `DefId` path, so aliases, `use` renames, UFCS and function items
/// are all covered — the written spelling is irrelevant.
const BANNED_PREFIXES: &[&[&str]] = &[
    &["std", "process", "Command"],
    &["std", "process", "Child"],
    &["std", "process", "ExitStatus"],
];

/// The only production sources allowed to name `std::process` directly: these
/// are where a native child handle crosses into a kernal-api facade type, or
/// where a documented product fallback has no facade equivalent yet
/// (`zccache/src/platform.rs` keeps the Windows `taskkill /T` tree kill).
const ADAPTER_EXEMPT_PATHS: &[&str] = &[
    "crates/zccache-ipc/src/platform.rs",
    "crates/zccache-daemon-core/src/platform.rs",
    "crates/zccache-cli-core/src/platform.rs",
    "crates/zccache/src/platform.rs",
];

const ALLOWLIST: &str = include_str!("allowlist.txt");

/// The approved facade spelling. Naming this path keeps lint users on the
/// canonical capability while letting handle-bearing signatures talk about the
/// facade type rather than the std one.
const FACADE_PROCESS_PREFIX: &str = "kernal_api::platform::process";

impl<'tcx> LateLintPass<'tcx> for BanStdProcessOutsideAdapters {
    fn check_ty(&mut self, cx: &LateContext<'tcx>, ty: &'tcx Ty<'tcx, AmbigArg>) {
        let TyKind::Path(qpath) = ty.kind else {
            return;
        };
        let res = cx.qpath_res(&qpath, ty.hir_id);
        if let Some(banned) = banned_prefix(cx, res) {
            if !is_facade_named(cx, ty.span) && !is_exempt(cx, ty.span) {
                emit_lint(cx, ty.span, banned);
            }
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let ExprKind::Path(qpath) = expr.kind else {
            return;
        };
        let res = cx.qpath_res(&qpath, expr.hir_id);
        if let Some(banned) = banned_prefix(cx, res) {
            if !is_facade_named(cx, expr.span) && !is_exempt(cx, expr.span) {
                emit_lint(cx, expr.span, banned);
            }
        }
    }
}

fn emit_lint(cx: &LateContext<'_>, span: Span, banned: &'static [&'static str]) {
    let item = banned.last().copied().unwrap_or("std::process");
    cx.opt_span_lint(
        BAN_STD_PROCESS_OUTSIDE_ADAPTERS,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(format!(
                "`std::process::{item}` is not allowed outside the approved platform adapters; \
                 use the kernal-api process capability that owns containment, bounded capture \
                 and exit classification"
            ));
        }),
    );
}

fn banned_prefix(cx: &LateContext<'_>, res: Res) -> Option<&'static [&'static str]> {
    let Res::Def(_, def_id) = res else {
        return None;
    };
    let def_path = cx.get_def_path(def_id);
    BANNED_PREFIXES
        .iter()
        .copied()
        .find(|prefix| path_has_prefix(&def_path, prefix))
}

fn path_has_prefix(def_path: &[Symbol], prefix: &[&str]) -> bool {
    def_path.len() >= prefix.len()
        && def_path
            .iter()
            .take(prefix.len())
            .zip(prefix.iter())
            .all(|(actual, expected)| *actual == Symbol::intern(expected))
}

fn is_facade_named(cx: &LateContext<'_>, span: Span) -> bool {
    cx.sess()
        .source_map()
        .span_to_snippet(span)
        .map(|snippet| is_facade_snippet(&snippet))
        .unwrap_or(false)
}

fn is_facade_snippet(snippet: &str) -> bool {
    snippet
        .trim_start()
        .trim_start_matches('&')
        .trim_start()
        .starts_with(FACADE_PROCESS_PREFIX)
}

fn is_exempt(cx: &LateContext<'_>, span: Span) -> bool {
    let normalized = normalize_slashes(&source_filename(cx, span));
    is_adapter_source(&normalized)
        || ALLOWLIST
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .any(|allowed| normalized.ends_with(allowed))
}

fn is_adapter_source(path: &str) -> bool {
    let normalized = normalize_slashes(path);
    ADAPTER_EXEMPT_PATHS
        .iter()
        .any(|adapter| normalized == *adapter || normalized.ends_with(&format!("/{adapter}")))
}

fn source_filename(cx: &LateContext<'_>, span: Span) -> String {
    match cx.sess().source_map().span_to_filename(span) {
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
    }
}

fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::{is_adapter_source, is_facade_snippet, ADAPTER_EXEMPT_PATHS};

    #[test]
    fn adapter_sources_are_exempt_on_relative_and_absolute_paths() {
        assert!(is_adapter_source("crates/zccache-ipc/src/platform.rs"));
        assert!(is_adapter_source(
            "/checkout/crates/zccache-daemon-core/src/platform.rs"
        ));
        assert!(is_adapter_source(
            r"C:\checkout\crates\zccache-cli-core\src\platform.rs"
        ));
    }

    #[test]
    fn facade_spelling_is_exempt_but_raw_std_process_is_not() {
        assert!(is_facade_snippet(
            "kernal_api::platform::process::PlatformChild"
        ));
        assert!(is_facade_snippet(
            "  &kernal_api::platform::process::ProcessOutput"
        ));
        assert!(!is_facade_snippet("std::process::Child"));
        assert!(!is_facade_snippet("Child"));
        assert!(!is_facade_snippet("kernal_api::platform::fs::File"));
    }

    #[test]
    fn similarly_named_paths_outside_the_platform_adapters_are_not_exempt() {
        assert!(!is_adapter_source(
            "crates/zccache-ipc/src/platform/test.rs"
        ));
        assert!(!is_adapter_source("crates/zccache-core/src/platform.rs"));
        assert!(!is_adapter_source("crates/zccache-ipc/src/platform.rs.bak"));
    }

    #[test]
    fn adapter_exemption_list_is_unique() {
        for (index, adapter) in ADAPTER_EXEMPT_PATHS.iter().enumerate() {
            assert!(
                ADAPTER_EXEMPT_PATHS[..index]
                    .iter()
                    .all(|previous| previous != adapter),
                "duplicate adapter exemption: {adapter}",
            );
        }
    }
}

#[cfg(test)]
mod ui_test_support {
    include!("../../ui_test_support.rs");
}

#[test]
fn ui() {
    ui_test_support::run(env!("CARGO_PKG_NAME"), env!("CARGO_MANIFEST_DIR"));
}

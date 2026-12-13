//! `ZCCACHE_SCOPE`: per-scope stores (#2267).
//!
//! With a scope id set, the store root becomes `<cache dir>/scopes/<id>`, the
//! daemon namespace defaults to the id, and the id is mixed into every
//! artifact key (see `zccache_hash::scope_salted_key`). Unset or blank keeps
//! today's layout and keys bit-for-bit.

use std::ffi::OsString;
use std::sync::OnceLock;

use super::namespace::sanitize_daemon_namespace;
use crate::NormalizedPath;

/// Environment variable naming the active scope.
pub const SCOPE_ENV: &str = "ZCCACHE_SCOPE";
/// Directory under the effective cache root that holds per-scope stores.
pub const SCOPES_DIR: &str = "scopes";

/// The active scope id, sanitized to one safe path component.
#[must_use]
pub fn scope() -> Option<String> {
    scope_from_env_value(crate::config::EnvKey::ZccacheScope.get_os())
}

/// Process-wide scope used for key salting, read once.
///
/// Keys must not change during a daemon's lifetime, so the first read wins.
#[must_use]
pub fn scope_key_salt() -> Option<&'static str> {
    static SCOPE: OnceLock<Option<String>> = OnceLock::new();
    SCOPE.get_or_init(scope).as_deref()
}

pub(super) fn scope_from_env_value(value: Option<OsString>) -> Option<String> {
    let value = value?;
    let id = sanitize_daemon_namespace(&value.to_string_lossy())?;
    // `.` and `..` are valid namespace characters but not a safe directory.
    if id.chars().all(|c| c == '.') {
        return Some(format!("_{id}"));
    }
    Some(id)
}

/// `<root>/scopes/<id>` when scoped, else `root` unchanged.
#[must_use]
pub fn scoped_cache_root(root: NormalizedPath, scope: Option<&str>) -> NormalizedPath {
    match scope {
        Some(id) => root.join(SCOPES_DIR).join(id),
        None => root,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_parsing_is_safe_and_optional() {
        assert_eq!(scope_from_env_value(None), None);
        assert_eq!(scope_from_env_value(Some("".into())), None);
        assert_eq!(scope_from_env_value(Some("  ".into())), None);
        assert_eq!(
            scope_from_env_value(Some("team-a".into())).as_deref(),
            Some("team-a")
        );
        assert_eq!(
            scope_from_env_value(Some("a/b".into())).as_deref(),
            Some("a_b")
        );
        assert_eq!(
            scope_from_env_value(Some("..".into())).as_deref(),
            Some("_..")
        );
    }

    #[test]
    fn scoped_root_appends_scopes_dir_only_when_scoped() {
        let root = NormalizedPath::from(std::path::Path::new("/c/v1"));
        assert_eq!(scoped_cache_root(root.clone(), None), root);
        assert_eq!(
            scoped_cache_root(root.clone(), Some("A")),
            root.join(SCOPES_DIR).join("A")
        );
    }
}

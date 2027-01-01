//! Include lookup through symlinked directories.

#[cfg(unix)]
use super::*;
#[cfg(unix)]
use tempfile::TempDir;

#[cfg(unix)]
#[test]
fn resolve_include_follows_a_symlink_before_its_parent() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("real/deep")).unwrap();
    std::os::unix::fs::symlink(root.join("real/deep"), root.join("link")).unwrap();
    std::fs::write(root.join("shared.h"), "// lexical decoy").unwrap();
    std::fs::write(root.join("real/shared.h"), "// header").unwrap();
    let directive = |kind| IncludeDirective {
        kind,
        path: "../shared.h".to_string(),
        line: 1,
    };
    let search = IncludeSearchPaths {
        user: vec![root.join("link").into()],
        ..Default::default()
    };
    let real = Some(normalize(&root.join("real/shared.h")));

    let quoted = resolve_include(&directive(IncludeKind::Quoted), &search, &root.join("link"));
    assert_eq!(quoted, real);
    let angled = resolve_include(&directive(IncludeKind::AngleBracket), &search, root);
    assert_eq!(angled, real);
}

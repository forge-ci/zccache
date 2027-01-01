use std::path::Path;

use super::clippy_conf_identity;
use crate::core::NormalizedPath;

/// `checkout/` with two workspace members, below one more parent directory.
struct Tree {
    tmp: tempfile::TempDir,
}

impl Tree {
    fn new() -> Self {
        let tree = Self {
            tmp: tempfile::tempdir().expect("tempdir"),
        };
        for dir in ["outer/checkout/a", "outer/checkout/b", "outer/conf"] {
            std::fs::create_dir_all(tree.path(dir).as_path()).expect("create dir");
        }
        tree
    }

    fn path(&self, relative: &str) -> NormalizedPath {
        NormalizedPath::new(self.tmp.path()).join(relative)
    }

    fn write(&self, relative: &str, body: &str) {
        std::fs::write(self.path(relative).as_path(), body).expect("write config");
    }

    fn remove(&self, relative: &str) {
        std::fs::remove_file(self.path(relative).as_path()).expect("remove config");
    }

    /// The identity for a workspace member, as cargo would run clippy.
    fn identity(&self, member: &str, extra: &[(&str, &str)]) -> String {
        let manifest = self.path("outer/checkout").join(member);
        let mut env = vec![(
            "CARGO_MANIFEST_DIR".to_string(),
            manifest.display().to_string(),
        )];
        env.extend(
            extra
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string())),
        );
        clippy_conf_identity(
            Path::new("/toolchain/bin/clippy-driver"),
            self.path("outer/checkout").as_path(),
            &env,
        )
        .expect("clippy-driver has an identity")
    }
}

#[test]
fn add_edit_and_delete_change_the_identity_wherever_clippy_looks() {
    for name in [".clippy.toml", "clippy.toml"] {
        for directory in ["outer/checkout/a", "outer/checkout", "outer"] {
            let tree = Tree::new();
            let file = format!("{directory}/{name}");
            let absent = tree.identity("a", &[]);
            tree.write(&file, "msrv = \"1.70\"\n");
            let added = tree.identity("a", &[]);
            assert_ne!(absent, added, "add {file}");
            tree.write(&file, "msrv = \"1.80\"\n");
            assert_ne!(added, tree.identity("a", &[]), "edit {file}");
            tree.remove(&file);
            assert_eq!(absent, tree.identity("a", &[]), "delete {file}");
        }
    }
}

#[test]
fn a_member_config_affects_only_that_member() {
    let tree = Tree::new();
    tree.write("outer/checkout/clippy.toml", "root\n");
    let (a, b) = (tree.identity("a", &[]), tree.identity("b", &[]));
    tree.write("outer/checkout/a/clippy.toml", "member\n");
    assert_ne!(a, tree.identity("a", &[]));
    assert_eq!(b, tree.identity("b", &[]));
}

#[test]
fn the_dotted_name_wins_and_both_names_are_keyed() {
    let tree = Tree::new();
    tree.write("outer/checkout/clippy.toml", "one\n");
    let plain = tree.identity("a", &[]);
    tree.write("outer/checkout/.clippy.toml", "two\n");
    let both = tree.identity("a", &[]);
    assert_ne!(plain, both);
    // Clippy warns about the ignored file, so its presence is output too.
    tree.remove("outer/checkout/clippy.toml");
    assert_ne!(both, tree.identity("a", &[]));
}

#[test]
fn clippy_conf_dir_redirects_absolute_and_relative_lookups() {
    let tree = Tree::new();
    let absolute = tree.path("outer/conf").display().to_string();
    for value in [absolute.as_str(), "../conf"] {
        let env = [("CLIPPY_CONF_DIR", value)];
        let absent = tree.identity("a", &env);
        tree.write("outer/conf/clippy.toml", "one\n");
        let added = tree.identity("a", &env);
        assert_ne!(absent, added, "add via {value}");
        tree.write("outer/conf/clippy.toml", "two\n");
        assert_ne!(added, tree.identity("a", &env), "edit via {value}");
        tree.remove("outer/conf/clippy.toml");
        assert_eq!(absent, tree.identity("a", &env), "delete via {value}");
    }
}

/// Clippy fails on these, so a verdict from a working lookup must not replay.
#[test]
fn an_unusable_clippy_conf_dir_is_not_the_same_as_no_config() {
    let tree = Tree::new();
    let none = tree.identity("a", &[]);
    for value in ["", "missing"] {
        assert_ne!(
            none,
            tree.identity("a", &[("CLIPPY_CONF_DIR", value)]),
            "{value:?}"
        );
    }
}

#[test]
fn sibling_checkouts_share_an_identity() {
    let (one, two) = (Tree::new(), Tree::new());
    for tree in [&one, &two] {
        tree.write("outer/checkout/clippy.toml", "same\n");
    }
    assert_eq!(one.identity("a", &[]), two.identity("a", &[]));
}

#[test]
fn only_clippy_driver_has_an_identity() {
    for compiler in ["rustc", "dylint-driver", "/usr/bin/gcc"] {
        assert_eq!(
            clippy_conf_identity(Path::new(compiler), Path::new("."), &[]),
            None,
            "{compiler}"
        );
    }
}

/// soldr's Dylint driver runs Clippy only for the exact value `1`.
#[test]
fn a_dylint_driver_has_an_identity_only_with_its_clippy_switch() {
    let tree = Tree::new();
    tree.write("outer/checkout/clippy.toml", "one\n");
    let manifest = tree.path("outer/checkout/a").display().to_string();
    let identity = |driver: &str, switch: Option<&str>| {
        let mut env = vec![("CARGO_MANIFEST_DIR".to_string(), manifest.clone())];
        env.extend(switch.map(|value| ("DYLINT_SOLDR_CLIPPY".to_string(), value.to_string())));
        clippy_conf_identity(
            Path::new(driver),
            tree.path("outer/checkout").as_path(),
            &env,
        )
    };
    for driver in ["/drivers/dylint-driver", "/drivers/dylint-driver.exe"] {
        assert_eq!(
            identity(driver, Some("1")),
            Some(tree.identity("a", &[])),
            "{driver}: same lookup as clippy-driver"
        );
        for off in [None, Some(""), Some("0")] {
            assert_eq!(identity(driver, off), None, "{driver} {off:?}");
        }
    }
    assert_eq!(identity("/toolchain/bin/rustc", Some("1")), None);
}

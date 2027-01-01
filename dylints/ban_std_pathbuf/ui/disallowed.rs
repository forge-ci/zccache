#![allow(dead_code, unused_variables)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

mod alias_mod {
    pub type MyPath = std::path::PathBuf;
}

struct ExplicitHolder {
    a: PathBuf,
    b: Vec<PathBuf>,
    c: Option<PathBuf>,
    d: HashMap<PathBuf, ()>,
    e: alias_mod::MyPath,
    f: <Path as ToOwned>::Owned,
}

fn explicit_sig(p: PathBuf, a: alias_mod::MyPath) -> <Path as ToOwned>::Owned {
    let _ = (p, a);
    PathBuf::from("sig")
}

fn inferred_producers(p: &Path, entry: &std::fs::DirEntry) {
    let _to_buf = p.to_path_buf();
    let _joined = p.join("child");
    let _ext = p.with_extension("o");
    let _name = p.with_file_name("other.o");
    let _owned = p.to_owned();
    let _cwd = std::env::current_dir();
    let _exe = std::env::current_exe();
    let _tmp = std::env::temp_dir();
    let _canon = std::fs::canonicalize(p);
    let _link = std::fs::read_link(p);
    let _entry_path = entry.path();
    let _into_buf: Option<_> = Some(p.to_path_buf());
}

fn closure_and_if_let(opt: Option<alias_mod::MyPath>) {
    if let Some(inner) = opt {
        let _ = inner;
    }
    let _ = std::env::current_dir().map(|dir| dir);
}

fn field_access(holder: &ExplicitHolder) -> bool {
    holder.a.as_os_str().is_empty() || holder.c.is_some()
}

fn main() {
    let _path: PathBuf = PathBuf::from("src/foo.c");
}

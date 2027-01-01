#![allow(dead_code, unused_variables)]

use std::path::Path;

fn path_ref_operations(p: &Path) {
    let _p = Path::new("src/foo.c");
    let _ext = p.extension();
    let _name = p.file_name();
    let _parent = p.parent();
    let _exists = p.exists();
    let _dir = std::fs::read_dir(p);
}

fn main() {
    path_ref_operations(Path::new("a/b"));
}

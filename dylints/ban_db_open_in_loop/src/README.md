# ban_db_open_in_loop/src

`lib.rs` is the lint: handle-type ownership walk (stopping at `Arc` / `Rc`), the `f` / `f_in` convention,
the crate-local helper fixed point, and the loop / iterator-closure context.
`allowlist.txt` lists intentional per-iteration opens, one reasoned source path each.

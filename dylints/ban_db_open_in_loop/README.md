# ban_db_open_in_loop

Dylint library (#2443, ported from forge-ci/soldr#5148): a database handle is
opened once per owner and reused, never once per loop iteration.

Opening `fjall::Database` replays its journals and takes the store's lock file;
opening a `rusqlite::Connection` re-reads the schema and re-applies pragmas.
Inside a `loop` / `for` / `while` body, or a closure passed to an `Iterator` or
rayon adaptor, the lint rejects:

- a call whose return value (with `Result` / `Option` peeled) owns one of those
  handles, through fields or generic arguments, while none of its inputs does.
  `FjallMetadataStore::open*` matches through its `db` field; `Option::take`
  and newtype constructors do not;
- a free function `f` whose module defines an `f_in` taking a handle;
- a function of the crate being checked that reaches either shape, directly or
  through other local helpers. Methods borrowing `self` (`&self` or
  `&mut self`) are owners that open lazily and are exempt.

`Arc` / `Rc` clones are reuse of an opened handle, so a getter such as
`SharedState::kv_store()` or `current_durable_kv()` is not an open.
Intentional per-iteration opens are listed with a reason in
`src/allowlist.txt`.

The artifact `KvStore` is deliberately not a handle type: its open is a
`create_dir_all` with no lock or database. Test sources are out of scope.

- `src/` holds the lint.
- `ui/` holds the UI fixtures run by `cargo test`.

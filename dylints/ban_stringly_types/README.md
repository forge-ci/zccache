# ban_stringly_types

Denies strings where a Rust type exists (#2561, `RUST-044` in
forge-ci/ci.yml). One library, three lints:

- `ban_stringly_closed_set_struct_field`: a struct field whose name is, or ends
  in, `mode`, `kind`, `state`, `status`, `outcome`, `format`, `backend`, `tier`,
  `verdict` or `triple` must not be a string (`String`, `&str`, `Cow<str>`,
  `Box<str>`, or an `Option` of one). Use an enum with serde spellings.
- `ban_raw_target_triple_string_ops`: no triple fragments in `contains`,
  `starts_with`, `ends_with`, `==` or `match`. `crates/zccache-core/src/host.rs`
  owns triple parsing.
- `ban_raw_std_env_consts_cmp`: no string comparison against
  `std::env::consts::{OS, ARCH, FAMILY}`. Use `zccache_core::host`.

Scope is `crates/*/src`, without tests. Fields that must stay strings (wire
fields, PyO3 attributes, raw compiler flags, open sets) have a row with a reason
in `src/field_edges.txt`; a unit test fails on stale or duplicate rows. Enum
variants with named fields and function parameters are not checked.

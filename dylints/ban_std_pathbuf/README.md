# ban_std_pathbuf

This lint bans `std::path::PathBuf` in workspace code and directs developers to
`zccache_core::path::NormalizedPath` instead. It checks types, not spellings:
aliases, associated types, containers, inferred bindings, fields and calls that
return a `PathBuf` (`Path::join`, `.to_path_buf()`, `DirEntry::path()`,
`std::env::current_exe()`, ...) are all findings.

`src/allowlist.txt` holds one file, `crates/zccache-core/src/path.rs`, and
`ci/check_dylint_wiring.py` rejects any growth. Do not silence the lint with
`#[allow]`; that file already provides the conversions:

- `NormalizedPath::from_call*` adopts the result of a foreign API that returns
  raw paths.
- `with_exact_join` joins without respelling, for paths a compiler or the
  filesystem interprets (`link/../x` is not `x`).
- `NormalizedPath::naming_same_file` normalizes without changing which file is
  named.

The lint runs on library and binary targets. Test, bench and example targets
are not linted.

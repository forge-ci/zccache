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

- `NormalizedPath::from_user_path` adopts a path a user typed. Clap arguments of
  type `NormalizedPath` need it as their `value_parser`.

## Tests, benches and examples are exempt on purpose

This is a maintainer decision, not a gap to close. The ban protects cache keys
and lookups in shipped code. Some tests need raw paths such as `link/../x.h`
through a symlink; `NormalizedPath` would clean them up before the code under
test saw them, which hides the bug.

The exemption comes from how the lint is run: `ci/lint.py` passes
`--lib --bins`, so test, bench and example targets and `#[cfg(test)]` modules
are never compiled for it. `should_skip` in `src/lib.rs` has no test rule; it
skips only the allowlisted file and code expanded from another crate's macros.

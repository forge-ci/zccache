# ban_std_process_outside_adapters — sources

- `lib.rs` — late-pass visitor that fires on any path resolving into
  `std::process::Command`, `std::process::Child` or `std::process::ExitStatus`
  (module-qualified calls, `use …` items, types, UFCS calls and function
  items — matching is by resolved definition, not spelling).
- `allowlist.txt` — newline-separated tail-suffix matches for source files that
  pre-date the lint. Remove entries as each file moves onto the kernal-api
  process capabilities.

See the parent directory's `README.md` for the user-facing rationale.

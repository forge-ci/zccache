# Issue 1902 completion audit

Source audited: `96e3b3a55fed7a1d15b31ee08d325737569f4a45`.
This records the required parser-field and parallel-context sweeps. It does
not claim that newly identified findings have been fixed.

## Existing children

All twelve original native subissues are closed. Their focused PRs are merged:

| Issue | Merged PR | Contract |
|---|---|---|
| #1897 | #1919 | Content verification catches preserved-mtime edits |
| #1898 | #1913 | Cache restore query parameters are encoded |
| #1899 | #1916 | GNU/MSVC undefines reach context and artifact keys |
| #1900 | #1914 | Admitted linked Rust products key linker identity/arguments |
| #1901 | #1923 | Multi-source contexts carry single-source environment salts |
| #1903 | #1920 | Ownership-record failure prevents serving |
| #1904 | #1924 | Ownership/identity records are endpoint scoped |
| #1905 | #1917 | Failed bind cannot remove another daemon's record |
| #1906 | #1915 | Failed watch registration rolls back both directory sets |
| #1907 | #1921 | Reaping closes journal handles |
| #1908 | #1922 | Fingerprint verification releases the watch-map shard |
| #1909 | #1918 | Probe bypass uses the caller's captured working directory |

Key-level regressions are present, beyond parser-only coverage:
`context_key_includes_undefines`, `artifact_key_includes_undefines`,
`a_cargo_linked_binary_key_differs_by_link_argument_and_linker`, and
`multi_shared_base_context_salts_cpath`/`_gcc_message_locale`/
`_msvc_show_includes`. The multi-source suite also checks salt equivalence
and a real changed-CPATH miss. Historical RED/GREEN execution evidence is
owned by the corresponding focused PRs, not manufactured by this audit.

## ParsedArgs: all ten fields

`CompileContext::from_parsed_args` exhaustively destructures the struct, so
adding a field cannot silently omit it from this accounting.

| Field | Owner or explicit exclusion |
|---|---|
| `source_file` | Context source identity |
| `include_search` | Ordered include search lists in the context key |
| `defines` | Sorted defines in the context key |
| `undefines` | Sorted undefines, independently tagged in the key (#1916) |
| `flags` | Context flags and native-CPU salting |
| `force_includes` | Context identity and tracked input content |
| `unknown_flags` | Conservative context-key material |
| `compiler` | Replaced by the independently resolved `compiler_hash` |
| `output_file` | Delivery destination; output planning owns the path |
| `dep_flags` | Dependency policy and depfile/output planning; the single and multi builders apply the same policy before key computation |

## RustcParsedArgs: all 28 fields

The Rust builder still reads selected fields rather than exhaustively
matching them. This audit identifies omissions instead of adding a false
exclusion allowlist.

| Field | Owner or finding |
|---|---|
| `source_file` | Rust context source identity and tracked input content |
| `crate_name` | Rust context key and output derivation |
| `crate_types` | Rust context key and linked-product classification |
| `edition` | Rust context key |
| `emit_types` | Rust context key and output planning |
| `explicit_emit_paths` | Requested output destinations in daemon `rustc.rs` |
| `cfgs` | Rust context key |
| `check_cfgs` | Rust context key |
| `codegen_flags` | Ordered Rust context key material |
| `target` | Rust context key and environment-key classification |
| `cap_lints` | Rust context key |
| `externs` | Named explicit extern identity and content hashing |
| `lint_flags` | Rust context key |
| `unknown_flags` | Conservative Rust context key material |
| `out_dir` | Requested output layout; daemon output planning |
| `extra_filename` | Rust context key and output names |
| `cargo_metadata` | Rust context key and artifact disambiguation |
| `incremental_dir` | Compiler-owned incremental working state; excluded from object identity, rather than delivered as a cache artifact |
| `linker` | Linked-product linker identity in `rustc/link_key.rs`; omitted for rlib/rmeta products that do not invoke it |
| `linker_args` | Ordered linked-product key material in `rustc/link_key.rs` (#1914) |
| `error_format` | Unaccounted diagnostic replay contract: #1929 |
| `json_format` | Unaccounted diagnostic replay contract: #1929 |
| `color` | Unaccounted diagnostic replay contract: #1929 |
| `diagnostic_width` | Unaccounted diagnostic replay contract: #1929 |
| `search_paths` | Implicit library input accounting needs executable proof: #1930 |
| `remap_path_prefixes` | Rust context key and worktree-remap policy |
| `sysroot` | Custom standard-library identity needs executable proof: #1930 |
| `output_file` | Requested output destination; daemon output planning |

#1929 is supported by the parser/context/replay source trace: these four
flags are consumed, omitted from the context, and cached stderr is replayed
verbatim. No executed warning-format reproducer is claimed here.
#1930 records the unresolved safety argument for implicit library inputs;
its real compiler probes must determine the correctness gap before choosing
a fix. Both issues require focused RED/GREEN evidence and merged PRs.

## Parallel context builders

- Single-source C/C++: `daemon/server/rustc.rs::build_cc_compile_context`
  applies `cc_env_key_flags` and `msvc_show_includes_key_flags`, then sorts.
  The pipeline applies `dependency_mode.apply_to_cc_context` before keying.
- Multi-source C/C++: `handle_compile_multi_context.rs::build_multi_base_context`
  applies the same salts and dependency policy, then supplies each unit's
  source. `multi_shared_base_context_matches_single_source_salts` guards it.
- Staged multi-source: `handle_compile_multi_staged.rs` consumes each
  `UnitCacheResult::Miss` context and key. It does not reconstruct an
  independently salted context.
- Sync and async Rust paths both call `linked_product` and
  `add_link_key_material` before constructing `RustcCompileContext`. They
  share the environment classification through the context builder.

## Validation still required before parent closure

The new documentation PR must pass the repository's complete, isolated,
commit-bound local gate and be pushed and merged. Its exact resulting gate
attestation and PR link will be recorded in the parent close comment. The
existing child fixes and this source audit are not substitutes for that gate.

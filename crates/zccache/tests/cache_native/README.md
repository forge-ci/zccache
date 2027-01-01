# Native-compiler cache — `cache_native` integration tests

This directory covers PCH, DLL, link and response-file caching, the ninja/meson rebuild routes, the clang-cl / MSVC / Arduino classification surface, and generic exec.

These modules share the integration test process (#2524). Use explicit cache roots or hold `crate::cache_env_lock()` across cache environment changes and restoration.

## Adding a test

1. Drop the file in this directory.
2. Register it in `../integration/main.rs` with `#[path = "../cache_native/<file_stem>.rs"]` and `mod <file_stem>;`.
3. Keep any `#![cfg(...)]` gate or `#![allow(...)]` block as an inner attribute
   at the top of your file — it applies to your module alone.

Its test ID is `cache_native::<file_stem>::<test_name>`. Run one with:

```
soldr cargo nextest run -p zccache --features zccache-bin,daemon-bin,test-support --test integration -E 'test(/^<file_stem>::/)'
```

## Modules

- `compiler_arduino_ino`
- `compiler_clang_cl_classification`
- `compiler_response_file_expansion_test`
- `compiler_response_file_integration_test`
- `compiler_response_file_parser_test`
- `daemon_burst_link_test`
- `daemon_dll_cache_test`
- `daemon_generic_exec_advanced_test`
- `daemon_generic_exec_test`
- `daemon_link_cache_test`
- `daemon_msvc_cl_cache_test`
- `daemon_ninja_rebuild_direct_test`
- `daemon_ninja_rebuild_meson_test`
- `daemon_pch_cache_basic_test`
- `daemon_pch_cache_invalidation_test`
- `daemon_pch_gcc_implicit_test`
- `daemon_response_file_cache`
- `link_bundle_integration_test`

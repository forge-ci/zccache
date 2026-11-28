# Debug-symbol sidecars in release assets

Contract: forge-ci/ci.yml REL-009 (issue forge-ci/zccache#2266). Every shipped
release binary has a symbols sidecar, so a panic backtrace or crash dump from
a released build can be symbolized.

## Build

- `[profile.release]` keeps `debug = "line-tables-only"` and never strips at
  build time (`strip` is unset).
- Linux (gnu and musl): `.github/actions/build-target` sets
  `CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=off`, so the linked binary holds all
  of its DWARF, including std and `cc`-built C dependencies that rustc's
  `"packed"` mode never splits. `ci/release_symbols.py split` then runs
  `objcopy --only-keep-debug`, `strip --strip-debug` and
  `objcopy --add-gnu-debuglink` with the strip/objcopy pair that matches the
  target architecture. This replaces the `.dwp` sidecars and the "Repair
  missing Linux debug sidecars" rebuild that cache hits used to need.
- macOS: Cargo.toml's `split-debuginfo = "packed"` produces `<bin>.dSYM/`
  (or `dsymutil` creates it from the linked binary).
- Windows MSVC: the linker writes `<bin>.pdb` (`zccache-fp` becomes
  `zccache_fp.pdb`). MSVC accepts only `"packed"` on stable, which is why the
  profile value stays `"packed"` and Linux overrides it.

## Release assets

`ci/release_symbols.py package` writes one
`<name>-v<version>-<triple>-symbols.tar.zst` per binary (`zccache`,
`zccache-fp`) and target. Auto-Release uploads them beside the binary
archives, so `SHA256SUMS` lists them. A missing sidecar fails the build;
`aarch64-pc-windows-msvc` keeps its existing `require_debug_sidecars: false`
opt-out.

The older `zccache-v<version>-<triple>-debug.{tar.gz,zip}` archive still
ships, because `zccache symbols install` downloads it. On Linux it now holds
`.debug` files instead of `.dwp`.

`manifest.json` lists only the binary archives; it never references symbols.

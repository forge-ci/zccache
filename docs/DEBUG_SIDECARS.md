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
archives, so `SHA256SUMS` lists them. A missing sidecar fails the build on
every release target, `aarch64-pc-windows-msvc` included (only `build.yml`'s
PR leg for it stays warn-only).

These replace the older per-target
`zccache-v<version>-<triple>-debug.{tar.gz,zip}` archive, which is no longer
produced. `zccache symbols install` fetches the per-binary `-symbols.tar.zst`
assets and falls back to the legacy `-debug` archive when a release (one from
before REL-009) has none; it accepts Linux `.debug` and legacy `.dwp` files.

## Never inside a package

`ci/release_symbols.py check-dist` fails when a wheel, sdist, crate source
directory, or other distribution contains a `.pdb`/`.dwp`/`.debug`/`.dSYM`
entry. Auto-Release runs it on every wheel, the sdist, and the published
crate's sources (`crates/zccache` and the `crates/*/src` it amalgamates).

`manifest.json` lists only the binary archives; it never references symbols.

# UI tests

`*.rs` here are minimal programs that exercise specific lint behavior. For
each, `dylint_testing::ui_test` compiles the file and asserts the resulting
diagnostics match the adjacent `*.stderr` snapshot.

- `disallowed.rs` — a `std::process::Command` construction and a
  `std::process::ExitStatus` type reference. Both must trigger the lint: raw
  `std::process` skips the kernal-api capability that owns containment,
  bounded capture and exit classification.

`disallowed.rs` has no committed `disallowed.stderr` snapshot yet: the local
dylint_driver 6.2.0 build script cannot resolve the pinned toolchain here
(`Could not parse toolchain: nightly-2026-08-15`), so the blessed UI run could
not produce one. Generate it with `RUSTC_BLESS=1 cargo test` in this crate on a
host where the driver build script works, then add the "Test Dylint Library"
step for this crate back to `.github/workflows/ci.yml`.

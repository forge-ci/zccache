# Local Perf Harness Docker Images

Three Docker images that run the authoritative Linux performance scenarios on
the host machine without using hosted runners. Orchestrated by
[`../perf_local.py`](../perf_local.py).

## Why three images instead of one big multi-stage build

A single multi-stage `Dockerfile` would re-COPY the entire source tree on every
iteration, busting Docker's layer cache the moment a single `.rs` file changed.
That would make every iteration pay a full cold build, defeating the point.

By splitting into a **builder pair** (one per Rust project) plus a separate
**runner** image, sources are mounted as volumes — the cargo target/ dir lives
in a host-side volume, so `cargo build` uses incremental compilation across
runs. First run is full (5-8 min), subsequent runs are seconds when only a few
crates changed.

## The three images

| Image tag                          | Built from                  | Role                                                                                                |
|------------------------------------|-----------------------------|-----------------------------------------------------------------------------------------------------|
| `zccache-perf-soldr-builder-managed-v2`       | `soldr-builder.Dockerfile`  | rust:alpine + musl-dev. Volume-mount soldr source at `/src`, persistent `/target`, drop static `soldr` binary at `/out/soldr`. |
| `zccache-perf-zccache-builder-managed-v2`     | `zccache-builder.Dockerfile`| rust:bookworm development image used by the local test, lint, and shell subcommands. |
| `zccache-perf-runner`              | `runner.Dockerfile`         | Runs scenarios with soldr embedding this checkout's committed zccache HEAD. |

## Volume conventions

Build target, Cargo home, and rustup state use named Docker volumes. Each
invocation creates a separate source checkout and Soldr binary, and each
performance campaign retains its own results:

```
.perf-local/
├── work-runs/<run-id>/
│   ├── soldr-src/              # run-specific shallow Soldr checkout
│   └── binaries/soldr/soldr    # run-specific binary
└── results/runs/<run-id>/<fixture>/<scenario>/
```

The named Cargo-home and target volumes retain build state across invocations.
Existing worktrees, results, images, BuildKit records and volumes are not
removed automatically. If the volumes exceed the configured budget, the
harness stops with a diagnostic so storage can be managed explicitly.
Everything under `.perf-local/` is `.gitignore`d.

## Image rebuild policy

The orchestrator checks `docker images -q <tag>` and reuses an existing image
with that tag. To force a
rebuild (e.g. after pinning a new toolchain), pass `--rebuild-images` to
`perf_local.py`.

Source changes do NOT trigger image rebuilds — they trigger a cargo recompile
inside the running container, which reuses the persistent `target/` volume.

For a cross-repository change that is not merged into soldr `main` yet, pass
`--soldr-ref <branch-or-commit>`. The harness makes a new shallow soldr clone at that ref and pins the clone's
vendored zccache back to the current
zccache checkout, so the measured binary always contains the exact pair under
test.

The scenario container defaults to `--jobs 2`. This avoids exhausting the
typical 8 GiB Docker Desktop VM during the medium fixture's cold build while
keeping the same concurrency for both sides of every comparison. Increase it
explicitly on larger Docker VMs.

## Compiler-complete campaign images

`standalone-perf.Dockerfile` pins the native and Emscripten compilers, soldr,
and Rust version used by local baseline campaigns. Its build executes `soldr
toolchain prepare` with `SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS=600`, verifies the
prepared compiler, and stores the complete soldr home under `/opt/soldr-seed`.

`embedded-perf.Dockerfile` derives from that image. At runtime its entrypoint
requires the prepared-layer sentinel, seeds a named soldr-home volume, mounts
the exact soldr binary built by `perf_local.py`, and runs the mixed-language
lifecycle scenario with Docker networking disabled. Runtime preparation is
intentionally absent: an incomplete image fails rather than downloading a
toolchain during a measured sample.

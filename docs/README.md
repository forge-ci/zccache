# Documentation

Project design documentation.

- **ARCHITECTURE.md** — System design and component diagrams
- **DESIGN_DECISIONS.md** — ADR-style decision records
- **ROADMAP.md** — Implementation phases and milestones
- **bosn-cache-restore.md** — Why Bosn lane cache restores are slow (CPU weight, not I/O)

## Checking an attested pull request

Run `./push` on a clean, committed branch. It chooses between the client and
the Forge service using recent successful timings. Use `./push --local`
to select the client explicitly. Both paths use `soldr lint`. The gate
covers Rust formatting, Clippy and Dylint for the configured targets, and
Python lint. An unchanged commit can reuse its verified receipts.

To see which checks the commit actually carries, run

```sh
git log -1 --format='%(trailers:key=Ci-Attestation,valueonly)' | jq -r .gate | sort
```

Compare the list with [the required gates](../ci-attestations.yml). Check
for all three Python entries, `python/all/ruff-format`, `python/all/ruff-check`
and `python/all/pyrighter`. A trailer listing alone cannot establish trust.

In GitHub Actions, open **CI mode → Local gate attestation** on the run for
the pushed SHA. Read the three decisions in order.

1. **GATE-003** reports which PR receipts verified.
2. **GATE-008** checks whether CI may trust them. A fork or an edit to a
   protected workflow or gate can require remote validation even when all
   receipts are present.
3. **GATE-010** reports whether the remote lint job will run.

On an ordinary verified PR, expect CI mode and CI summary to complete
without remote lint or compilation. The merge queue verifies its tree
independently and runs the Linux unit and Python CI tests. If the queued
tree changes, inspect that run's trust decision too. An unverified change
takes the full path. Main retains broader build and test coverage.

For cache investigations, record the runner name, the isolated test cache
directory and the compile counts in **Linux / x86 / Test**. Forge keeps
PR changes private. Compare successful queue or main runs on the same node
before diagnosing a lost snapshot. A fully fresh Cargo target can produce
zero compiler requests, which gives no compiler hit-rate measurement.

### Measuring PR admission

For a newly opened PR, measure from GitHub's `createdAt` to the merge
queue entry's `enqueuedAt`. Enable auto-merge as soon as the attested
head is ready. Record the head SHA so that a later push or the
`pull_request.closed` run cannot change which result you measure.

Use the [CI workflow](../.github/workflows/ci.yml) run for that SHA to
separate scheduling delays from execution time. For an ordinary verified
PR, look at these intervals in order.

| Interval | What it measures |
| --- | --- |
| PR creation to CI mode start | Event delivery and runner assignment |
| CI mode start to finish | Fetching the two revisions and verifier, checking receipts and planning jobs |
| CI mode finish to CI summary start | Scheduling the required summary |
| CI summary start to queue admission | Completing the required check and entering the queue |

Public same-repository PRs fetch the verifier concurrently with a shallow
checkout. If the exact event base is outside the head's ancestry in that
checkout, CI retrieves both histories to find their common ancestor.
Forks and private repositories use the full-history checkout. A protected
workflow change exercises the fallback path and should be timed separately.

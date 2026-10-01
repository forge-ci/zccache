# CI modes

Zccache adopts the shared [fleet contract](https://github.com/zackees/soldr/issues/3345)
and [external-author policy](https://github.com/zackees/setup-soldr/issues/523).
The implementation is fetched from the immutable Soldr revision declared in
`ci/fleet-shared.json`; this repository does not copy the selector, summary,
coverage gate, or release-proof validator.

`ci.yml` is the sole ordinary PR/main validation front door. Its selector
resolves the PR head, push commit, or explicit dispatch candidate. Label addition,
removal, and synchronization rerun selection. The literal labels have these tiers:

| Mode | Declared work |
|---|---|
| `minimal` | Formatting/CI contract tests, workspace Clippy, feature and wire stability |
| `test` / `ci-test` | Minimal plus integration tests and both Python test jobs |
| `full` / `ci-full` | Both earlier tiers plus every platform, filesystem, action, stress, Dylint, docs, coverage, and deterministic performance-guard cell |

Current effective `write`, `maintain`, or `admin` permission permits fractional
PR validation. Every other author, including bots and prior contributors, gets
full validation. Lookup failure also chooses full. Fork origin and association
strings do not establish trust. Summary refreshes permission before accepting
its result, so a collaborator whose permission was removed cannot reuse a stale
minimal selection. Untrusted code uses `pull_request` and read-only tokens;
test workflows do not receive publication secrets or inherited secrets.
Durable Actions-cache saves remain restricted to trusted main pushes; local
Bosn/Act cache behavior remains subject to the separate local resource policy.

`ci/fleet-tiers.json` declares tiers. `ci/fleet-full.json` declares the full
manifest, including native GNU and musl execution on Linux x64/ARM64, Intel and
ARM64 macOS, and MSVC Windows x64/ARM64. Hosted macOS is full-only.
`ci/fleet-workflow-contracts.json` declares required jobs inside each reusable
workflow. Their `Required reusable cells` checks fail for missing, skipped,
cancelled, neutral, or unsuccessful required jobs. The outer `Full coverage`
and always-running `CI summary` checks bind those results to one candidate.
The old matrices remain present; the Intel macOS and musl-native test gaps now
have explicit execution jobs rather than cross-check-only claims.

`ci/fleet-workflow-inventory.json` records all 27 workflows at the migration
baseline. Existing test workflows are now reusable; their independent schedules
and manual diagnostics remain available. Cache pre-prune remains infrastructure.
Scheduled benchmark publication and manual benchmark investigations remain
outside untrusted full tests. Branch protection migration must preserve existing
required checks and add `CI summary` only after its default-branch context exists.
The historical cache-cleanup `workflow_run: Integration` hook no longer matches
the consolidated CI run name. Daily/manual cleanup and the main pre-prune barrier
remain; replacing that hook requires coordinated infrastructure and cost review.

## Release candidates

Run `ci.yml` from `main` with a full 40-character `candidate_sha`. This dispatch
never tags or publishes and has the title `CI full <candidate_sha>`. All source
checkouts use that candidate, even when `main` has advanced. A release attempt
then supplies the same `candidate_sha` and successful `full_ci_run_id` to
`release-auto.yml`. The shared gate requires a completed successful explicit
main-branch full run in this repository, the matching candidate title, and
successful `CI mode` and `Full coverage` checks; it also verifies the candidate
is merged into main. Every publication destination depends on this gate. Newly built wheel bytes
are also smoke-tested on every native wheel platform, including Intel macOS,
before GitHub tag/release creation. Missing or unsuccessful native wheel tests
block publication. Existing-complete PyPI versions retain destination resume.

The existing `tag`, `dry-run`, registry completeness checks, wheel validation,
and destination retry behavior remain. `dry-run` defaults to true. Existing
tags may not redirect checkout or name a different candidate. Ordinary version
changes and tag pushes no longer dispatch publication. The normalized issue
control-record worker is coordinated separately; do not bypass it by manually
tagging or publishing, or claim partial publication is a complete release.

## Local Actions preflight

The shared Bosn interface is the intended front door:

```sh
bosn act plan --event pull_request --mode full --sha <40-hex>
bosn act run --event pull_request --mode test --sha <40-hex>
bosn act run --event pull_request --mode full --sha <40-hex>
bosn act run --event push --mode minimal --sha <40-hex>
bosn act run --event release --mode full --sha <40-hex>
bosn act report <run-id>
```

The versioned Bosn adapter pin and actual Linux execution evidence are pending
the coordinated Bosn producer interface; these commands are not yet validated
for this checkout. A local Linux pass cannot prove Windows, macOS, or missing
native cells. Real same-SHA unlabeled/labeled/unlabeled PR runs, external-author
full runs, exact-SHA full dispatch, and independent PR/main whole-event cost
measurements remain rollout acceptance requirements. No numeric compute saving
is claimed from counting jobs or parsing YAML.

Use the pinned shared `ci_cost_report.py` with `--repo zackees/zccache`, separate
PR and push samples, and explicit anchor run IDs for same-SHA label waves. A
full-equivalent dispatch control must use `--baseline-event workflow_dispatch`
with its candidate SHA and anchor; `--post-event push` or `pull_request` selects
the routine wave. Include failed/cancelled attempts, reruns, and every causally
triggered workflow. Old chained cache-cleanup runs lack the collector's causal
receipt; report that attribution gap instead of silently excluding their cost.

Run repository wiring conformance with a checkout of the pinned shared revision:

```sh
FLEET_SHARED_ROOT=/path/to/soldr uv run --no-project --with pytest --with pyyaml pytest -q ci/tests/test_fleet_ci.py
uv run --no-project --with pyyaml python ci/check_cache_footprint.py
```

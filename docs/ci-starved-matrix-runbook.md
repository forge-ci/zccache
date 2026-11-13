# Recovering a starved CI matrix

Check main's cache chain before rerunning dependent matrices. Queue starvation
does not establish a source defect, and a cancellation conclusion does not
identify who requested it. Keep informative jobs running while investigating.

## Barrier diagnoses

The read-only waiter calls `ci/cache_pre_prune_wait.py` with exact-SHA API JSON.
Every poll prints a `PRE_PRUNE_*` reason including run IDs and observed states.
The classification can be replayed with
`uv run --no-project python ci/cache_pre_prune_wait.py < snapshot.json`;
the input keys are `expected_sha`, `pre_prune_runs` and `upstream_runs` (arrays
of GitHub workflow-run objects, excluding the caller from the upstream array).

| State | Decision | Operator response |
|---|---|---|
| `pre_prune_success` | Allow writes after rechecking main HEAD | Proceed |
| `pre_prune_running` | Wait; queued/in-progress producer is still viable | Wait for that run and inspect its older-writer barrier |
| `pre_prune_failure`, `pre_prune_cancelled`, `pre_prune_skipped`, other terminal conclusion | Refuse immediately | Inspect and recover pre-prune first |
| `upstream_running` | Pre-prune absent, main-push chain active; wait | Wait for the listed run IDs; avoid matrix rerun fan-out |
| `upstream_completed_without_pre_prune`, `upstream_failure`, `upstream_cancelled`, `upstream_skipped`, `upstream_timed_out` | Observed chain settled without pre-prune; refuse immediately | Recover the missing exact-SHA producer before retrying writers |
| `no_run` | No exact-SHA push run visible; wait | Check dispatch, branch and SHA; API visibility may lag |

Refusal emits a typed warning and exports `ZCCACHE_CACHE_WRITES=false`.
Tests continue restore-only, preserving the existing anti-cascade policy.
Only pre-prune's own failed forecast stays red. Other-SHA, non-main and non-push
runs cannot release writers; a newer active attempt supersedes an older
failure. An absent run alone never proves that dispatch is impossible.
No wait is lengthened: the existing ceiling remains 1,420 checks at 15 seconds
(355 minutes), inside the reusable job's 360-minute limit. The incident's
roughly ten-minute wait described an older implementation.

## Serial recovery

1. Record the current main SHA, then inspect **Cache Cleanup** and **Cache
   Pre-prune** before touching any matrix:

   ```bash
   gh api repos/forge-ci/zccache/branches/main --jq .commit.sha
   gh run list --repo forge-ci/zccache --workflow cache-cleanup.yml --branch main --limit 5
   gh run list --repo forge-ci/zccache --workflow cache-pre-prune.yml --branch main --limit 5
   gh run view <cleanup-id> --repo forge-ci/zccache --json jobs
   gh run view <pre-prune-id> --repo forge-ci/zccache --json jobs
   ```

   A Cleanup run may itself wait for same-SHA producers. If pre-prune is active,
   wait for it and any older-SHA writers it names; do not wait for Cleanup ahead
   of a healthy pre-prune when Cleanup depends on this cycle finishing. If a
   completed failed forecast needs old generations retired, inspect Cleanup's
   diagnostics, recover Cleanup first, then retry pre-prune. Never cancel active
   producers merely to shorten a queue, and never enable writes by hand.

2. Recover failed cache maintenance **one run at a time**, in that order when
   Cleanup is needed. Inspect each result before issuing the next command:

   ```bash
   gh run rerun <failed-cleanup-id> --repo forge-ci/zccache --failed
   gh run watch <failed-cleanup-id> --repo forge-ci/zccache --exit-status
   gh run rerun <failed-pre-prune-id> --repo forge-ci/zccache --failed
   gh run watch <failed-pre-prune-id> --repo forge-ci/zccache --exit-status
   ```

   If the run is missing or entirely skipped, `--failed` cannot create runnable
   jobs: inspect the workflow trigger/filter and repair the main-push dispatch.
   The current pre-prune is push-only. Do not repeatedly rerun a skipped chain
   or dispatch a workflow that has no manual trigger. If main advanced, recover
   the **current** main cycle; stale main writers must stay restore-only.

3. After the cache chain settles and runners are available, rerun failed
   matrices serially: **CI**, **Linux**, **Windows**, **Python Tests**,
   **Integration**, **Wrapper end-to-end**, **Perf Guard**, **Filesystem Matrix**,
   then any remaining required checks. Use the relevant failed run ID, never
   all runs on a SHA at once:

   ```bash
   gh run rerun <matrix-run-id> --repo forge-ci/zccache --failed
   gh run watch <matrix-run-id> --repo forge-ci/zccache --exit-status
   ```

   Inspect queue-observer messages before rerunning macOS consumers. A queued
   producer or an unavailable runner pool calls for waiting, not another
   cancellation/retry wave. Each `gh run watch` has its own stop condition;
   operators can interrupt observation without cancelling the workflow.

`pr_merge_watch` belongs to clud, outside this repository. Its owner should
consider preserving informative in-flight jobs on starvation-class exits
(queue bounds and pre-prune timeouts), rather than cancelling the entire SHA.
Do not run multiple cancel-on-failure watchers during manual recovery.

## Incident 2026-10-05

Rechecked on 2026-11-12 with `gh run view <id> --repo <repo> --attempt 1
--json jobs`. These original-attempt job records remain retrievable; the
default view often shows successful later attempts and hides the incident.

| Scope | Retrieved original-attempt evidence | Cancelling actor |
|---|---|---|
| PR #1922 | [macOS 37363434885](https://github.com/forge-ci/zccache/actions/runs/37363434885/attempts/1): `Observe macOS runner queue` / `Bound macOS queue starvation` failed; barrier cancelled; `macos` skipped | Queue observer failure confirmed; barrier canceller unknown |
| PR #1923 | [Linux 37370626688](https://github.com/forge-ci/zccache/actions/runs/37370626688/attempts/1): `x86 / Check` and musl-arm check cancelled, x86 test succeeded | Unknown |
| PR #1923 | [Windows 37370626655](https://github.com/forge-ci/zccache/actions/runs/37370626655/attempts/1), [Perf Guard 37370626722](https://github.com/forge-ci/zccache/actions/runs/37370626722/attempts/1), [Python 37370626599](https://github.com/forge-ci/zccache/actions/runs/37370626599/attempts/1): barrier cancelled, consumers skipped | Unknown |
| PR #1923 | [Wrapper 37370626748](https://github.com/forge-ci/zccache/actions/runs/37370626748/attempts/1): all three wrapper jobs cancelled after successful barrier/observer; [Filesystem 37370626945](https://github.com/forge-ci/zccache/actions/runs/37370626945/attempts/1): Linux/Windows cancelled, macOS succeeded | Unknown; these are not failed queue-observer jobs |
| PR #1924 | [Python 37372184929](https://github.com/forge-ci/zccache/actions/runs/37372184929/attempts/1): barrier cancelled and Python jobs skipped | Unknown |
| Main at 20:39:48 UTC | [Pre-prune 37371125753](https://github.com/forge-ci/zccache/actions/runs/37371125753): producer cancelled at 20:54:51. [CI 37371126211](https://github.com/forge-ci/zccache/actions/runs/37371126211): `CI mode` cancelled at 20:54:52, barrier **succeeded** at 20:55:07 (action ran 20:45:25–20:55:05), downstream jobs skipped | Unknown; a red run conclusion alone does not prove barrier timeout |
| kernal-api #423 | [37373031795](https://github.com/forge-ci/kernal-api/actions/runs/37373031795/attempts/1): verify, Linux, Dylint, Build, Test and Full coverage all cancelled. Latest attempt is successful reuse with jobs skipped | Unknown |

The API provides job conclusions and some step names, but many original jobs
have empty step arrays. It does not identify the cancellation requestor.
Historical watcher logs/audit records were not recovered. The records support
starvation plus broad cancellation and later recovery; they cannot prove a
run-by-run `pr_merge_watch` cancellation mapping or explain main's cancellations.
No such mapping is inferred. Confirming the full cascade still needs clud
watcher evidence or GitHub cancellation audit evidence from the incident.

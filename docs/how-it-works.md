# How It Works

MergeSpan is a durable queue for one repository and one target branch. Each pull request passes through a small set of states before it lands:

```
labeled with queue → candidate built → required checks pass → merge freshness verified → squash merged → candidate branch deleted
```

The queue path is the same in both CI modes: `pr_and_queue` also runs the checks on same-repository pull requests for pre-queue feedback, while `queue_only` runs them only on the candidate. See [CI modes and the verification workflow](#ci-modes-and-the-verification-workflow).

The important design premise: MergeSpan does not trust webhooks to be authoritative. A webhook delivery is only a hint that makes MergeSpan fetch again from GitHub. Observations are the source of truth.

## Notation

- **A** — current commit of the base branch.
- **B** — current head commit of the pull request.
- **C** — candidate commit: base tip plus pull request head, committed on `mergespan/queue/<number>`.
- **check `mergespan`** — the check run MergeSpan publishes on the pull request head (B), never on C itself.

## Zero-event initialization (first run)

Before any webhook arrives, a repository has no durable state. From the [Console](console.md), open the repository page and click **Reconcile**.

The exact sequence:

1. The reconcile request is persisted before any network call, and the API answers accepted (HTTP 202). The response acknowledges the request only; initialization runs on a later slice. A repository with no coordinator may only be initialized by a Reconcile panel action; every other write is rejected as `NotInitialized`.
2. On the next slice, the runtime calls `connect`:
   - Mint an installation token scoped to this repository.
   - Discover the repository's actual default branch with the installation token, then read that branch and `.github/mergespan.toml` at its exact head commit, with `?ref=<sha>`. The queue is bound to this branch; it never retargets itself later.
   - Construct a `QueueSession` and a `Coordinator`.
   - Require `same_repo_only = true`. A config without it fails `SameRepoOnlyRequired`.
3. The first alarm performs discovery reconciliation: it lists open pull requests carrying the queue label and starts verification for each eligible one.

A freshly installed App with zero webhooks therefore reaches a running queue through the console. The webhook is not mandatory for initialization. See [Console](console.md) for the Reconcile flow.

## Full ordering of stages

Each queued pull request moves through these stages in order.

### 1. Enqueue

The pull request must be open, not draft, target the configured base, and carry the `queue` label. Fork heads are never queued with `same_repo_only = true`.

- Add the label with `gh pr edit <number> --add-label queue`.
- Or comment `@mergespan queue`.
- Urgent: comment `@mergespan urgent`. It adds `urgent` and `queue` if missing, then moves the pull request to the front. See Urgent preemption below.

MergeSpan records a `Queued` event with position. With `urgent`, the position is `1`.

### 2. Candidate creation

MergeSpan creates `mergespan/queue/<number>` at the current base commit A, then pushes candidate C = A + B to the same ref. One queue entry produces two pushes:

- Push A: branch creation.
- Push C: candidate update.

The verification workflow should skip the creation push (`github.event.created == false`) and run only on C. A concurrency group per ref and `created` value prevents a late creation push from cancelling the candidate run. See [CI modes and the verification workflow](#ci-modes-and-the-verification-workflow) for both workflow shapes; the sandbox keeps the `pr_and_queue` shape.

On green, expected artifacts are:

- branch `mergespan/queue/<n>`
- candidate SHA C pushed once to that branch
- required check runs on C
- a `mergespan` check run on PR head B

### 3. Required checks

MergeSpan reads checks on C. A check counts only when:

- it is one of `required_checks`,
- its source is `GitHubActions`,
- its head SHA is exactly C,
- its status is `Completed` with conclusion `Success`.

Neutral, skipped, cancelled, timed out, stale, action required, or unknown conclusions do not count. If the same check name runs more than once, MergeSpan picks the newest by `started_at_ms`; ties favor a failed observation over success.

In `queue_only`, these candidate runs are the repository's only CI for the change. In `pr_and_queue`, same-repository pull request runs are additional pre-queue feedback bound to a different ref; they do not satisfy the candidate checks.

When all required checks pass, MergeSpan publishes `ChecksPassed` and moves to merge freshness verification.

### 4. Merge freshness verification

Before squashing, MergeSpan re-reads:

- the pull request (must still be open, non-draft, target the base, still labelled `queue`, head SHA still B),
- the base branch (must still be A),
- the candidate branch (must still point at C, and C's tree must still match the verified candidate tree).

Any mismatch cancels the current candidate and rebuilds: the candidate is re-created on the new base/head and verified again. This is the pre-build re-observation step.

### 5. Squash merge

MergeSpan squash-merges B with head pinned to B through the GitHub API. This is **not atomic**: GitHub's merge API pins PR head B, not the base branch, so a concurrent merge can land first. MergeSpan re-reads PR and refs immediately before squashing, then reconciles:

- The squash commit's parent must be A and its tree must equal C.
- A parent/tree mismatch pauses the queue and comments on the pull request. It is never reported as success.
- A moved base requires a new candidate.

### 5. Squash merge

MergeSpan squash-merges B with head pinned to B through the GitHub API. This is **not atomic**: GitHub's merge API pins PR head B, not the base branch, so a concurrent merge can land first. MergeSpan re-reads PR and refs immediately before squashing, then reconciles:

- The squash commit's parent must be A and its tree must equal C.
- A parent/tree mismatch pauses the queue and comments on the pull request. It is never reported as success.
- A moved base requires a new candidate.

### 6. Confirm merge, then cleanup

The `mergespan` check can be green (candidate verified) before the final freshness reads and the squash itself; green is not proof that anything merged. Cleanup happens only after GitHub reports the PR as merged and MergeSpan's post-merge read confirms the merge SHA's parent is A and its tree equals C:

- MergeSpan cancels any workflow runs for C and deletes `mergespan/queue/<n>`. A missing branch (404) counts as success.
- Cleanup completion releases the ref gate.
- If the post-merge read mismatches, the queue is paused and the PR is commented; it is never reported as success. Investigate before re-queueing.

## CI modes and the verification workflow

`ci_mode` records where the repository runs its required checks; the queue path above is unchanged. `pr_and_queue` is the default when the key is omitted, and `queue_only` is explicit-file only. In `queue_only`, checks run only on C: there is no pre-queue CI, and a failing candidate occupies the queue for one candidate run. Configuration, exact rules alignment, base-failure evidence, and the version gate are in [Configuration → CI modes](configuration.md#ci-modes).

Both modes need a `push` trigger for `mergespan/queue/**`, the `created == false` gate, and a concurrency group keyed by the ref and `created`. This is the queue-only shape:

```yaml
on:
  push:
    branches: ["mergespan/queue/**"]
concurrency:
  group: verify-pr-${{ github.ref }}-${{ github.event.created }}
  cancel-in-progress: true
jobs:
  verify:
    name: verify
    if: >-
      github.event.created == false &&
      startsWith(github.ref, 'refs/heads/mergespan/queue/')
    uses: ./.github/workflows/verify.yml
```

`created == false` excludes the branch-creation push A. Including `created` in the concurrency group gives A its own group, so a late A run cannot cancel the C run; a later C push still cancels the obsolete C run. `pr_and_queue` adds a same-repository `pull_request` run for pre-queue feedback; see [Configuration → Verification workflow requirements](configuration.md#verification-workflow-requirements). Pull request and `main` push runs use different refs and SHAs, are optional for validation, and do not satisfy the candidate checks. Tags, releases, and other workflows are unaffected.

## Urgent preemption

The `urgent` label moves a pull request to position `1` and interrupts the candidate being verified, unless the active candidate is already in `Merging` phase or belongs to the urgent pull request itself.

- The interrupted pull request stays queued.
- It is rebuilt later on the current base.
- Urgent cannot cancel a squash merge already issued.
- Use only when the user asks for it: it interrupts whoever is being verified.

## What removes a pull request from the queue

| Reason | Observable result | What to do |
| --- | --- | --- |
| Required check failed on C | `mergespan` check Failure on B; queue label removed; comment links the failing run | Fix the failure, push, add `queue` again |
| Push to the pull request while queued | Head moved; queue label removed; comment with old and new head | Finish all pushes, then add `queue` again |
| Base moved before merge | Candidate rebuilt; label may stay on queue | Keep waiting |
| Validation exceeded `timeout_minutes` | Dequeued with timeout reason; label removed | Find out why the check was slow before queueing again |
| Squash merge conflict | Dequeued with merge conflict reason; label removed | Merge the base, resolve conflicts, push, add `queue` again |
| Squash refused / gate revocation failed closed | Dequeued with squash refusal reason; label removed | Investigate GitHub merge API status; re-queue after investigation |
| Pull request closed, converted to draft, retargeted, or `queue` label removed | Removed | Re-queue once eligible again |

## Idle and dormant queues

A queue with no active candidate, no queued pull request and no outbox work is idle. After each complete successful idle rescan the next full scan backs off from 1 to 2, 4, 8, 16 and 30 minutes, then stays at 30 minutes. Any accepted relevant webhook hint, recognized comment command, console write or non-empty queue resets the schedule to the normal one-minute cadence. A matching `check_run`, `check_suite` or `workflow_run` webhook for the active candidate SHA is the primary wake for check polling; the timer is only a 180-second fallback. The 120-second provisional alarm protects effects and overlapping alarm callbacks; ordinary reads do not pre-arm it.

### Write budget

One alarm batches a serial prefix of strictly replay-safe reads (queue list, single pull-request observations, check polling, comment authorization) in priority order. These reads write no pre-inflight checkpoint: if the isolate dies, the same authoritative read simply runs again. The prefix stops before every effect; an effect still runs alone with its durable write-ahead intent and backstop. The prefix settles with at most one checkpoint and schedules its next alarm; settlement replaces its own provisional backstop without burying earlier work or the retry floor.

One slice shares a cap of **45 actual GitHub sends**, including installation-token exchange, failed sends, pages and retries. Hidden transport retries and redirects are disabled; the durable outbox owns retries. An incomplete read cannot authorize a merge. If even a fresh slice cannot finish a read, the queue fails closed rather than guessing.

Irrelevant webhooks (for example a check event for a SHA that is not the active candidate) are acknowledged with HTTP 202 and zero writes. An exact duplicate already pending in the snapshot changes no bytes and writes nothing. Identical successful observations during validation can advance read cursors in memory; a restart may repeat those reads, never their effects. The diagnostics payload samples actual DML and successful Cloudflare `setAlarm` calls separately at the write. The live tail folds into existing checkpoints; a recreated store starts a new observation lifetime and marks hours where that tail may have been lost.

A queue becomes **dormant** when retrying cannot help:

- the installation token has been refused with 404 seven times in a row, even if the queue has never finished initializing;
- the stored configuration, App ID or repository identity is terminally invalid;
- a verified installation removal matches the stored installation binding.

A dormant queue keeps its coordinator state, pending hints, outbox and history. Its periodic alarm checks App access, not queue work. Without a [retention marker](#repository-retention), it wakes for activity on the configured `queue` or `urgent` label (or the defaults before the first coordinator), a base-branch move, or a console **Reconcile**. A recognized comment can wake it only after the App mention and the actor's write permission are verified. Ordinary pull-request activity, check runs, workflow runs and unrelated labels do not wake it.

An installation removal whose numeric repository and installation IDs match the established binding puts the queue to sleep with reason `removed`; other removals cannot change the binding. Ingress fans out at most 100 explicitly named repositories per delivery and marks the rest `truncated`. A request already sent to GitHub cannot be recalled, but its result cannot resume the old queue. A webhook alone never verifies a replacement installation or a fresh binding in an empty store.

## Repository retention

The fixed **30-day** marker starts on a matched signed removal or the seventh consecutive authenticated 404 from a token request for the stored installation and numeric repository. A repeated removal or refusal never extends the recorded deadline. The marker is evidence about the stored installation, not proof of current absence across installations.

Before expiry, a daily access-only recheck mints a token scoped to the exact numeric repository under the stored installation, or under a pending replacement installation recorded by a newer event. A successful token cancels the marker. The queue stays dormant; only a later qualifying delivery or a console action starts queue work. A receipt or console request is not restoration proof, and console writes are blocked while the marker is set.

At or after expiry, MergeSpan first probes the stored installation with a token scoped to the original numeric repository, regardless of any pending replacement hint. A successful token cancels the marker. Only a definite refusal authorizes the documented `GET /repos/{owner}/{repo}/installation` route, run with an App JWT and at most three same-origin `api.github.com` rename redirects. A 422 from the token endpoint is not enough by itself: it counts only when the same installation's complete documented repository listing also omits the numeric ID, so validation and spam failures can never become absence.

Every 200 from the name route, including the stored installation, immediately gets a second scoped-token attempt for the original numeric repository under the returned installation. A second success cancels the marker and leaves the queue dormant; a second definite refusal deletes MergeSpan's local state; a final name-route 404 also deletes it after the first definite refusal. A different installation is never adopted merely because the name route named it. Auth, permission, rate-limit, transport, redirect, incomplete-listing or any other ambiguous result at either stage keeps the deadline and retries on the next daily check. There is no global installation scan.

Deletion is limited to MergeSpan's own logical store for that numeric repository and its timer. GitHub branches, labels, comments, checks, releases, pull requests and App settings are not touched. A later event or a console **Reconcile** rebuilds the queue from the repository's labels and configuration. See [retention state and upgrades](versions-and-upgrades.md#retention-state-and-upgrades) for discovery and storage limits.

## Manual controls

The console exposes:

- **Reconcile** — initializes a repository before any webhook, or re-scans queue labels after it is running. Also resumes a queue after configuration changes.
- **Pause** — no new candidates, no merges. Queued pull requests keep their place.
- **Freeze** — candidates are still verified; nothing is merged.
- **Dequeue** — removes `queue` and `urgent` from one pull request. Cannot cancel a squash merge already issued.
- **Resume** — operator action after investigating a fail-closed pause.

A paused or frozen queue shows its reason in the `mergespan` check summary or console state view. Do not remove the label or push to work around it.

## Failure surfaces and actions at a glance

| Stage | Failure surface | Source of diagnosis | Action |
| --- | --- | --- | --- |
| Configuration load | missing or invalid `.github/mergespan.toml`; `same_repo_only != true`; unsupported `ci_mode`; base mismatch | Console setup check `repository_config`, `config_loaded` | Fix TOML on base branch; re-run Reconcile |
| App identity | wrong App ID, missing private key | Console setup `app_permissions` / `app_events` | Restore documented App settings |
| Candidate creation | branch creation refused, branch head read failure | `mergespan` check Failure; candidate branch missing | Restart queue / Reconcile; verify App contents:write |
| Checks never appear | candidate branch exists but no check runs | Verification workflow trigger or `created == false` gate; a queue-only job still using a `pull_request`-only trigger | Fix workflow trigger; see Configuration |
| Check failure / timeout | required check missing, neutral, or non-success on C | Linked Actions run; check name, source, exact SHA. In `queue_only` there is no separate base-run diagnosis | Fix CI; re-queue |
| Merge freshness mismatch | base moved, head pushed, candidate tree changed | Console events; check `Failure` summary | Re-queue when ready |
| Squash failure | conflict or refusal from GitHub API | `mergespan` check Failure; merge refusal message | Resolve conflict or investigate; re-queue |
| Cleanup failure | candidate branch deletion refused | Console outbox / diagnostics | Retry queue action; branch cleanup is best-effort for ref gate release |

## State invariants

- Only one candidate is active per repository.
- Commands are durable before any network call; a crash leaves an intent checkpoint that recovers on restart.
- Deduplication is by `X-GitHub-Delivery`; the receipt, new state, and outbox rows are written in one SQLite transaction.
- Observations carry monotonically increasing sequence numbers; stale reads are discarded.
- While a merge is unresolved, reconciliation is suspended so a generic PR snapshot cannot end the candidate before post-merge parent/tree reconciliation runs.

## Flowchart

The site renders this flowchart directly on GitHub (Mermaid is supported in READMEs). It is not a separate image; no external assets are loaded.

```mermaid
flowchart TD
    A[PR labelled queue] --> B[Create mergespan/queue/<n> at base A]
    B --> C[Push candidate C = A + B]
    C --> D[Required checks on C]
    D -- fail/timeout --> E[Remove label, comment, dequeue]
    D -- pass --> F[Re-read PR, base, candidate]
    F -- mismatch --> C
    F -- fresh --> G[Squash merge B]
    G -- parent/tree mismatch --> H[Pause queue, comment]
    G -- ok --> I[Delete candidate branch]
```

External links are not part of this flow; the Markdown links above stay relative to `docs/` and resolve on GitHub as `docs/<name>.md` after navigation to `docs/<name>.html`.

# Sandbox E2E (Full CI B, trial)

This directory contains the real-GitHub end-to-end suite for MergeSpan's queue.
It is a **trial**: the nightly workflow is not a required check. A green run
means the selected scenarios were observed on dedicated sandbox repositories.
It is not a merge gate.

## What is here

| Path | Purpose |
| --- | --- |
| `bin/preflight.sh` | Read-only access check on the dedicated allowlist only. |
| `bin/baseline.sh` | Read-only per-role sandbox baseline (marker, fixture, configuration mode, rules). |
| `bin/run-suite.sh` | Runs one suite (`smoke`, `primary`, `s7`, `coldstart`, `nightly`). |
| `bin/prepare-coldstart.sh` | One-time S1 preparation, run **before** the App is installed. |
| `bin/register-coldstart.sh` | Verifies the prepared S1 PR/branch/marker, then registers both for cleanup. |
| `bin/setup-sandbox.sh` | Operator setup: preview by default, validates each repository before any write. |
| `bin/check-workflow.sh` | Offline `actionlint` + `shellcheck` + fixture JSON checks. |
| `lib/` | Allowlist, write boundary, evidence checks, polling, cleanup and result format. |
| `scenarios/` | One script per scenario; each records its own verdict. |
| `fixtures/` | Repository fixture files, rulesets and GitHub JSON fixtures. |
| `tests/offline.test.sh` | Offline tests: no network, no token, no repository write. |

## Sandboxes

`config/sandboxes.tsv` is the only allowlist. The harness matches a full
`owner/name` exactly; there is no prefix, glob or case folding. The intended
repositories are:

| Role | Repository | Visibility | Purpose |
| --- | --- | --- | --- |
| `primary` | `bigtomcat6/mergespan-sandbox-e2e-primary` | public | S2-S8; hosted-runner smoke |
| `coldstart` | `bigtomcat6/mergespan-sandbox-e2e-coldstart` | public | S1, once |
| `infer` | `bigtomcat6/mergespan-sandbox-e2e-infer` | public | S7 infer half |
| `noinfer` | `bigtomcat6/mergespan-sandbox-e2e-noinfer` | private | S7 refusal half |

These are dedicated repositories. The operator creates them and their first
`main` commit (including `.sandbox-e2e/config.json`); the setup script never
creates a repository or an initial branch. Do not repoint an entry at
`bigtomcat6/mergespan`, the development Worker's repository,
`sluice` or any repository that already holds unrelated secrets or settings.

## Write boundary

A run may only:

- create commits, blobs and trees, and refs under `full-ci-b/<run-id>/`;
- open pull requests whose head is under that same namespace and whose base is
  `main`;
- add or remove only the `queue` and `urgent` labels on pull requests it
  recorded;
- close its own pull requests and delete its own namespaced refs, but only
  after re-reading them and proving the recorded marker/head/ref SHA identity;
- dispatch `hosted-runner-smoke.yml` on `main` (smoke suite).

It may not: edit repository settings, rulesets, branch protection, secrets,
variables, workflows, environments or releases; push to `main`; create, update
or delete `mergespan/queue/**`; force-update any ref; merge a pull request; or
touch a repository outside the allowlist. `lib/api.sh` enforces this before
`gh` is invoked, and `tests/offline.test.sh` proves the refusals with a
recording stub.

Every run uses a single `FULL_CI_B_RUN_ID` and cleans up only objects recorded
in `$FULL_CI_STATE_DIR`. The workflow exports that directory through
`GITHUB_ENV` once, so preflight, cold-start registration, the suite and cleanup
share it. Cleanup never force-resets or force-updates a branch, and never
repairs a sandbox baseline: drift is reported as `not_configured`.
If a write cannot be verified, the harness logs the repo, branch and intended
head and leaves the affected PR and ref for the operator to verify manually.

## Required configuration

The workflow needs these repository settings on the **MergeSpan** repository
(they are not created by this PR):

| Kind | Name | Purpose |
| --- | --- | --- |
| Environment secret | `SANDBOX_E2E_GH_TOKEN` | Fine-grained token scoped to the four sandbox repositories only: Contents, Pull requests, Issues and Actions read/write; Checks, Administration and Metadata read. Issued by the operator; never a token that can reach MergeSpan. |
| variable | `SANDBOX_E2E_APP_ID` | Numeric id of the test GitHub App installed on all four sandboxes. Must not be `5961926`. |
| variable | `SANDBOX_E2E_ENABLED` | `true` to allow the nightly schedule to do anything. Unset/false keeps it a no-op. |

Before onboarding the token, the sandbox operator must authorize the
`full-ci-sandbox-e2e` Environment for the exact default branch and no tags.
Use only this Environment secret, with no same-name repository secret
fallback. If the plan or repository visibility does not support the required
Environment protections, leave the trial disabled and don't add the token.
The YAML full-ref condition is defense in depth only. See `SETUP.md`.

The suite's GitHub calls use `GH_TOKEN` from `SANDBOX_E2E_GH_TOKEN`. It never
uses `GITHUB_TOKEN`, because the repository's own token can read MergeSpan.

## How to run

Local (same commands as CI):

```sh
bash full-ci-b/tests/offline.test.sh
bash full-ci-b/bin/check-workflow.sh
```

Live, manually, after setup:

```sh
export GH_TOKEN=...            # sandbox-only token
export SANDBOX_E2E_APP_ID=...
export FULL_CI_B_RUN_ID="manual-$(date -u +%Y%m%dT%H%M%SZ)"
export FULL_CI_MODE=trial
bash full-ci-b/bin/preflight.sh
bash full-ci-b/bin/run-suite.sh smoke
bash full-ci-b/bin/run-suite.sh primary
bash full-ci-b/bin/run-suite.sh s7
```

Results are written to `$FULL_CI_STATE_DIR/results.json` and `summary.md`
(default `$RUNNER_TEMP/full-ci-b-state`). The workflow uploads the same files
as an artifact.

The one-time S1 cold start:

```sh
bash full-ci-b/bin/prepare-coldstart.sh     # App must not be installed yet
# install the test App on only the coldstart sandbox
FULL_CI_B_RUN_ID=<printed run id> bash full-ci-b/bin/run-suite.sh coldstart
```

When dispatched, the workflow's `register-coldstart.sh` verifies the exact
allowlist repo, PR head repository/ref/SHA, base `main`, run marker and branch
SHA before it records anything for cleanup. It registers nothing when identity
cannot be proven. `run-suite.sh nightly` deliberately records S1 as `skipped`.
Cleaning branches does not clear Cloudflare state, so a nightly cannot honestly
claim a cold start.

## Candidate and merge evidence

A candidate is accepted only with the engine's exact shape
(`crates/engine/src/queue_api.rs::verified_candidate`): one commit SHA with
exactly two distinct parents whose set is `{base, head}`, `base != head`, and a
commit-shaped tree SHA. The branch-creation push (one parent) and any wrong or
extra parent are rejected. The final squash must still have exactly one parent
equal to the candidate's base and exactly the candidate tree.

S4 and S5 capture the workflow run ID that actually entered `in_progress` for
the candidate SHA. S4 later requires that exact run ID to end
`status=completed, conclusion=cancelled`; an ordinary `failure` is a different
observation. S5 requires the captured run to end `conclusion=success`: the
active candidate must not be cancelled when urgent arrives.

S5's three PRs change disjoint files, so each later candidate can rebuild on
the base its predecessor leaves without a fixture conflict. Only the first PR
carries the sleep control file. S6 uses a per-round conflict path under
`.sandbox-e2e/conflicts/<run-id>.txt`.

## PR status comment contract (S8)

S8 expects one App-authored pull-request comment for the whole queue
lifecycle, updated in place rather than replaced. The comment is rendered by
`crates/core/src/status.rs`; the runtime only finds and edits it. It has one
hidden machine marker (one line, strict JSON, no extra keys):

```html
<!-- mergespan:status v1 {"state":"removed","reason":"check_failed","head_sha":"<B>","candidate_sha":"<C>","failures":[{"name":"sandbox-verify / fast","url":"<job-url>"}],"updated_at":1796400000000} -->
```

- `state` is exactly one of `queued`, `validating`, `merged`, `removed`.
- `reason` is the core snake_case status reason. A required-check failure is
  `check_failed`; a confirmed merge is `merged`.
- `head_sha` is the pull request head B; `candidate_sha` is the tested
  candidate C, or `null` while queued/waiting for candidate creation.
- `failures` is the current attempt's failed required-check list. Each entry is
  `{name, url}`; `url` may be `null` when GitHub supplied no link. A removed
  state must name the actual check and its job URL. A fresh queued/validating
  state must have an empty list.
- `updated_at` is an integer millisecond clock and must change when the comment
  changes.
- There must be exactly one status comment at every observation. The harness
  identifies the App on the raw issue comment's `performed_via_github_app.id`,
  not the human-readable bot login, so a forged human comment is ignored. A
  second status comment, or an App comment that looks like a status marker but
  does not parse as v1, fails S8.
- The merge SHA is not part of the marker. It is visible in the comment body
  (`- **Merge commit:** ...`) and in the final gate summary. S8 asserts both
  only after the PR read-back confirms the merge SHA.

The failed `mergespan` gate check must also name the actual required check and
reason, and its output summary must include the failing job URL. Its
`details_url` must equal the required check's `details_url` (the job URL).
The final gate may briefly be completed/success with `Validation passed; merge
pending` before the squash, so S8 waits for a completed summary naming the
read-back merge SHA instead of accepting the first green completion.

S8 uses the trusted fixture's fail marker and sleep control without pushing a
new head for the retry. S3 remains the single-failure scenario. S5 does rely on
the ordinary PR's queued-position summary moving to position 2 after urgent
joins; that is the waiting-order proof. S8 requires the fresh same-head
queued/in_progress gate, the same status-comment id, a second failure, then a
fixed new head and merge on the same comment id.

## Result semantics

| Status | Meaning |
| --- | --- |
| `passed` | The scenario's GitHub-observable evidence matched. |
| `failed` | A scenario was observed and violated its expectation. |
| `timed_out` | A bounded wait expired; treat as not green. |
| `not_configured` | Setup, baseline or required evidence is incomplete; never green. |
| `skipped` | A one-time scenario intentionally omitted from this suite. Not verified. |
| `cancelled` | The run was interrupted. Never green. |
| `prepared` | Work was prepared but not observed (S1 pre-install state). |

`overall` is `passed` only when every record is `passed`; caveats downgrade it
to `passed_with_caveats` and skips to `passed_with_skips`. Both remain visible in
the summary and are not counted as verified scenarios. `not_configured`,
`failed`, `timed_out` and `cancelled` are non-green; `cancelled` and harness
errors exit 2. A trial run is non-blocking because it is not a required check,
not because its job is green when the summary says otherwise.

## Scenarios

| ID | What is observed |
| --- | --- |
| S1 | Prepared PR, App installed, first business event is `queue`; correct squash merge. One-time, with verified registration before cleanup. |
| S2 | Recorded base/candidate, actual merge parent/tree. |
| S3 | Required Actions check fails; unmerged, dequeued, explained. |
| S4 | Push while the candidate check is running; dequeue, exact run cancellation, no stale green merge. |
| S5 | Wait for the active candidate check to be `in_progress`, queue two PRs, then mark the second `urgent`; the exact active run succeeds, the active PR merges first, urgent merges second, and the ordinary waiting PR merges last. |
| S6 | Conflict after main advances, at a per-round unique path; unmerged, dequeued, explained. |
| S8 | One App status comment follows queued/validating, a failed check with its job URL, a same-head requeue and second failure without a stale failure, then a fixed new head that merges; the same comment id ends at `merged` with the merge SHA. |
| S7 | Two TOML-less sandboxes: infer merges through inferred checks; noinfer builds no candidate, publishes no gate and never merges. The refusal reason is verified only from a dedicated redacted Worker delivery record; otherwise S7 is `not_configured`. |
| S0 | Hosted-runner smoke on the public primary sandbox. |

## Known limits

- No console cookie, arbitrary dashboard URL or browser session is used. S7
  cannot prove the Worker received/refused the delivery from GitHub alone. It
  accepts only the redacted `s7-noinfer-delivery.json` record described in
  `SETUP.md`; without it S7 is `not_configured`, never a green "no candidate".
- A cancelled workflow can leave this run's namespaced PRs/branches behind
  because cancellation can kill the cleanup step. They are inert, and the run
  id in `full-ci-b/<run-id>/` identifies them for manual removal. Cleanup
  re-verifies identity and refuses anything it cannot prove; it never force-resets.
- The private `noinfer` sandbox needs a plan that supports private rulesets,
  separately from working GitHub Actions billing/quota.
- Docker/native public-webhook E2E is not part of this suite. See the setup
  script's `--plan-native` output for the follow-up options.
- `runner_environment`/billing behavior on a public repository is confirmed
  only by S0's first real run.
- No deployment is performed by this work: the sandbox Worker/DO/App setup is
  an operator step documented in `SETUP.md`.

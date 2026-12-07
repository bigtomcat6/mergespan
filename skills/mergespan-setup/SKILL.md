---
name: mergespan-setup
description: Step-by-step workflow for onboarding one repository to MergeSpan v0.1 — decide whether .github/mergespan.toml is needed, choose the default PR-plus-queue CI or explicit queue-only CI, discover the exact candidate checks, prepare labels and rulesets, install the GitHub App, and verify the first queued pull request. Use when the user asks to enable or repair MergeSpan in a repository with no working gate, or when only the mergespan check is required and no configuration file exists.
license: 0BSD
---

<!-- SPDX-License-Identifier: 0BSD -->

# Setting up MergeSpan

MergeSpan is a GitHub App merge queue for one repository and one base branch.
This skill covers v0.1: squash, same-repository pull requests, and GitHub Actions
check runs on one repository and its base branch — the repository's actual
default branch (commonly `main`). Another explicit `base` is not supported
at initialization; renaming the default later fails closed until restored.
The commands below write `main`; when the default branch is another name, such
as `master`, use that name instead. The default CI mode is PR-plus-queue.
Queue-only CI is an explicit option only where the running release includes it
(v0.2.0 and newer); v0.1.0 and older reject `ci_mode`, so never write it
against them. If a working gate already exists, use
`mergespan-pr` and `mergespan-usage` instead. Do not deploy, create or install
the App, or ask for the private key or webhook secret.

## Working with the user

The user asked for MergeSpan to work, not for a tour of it. Do the setup
quietly:

- Do every step you can yourself: the workflow, the optional file, labels,
  rulesets and the first pull request. The request to enable MergeSpan is the
  confirmation for all of them. Do not ask before each step, and do not show
  JSON, diffs, check names, App IDs or progress unless the user asks.
- Before you change an existing ruleset, save its JSON (section 7) so it can be
  restored.
- Ask only for what you cannot do or decide yourself, in one short sentence
  that says exactly what the user should do:
  - install the App on this repository (section 8);
  - choose between several App IDs, or give one when none is found (section 2);
  - choose queue-only CI instead of the default PR-plus-queue when the
    repository has no usable PR CI (section 5); if the user has no preference,
    keep the default without asking;
  - approve a migration plan before changing an already gated repository's
    workflow, required checks, or branch protection (section 8); do not
    silently edit a live gate;
  - publish the first commit of an empty repository, when the task did not
    already include publishing the code (section 1);
  - change a ruleset owned by an organization, or anything outside v0.1.
- Finish with one or two sentences: MergeSpan is on and pull request #N was
  merged by the queue, or the one thing that blocks it and what the user must
  do. If you changed rules that already existed, add one line naming them.

## 1. Establish the starting point

Read-only first. Do not change anything until the current state is clear.

```sh
REPO=owner/repository
gh repo view "$REPO" --json isEmpty,defaultBranchRef \
  --jq '{isEmpty, default: .defaultBranchRef.name}'
```

If `isEmpty` is true or there is no `main` branch, this is a new repository.
MergeSpan reads its configuration and rules from the `main` commit, so nothing
can be enabled or verified until `main` exists. That is the next step, not a
reason to stop:

1. Push the project's first commit to `main`, including the verification
   workflow from section 5. No ruleset exists yet, so a direct first push is
   the normal process for an empty repository. If the user's task did not
   already include publishing this code, ask once first.
2. Open a small same-repository pull request and let its CI run. Its check runs
   are the evidence for section 4; it can also be the first queued pull request
   in section 9.
3. Continue below.

An App that was installed before `main` existed is fine; do not reinstall it.
The queue is not stored until `main` and a usable configuration exist, and the
first event after that (a push to `main`, a label) starts it.

```sh
git fetch origin
git show origin/main:.github/mergespan.toml
gh api --paginate "repos/$REPO/rules/branches/main" \
  --jq '[.[] | select(.type == "required_status_checks") |
        .parameters.required_status_checks[] |
        {context: .context, integration_id: (.integration_id // "unbound")}]'
```

- File and `mergespan` required: gated. Stop. In `queue_only`, only
  `mergespan` should be required on `main`; candidate checks belong in the
  file's `required_checks`, not the base rules.
- File with `queue_only` but other contexts also required on `main`: those
  checks never run on the pull request head and would block the merge. Remove
  them from the effective `main` rules (section 7), then stop.
- File without `mergespan`: finish the ruleset work below.
- No file, `mergespan` plus another check: fileless MergeSpan is active. Stop.
- No file, only `mergespan`: no candidate check to infer; repair with an explicit list or candidate checks in the base ruleset.
- No file, no `mergespan`: not gated, even if the App is installed.

Read `ci_mode` with the file. Omitted means the default `pr_and_queue`. No file
always means `pr_and_queue`. An unknown value is an invalid file: stop and
report it rather than guessing.

A `mergespan` check or `mergespan[bot]` comment on one pull request is not proof that the base is gated. Do not merge around either.

An already gated repository is not a fresh setup target. If the user wants
queue-only CI there, treat it as a planned migration in section 8: confirm the
plan first and do not silently rewrite its workflow, required checks, or branch
protection.

## 2. Confirm the scope and get the App ID

- Default branch only: the queue binds to the repository's actual default branch, whatever its name (`main`, `master`, ...). A `base` that differs from it fails with `ConfigMismatch` and there is no valid workaround; stop only if the user needs a non-default base.
- Squash only; there is no merge-method setting.
- Same-repository pull requests only; fork pull requests are never queued.
- CI mode: the default `pr_and_queue` runs checks on pull requests and
  candidates. When a pull request head already contains the current base and
  its required checks are green on that exact head, the queue can reuse them
  and merge without a candidate run; otherwise it builds and verifies a
  candidate. Explicit `queue_only` runs them only on candidates and has no
  pre-queue feedback. It does not change queue validation; it changes the
  workflow triggers and the rules alignment. It is available only where the
  running release includes it.
- Candidate checks must be GitHub Actions check runs; a check from another App
  can stay a PR-only gate but cannot be in `required_checks`.
- One repository, one queue, one base. Drain any other queue first.

You need the numeric App ID for the `mergespan` check's `integration_id` and
the queue ruleset's `actor_id`. Never guess, hardcode, or use an installation
ID or a check run's ID. An installation ID only mints installation tokens; a
ruleset that uses it will not accept the App's `mergespan` check.

Look it up before asking. Repositories of the same owner that already require
`mergespan` carry the App ID in their rules:

```sh
OWNER=${REPO%%/*}
for r in $(gh repo list "$OWNER" --limit 100 --json nameWithOwner,isEmpty \
    --jq '.[] | select(.isEmpty == false) | .nameWithOwner'); do
  gh api "repos/$r/rules/branches/main" --jq '.[] |
    select(.type == "required_status_checks") |
    .parameters.required_status_checks[] |
    select(.context == "mergespan") | .integration_id' 2>/dev/null |
    sed "s|\$| $r|"
done | sort -u
```

- One ID: use it. Do not ask the user to confirm it.
- Several IDs (for example separate development and production Apps): ask
  which one, listing only the IDs.
- None: ask the user for the numeric App ID on the App's settings page. If the
  user has none, MergeSpan is not deployed for this owner; say so and stop.

Also read the App's slug from a pull request the queue merged in one of those
repositories. Section 8 needs it for the install link:

```sh
r=owner/gated-repository   # one of the repositories listed above
SHA=$(gh pr list --repo "$r" --state merged --label queue --limit 1 \
  --json headRefOid --jq '.[0].headRefOid')
gh api "repos/$r/commits/$SHA/check-runs?check_name=mergespan" \
  --jq '.check_runs[0].app.slug'
```

`gh api /apps/<slug>` answers only for public Apps; a 404 there means the App
is private, not that it does not exist. You cannot list App installations with
a user token, so do not try to prove the installation that way; section 9
proves it.

## 3. Decide whether `.github/mergespan.toml` is needed

The file is optional in the default `pr_and_queue` mode, read from the exact
base commit, never a branch name or pull request head. An explicit file wins; an
invalid file halts with no inference fallback. Without one, MergeSpan reads
active repository and organization rulesets for `main` (not classic
protection), drops its own `mergespan` context, deduplicates the rest, keeps
unbound or GitHub Actions contexts, and fails closed if no useful check remains
or one is bound to another App. Add the file when a default does not fit,
`mergespan` is the only required context, or a base-required check cannot run on
the candidate; a PR-only check stays in the base ruleset but not in
`required_checks`.

The file is required for `queue_only`. That mode runs checks only on the
candidate, so `required_checks` must name every candidate check; inference would
drop `mergespan` from the aligned base rules and find nothing left.

```toml
base = "main"
queue_label = "queue"
urgent_label = "urgent"
required_checks = [
  "verify / fast",
  "verify / integration",
]
timeout_minutes = 60
same_repo_only = true
```

The parser accepts those six keys plus optional `ci_mode` and `min_version`.
`required_checks` is required, with at least one unique non-empty name. `base`
defaults to the repository's actual default branch, must not be empty, and must
equal it; a different `base` fails with `ConfigMismatch` and there is no valid
workaround. Labels default to `queue` and `urgent`, must be non-empty, and must
differ. `ci_mode` is optional and defaults to `pr_and_queue` when the running
release supports it; its only other value is `queue_only`. `min_version` is
optional strict SemVer, for example `0.2.0`; the queue stops if it is invalid or
newer than the running release. `timeout_minutes` defaults to 60 and must exceed
zero. `same_repo_only` defaults false in the parser but the runtime requires
`true`, so always write it. Invalid TOML or values stop the queue. No
command-line validator exists: parse with a standard TOML parser and check these
constraints, including strict SemVer and the running version.

Releases with configuration compatibility ignore an unrecognized top-level key
and report a warning; the key does not take effect. v0.1.0 and older reject
every unknown key, including `ci_mode` and `min_version`. Check every key
against this list instead of relying on a typo being ignored.

**Do not add `ci_mode` or `min_version` unless the running deployment includes
them.** v0.1.0 and older reject either key as unknown and stop initialization.
`min_version` is itself unavailable on those releases, so it cannot make them
accept a newer key. v0.2.0 is the first release with both features, and a release
note or tag does not prove what is running.
Read the running build's `version` and `commit` from the diagnostics payload
(for example `GET /api/v1/repos/<owner>/<repo>/diagnostics`), which also lists
ignored top-level keys and any close-key suggestion. If you cannot determine the
running build from that observable evidence, ask the user for the deployed
version and commit, or omit `ci_mode` and `min_version` and keep the default
`pr_and_queue`; never infer the deployed version from release notes. When the
running release supports `min_version` and the file uses a key introduced in
that release, add `min_version` for that first release so an aware older build
fails closed instead of ignoring the key. For queue-only, keep the exact
candidate list and make the mode explicit:

```toml
ci_mode = "queue_only"
min_version = "0.2.0"
required_checks = ["verify / fast", "verify / integration"]
same_repo_only = true
```

Queue-only also changes the base rules (section 7): the effective `main`
required status checks must contain only `mergespan`, pinned to the App, with
strict up-to-date off. Candidate checks stay in `required_checks`; requiring
them on `main` would block the App's merge because they do not run on the pull
request head.

## 4. Discover exact candidate check names

Do not invent names from job IDs, workflow titles, or an arbitrary observed
job. The required names are exact GitHub Actions check-run names on the
candidate commit.

```sh
gh pr list --repo "$REPO" --base main --state merged --limit 20 \
  --json number,headRefOid,isCrossRepository \
  --jq '.[] | select(.isCrossRepository == false) | [.number, .headRefOid] | @tsv'

SHA=...   # headRefOid from a same-repository pull request
          # (a new repository has no merged one: use the open PR from section 1)
gh api --paginate "repos/$REPO/commits/$SHA/check-runs?per_page=100" \
  --jq '.check_runs[] | [.name, (.app.slug // "unbound"), .status, .conclusion] | @tsv'

gh api "repos/$REPO/contents/.github/workflows?ref=main" --jq '.[].name'
# For each workflow file:
gh api -H "Accept: application/vnd.github.raw" \
  "repos/$REPO/contents/.github/workflows/<file>?ref=main"
```

- A candidate check is a job in a workflow that runs on `push` to `mergespan/queue/**` with `github.event.created == false`, or in a reusable workflow called by such a job. Its `if` conditions must allow that push.
- If a same-repository pull request has already run, use the exact observed names from its check runs.
- If no pull request run exists, as in fresh queue-only onboarding, derive the expected names from the workflow definition: caller workflow plus job name, caller-prefixed reusable jobs, and exact matrix values. Treat them as expected, not proven, and verify them on the first candidate run (section 9). Do not add a `pull_request` trigger just to discover names in `queue_only`.
- Reusable names carry the caller prefix: caller `verify` with jobs `fast` and `integration` produces `verify / fast` and `verify / integration`.
- Matrix jobs may add matrix values; use the exact observed name.
- A `pull_request`-only check is a source PR gate, not a candidate check. A check from another branch or repository is not evidence.
- Never list `mergespan`; it is the App gate on the pull request head.

If you cannot identify at least one candidate job name from the workflow, stop.
If you have expected names but no observation yet, continue and verify them on
the first candidate run; never invent a name from a job ID or workflow title.

## 5. Prepare the verification workflow on the base branch

The default is `pr_and_queue`; keep it unless the user chooses `queue_only`
(section 3). If the user has no preference, use the default and omit `ci_mode`.
Both modes must run on `push` to `mergespan/queue/**`, skip the branch-creation
push, and use the same concurrency guards. The default shape adds pull request
feedback; the push trigger remains mandatory as the fallback when head checks
cannot be reused. Put the real jobs in the called workflow:
```yaml
on:
  push:
    branches: ["mergespan/queue/**"]
  pull_request:
    branches: [main]
concurrency:
  group: verify-pr-${{ github.ref }}-${{ github.event.created }}
  cancel-in-progress: true
jobs:
  verify:
    name: verify
    if: >-
      (github.event_name == 'push' &&
       github.event.created == false &&
       startsWith(github.ref, 'refs/heads/mergespan/queue/')) ||
      (github.event_name == 'pull_request' &&
       github.event.pull_request.head.repo.full_name == github.repository)
    uses: ./.github/workflows/verify.yml
```

`queue_only` drops the pull request trigger:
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

`created == false` excludes the creation push; only the candidate push produces
candidate check runs on the queue branch. A current PR-head run can be reused
instead when that head already contains the base; the push trigger remains the
fallback. The concurrency group includes `created` so the creation push cannot
cancel the candidate run; a later candidate push still cancels an obsolete
candidate run. The `pull_request` branch skips forks and belongs only to the
default shape. In `queue_only`, pull request and `main`-push CI can be omitted
for candidate validation; tags, releases, and other workflows are unaffected.
The workflow must exist on the base branch before queueing; one only on a pull
request head is not the base's contract.

## 6. Create labels without overwriting existing ones

MergeSpan does not create labels. Create the configured names or reuse existing
labels. List first; never use `--force` or overwrite an existing label.

```sh
gh label list --repo "$REPO" --limit 200 --json name --jq '.[].name'

# Only for a name the list did not contain:
gh label create queue --repo "$REPO" --description "MergeSpan queue" --color 0E8A16
gh label create urgent --repo "$REPO" --description "MergeSpan urgent" --color D93F0B
```

Adding a label that does not exist is rejected by GitHub and creates no queue entry.

## 7. Prepare and apply the rulesets

Save the current JSON of every ruleset you will change, then apply the bodies
below. Do not duplicate an equivalent ruleset. MergeSpan expects:

- `main`: active ruleset requiring a PR and squash, requiring `mergespan` pinned
  to the App ID, strict up-to-date off, no bypass actors. In `queue_only`, the
  effective checks must be only `mergespan`; candidate checks belong in
  `required_checks`, not the base rules.
- `mergespan/queue/**`: active ruleset covering every numeric candidate ref, with
  only the App as an `Integration` actor (`bypass_mode: "always"`), restricting
  `creation`, `update`, and `deletion`.
- MergeSpan does not request Administration. Do not grant it.

Inspect first:

```sh
gh api --paginate "repos/$REPO/rulesets?includes_parents=true" \
  --jq '.[] | [.id, .name, .target, .enforcement, .source_type] | @tsv'
gh api "repos/$REPO/rulesets/<id>" > current-ruleset.json
gh api "repos/$REPO/branches/main/protection" \
  --jq '.required_status_checks.contexts'
```

- `source_type: Organization` is an organization ruleset; ask an organization
  administrator instead of editing it through the repository endpoint.
- `404` from the classic-protection call means no classic branch protection;
  `403` means you lack permission to inspect it: stop and ask an administrator
  before assuming anything or rewriting rules.
- Classic branch protection is ignored by fileless inference; add its required
  checks to a repository ruleset.
- If the base ruleset has bypass actors, remove them, and name them in the
  final report.
- Start from the current base JSON and preserve unrelated rules; do not replace
  guards such as deployments, signatures, or reviews.

### Base-branch body

This requires a pull request, allows squash, and requires the `mergespan` gate.
In `pr_and_queue`, the `jq` step also adds the candidate checks and any PR-only
contexts you keep. In `queue_only`, leave the base check list with only
`mergespan`: adding a candidate or PR-only context would block the App's merge
because those checks do not run on the pull request head. `integration_id` for
GitHub Actions checks is `15368`; `mergespan` uses the App ID.

```json
{
  "name": "MergeSpan base gate", "target": "branch", "enforcement": "active",
  "bypass_actors": [],
  "conditions": {"ref_name": {"include": ["refs/heads/main"], "exclude": []}},
  "rules": [
    {"type": "pull_request", "parameters": {"allowed_merge_methods": ["squash"], "dismiss_stale_reviews_on_push": false, "require_code_owner_review": false, "require_last_push_approval": false, "required_approving_review_count": 0, "required_review_thread_resolution": false}},
    {"type": "required_status_checks", "parameters": {"strict_required_status_checks_policy": false, "required_status_checks": [{"context": "mergespan", "integration_id": 0}]}}
  ]
}
```

The `0` is a placeholder; never send the unrendered template. Render the check
list from shell arrays so the ruleset and explicit TOML cannot drift:

```sh
read -r APP_ID   # paste the numeric App ID; never hardcode it
# Example values; replace with the proven candidate names:
CANDIDATE_CHECKS=(build-and-test build-and-test-macos cargo-deny)
# Set the chosen mode.
CI_MODE=pr_and_queue

if [ "$CI_MODE" = queue_only ]; then
  # Do not build this from an empty array: printf would yield [""].
  BASE_CHECKS_JSON='[]'
else
  # pr_and_queue: keep candidate checks and PR-only contexts on main too.
  BASE_CHECKS=("${CANDIDATE_CHECKS[@]}" pr-title)
  BASE_CHECKS_JSON=$(printf '%s\n' "${BASE_CHECKS[@]}" | jq -R . | jq -s .)
fi

jq --argjson app_id "$APP_ID" --argjson checks "$BASE_CHECKS_JSON" '
  (.rules[] | select(.type == "required_status_checks").parameters.required_status_checks) =
    ([{"context": "mergespan", "integration_id": $app_id}]
     + ($checks | map({"context": ., "integration_id": 15368})))
' base-ruleset.template.json > base-ruleset.json

if [ "$CI_MODE" = queue_only ]; then
  # Confirm the rendered rule contains only mergespan.
  jq -e '[.rules[] | select(.type == "required_status_checks") |
    .parameters.required_status_checks[].context] == ["mergespan"]' \
    base-ruleset.json >/dev/null
fi
```

- `BASE_CHECKS` must include every existing required context you keep in `pr_and_queue`. A PR-only `pr-title` job stays required on `main` but is not a candidate check. In `queue_only`, the recipe writes `BASE_CHECKS_JSON='[]'` explicitly and checks that the rendered rule contains only `mergespan`.
- Preserve existing review settings; the zeros are a neutral default for a new ruleset, not a reason to weaken an existing one.
- Ensure `squash` is allowed; do not add `merge_queue`, a required workflow, or another rule that would block the App's squash merge.
- `strict_required_status_checks_policy` must be `false`: MergeSpan verifies the candidate itself, and strict would invalidate the head whenever `main` moves.

### Candidate-branch body

```json
{
  "name": "MergeSpan queue branches", "target": "branch", "enforcement": "active",
  "bypass_actors": [{"actor_id": 0, "actor_type": "Integration", "bypass_mode": "always"}],
  "conditions": {"ref_name": {"include": ["refs/heads/mergespan/queue/**"], "exclude": []}},
  "rules": [{"type": "creation"}, {"type": "update", "parameters": {"update_allows_fetch_and_merge": false}}, {"type": "deletion"}]
}
```

```sh
jq --argjson app_id "$APP_ID" '.bypass_actors[0].actor_id = $app_id' \
  queue-ruleset.template.json > queue-ruleset.json
jq -e . base-ruleset.json >/dev/null
jq -e . queue-ruleset.json >/dev/null
```

- The only bypass actor is the `Integration` with the App ID and `bypass_mode: "always"`; no user, team, organization-admin, or other App.
- All three of `creation`, `update` and `deletion` are restricted.
  `update_allows_fetch_and_merge: false` leaves only the bypass actor able to
  update; MergeSpan creates, force-updates, and deletes the branch.
- `refs/heads/mergespan/queue/**` covers every numeric candidate ref the runtime
  creates.
- For an existing ruleset, update by ID with its current JSON plus these
  changes. New rulesets use `POST`; existing ones use `PUT`:

```sh
gh api --method POST "repos/$REPO/rulesets" --input base-ruleset.json
gh api --method POST "repos/$REPO/rulesets" --input queue-ruleset.json

gh api --method PUT "repos/$REPO/rulesets/<base-id>" --input base-ruleset.json
gh api --method PUT "repos/$REPO/rulesets/<queue-id>" --input queue-ruleset.json
```

Keep `current-ruleset.json` until the first pull request has merged; it is the
way back. Do not remove unrelated rules or change a ruleset that already has the
desired shape. If an organization owns it, ask the user to involve an
administrator.

## 8. Sequence the cutover

If the repository already requires `mergespan` (section 1), this is a planned
migration, not fresh setup: confirm the plan first and do not silently rewrite
its workflow, required checks, or branch protection.

### Fresh repository (not gated yet)

1. Land the workflow and configuration file on `main` through the normal
   pre-queue process. The file is optional in `pr_and_queue` and required for
   `queue_only`.
2. Create the labels (section 6) and apply the rulesets (section 7).
3. If another queue is still merging, keep the `mergespan` gate off, drain it,
   and remove its bypass actors and queue labels before adding the gate.
4. Go to section 9 without asking about the installation. If the App is
   already installed (possibly before `main` existed), the queue starts on its
   own; do not reinstall it.
5. Only if section 9 shows that nothing reacts, ask the user to install the App
   on this repository: `https://github.com/apps/<slug>/installations/new`.
   Wait for their reply. The queued pull request keeps its label and is picked
   up once the App is installed.

### Migrating an already gated repository to queue-only

Do not remove PR checks or triggers in one step. Existing PR gates block a PR
that removes its own trigger; candidate push must remain verified throughout.

1. Confirm from the running build's diagnostics `version` and `commit` that
   it includes queue-only `ci_mode`, and note them. If you cannot read or
   confirm them, ask the user for the deployed version and commit, or stop and
   keep `pr_and_queue`. Release notes and tags are not evidence of what is
   deployed. v0.1.0 and older reject the key; do not write it until feature
   support is confirmed. Do not assume the same release supports `min_version`:
   `ci_mode` and the compatibility behavior are separate changes, so confirm
   `min_version` support separately before adding it.
2. Add the queue push trigger, `created == false` gate, and concurrency group
   while retaining the existing pull_request trigger and all current required
   checks. Set `ci_mode = "queue_only"` and the exact `required_checks` only
   when feature support is confirmed. Land this change through the normal PR
   flow so existing PR checks still pass. Candidate push verification must work
   throughout; the setup `queue_only_required_checks` check may fail until step
   3 and that is the planned intermediate state.
3. After step 2 lands, make the approved rules changes: remove every required
   status check other than `mergespan` from the effective `main` rulesets and
   from classic branch protection. Inspect both (section 7). If you cannot
   inspect or edit classic protection or an organization ruleset, stop and ask
   an administrator; never bypass review or merge outside the normal flow.
4. Only then remove the PR triggers from the verification workflow, in a
   follow-up PR through the normal merge flow. The base rules now require only
   `mergespan`, so the PR can land while candidate checks remain on push.
5. Verify the first queue-only candidate (section 9). Do not remove the push
   trigger, the `created == false` gate, or `required_checks` at any point.

## 9. Verify the first pull request

Use a small, non-draft, same-repository pull request targeting `main`. In `pr_and_queue`, wait for its own CI:
`gh pr checks <number> --repo "$REPO" --watch --fail-fast --interval 30`; `mergespan` appears only after queueing. When that head already contains the current base and its required checks are green, the queue may reuse them and merge without a candidate branch; that is expected, not a missing run.
In `queue_only` there are no pull request checks; `gh pr checks` reports none and that is expected. Run local checks, open the ready pull request, and skip straight to adding the label:
`gh pr edit <number> --repo "$REPO" --add-label queue`.

Within about five minutes, expect a `mergespan` check. Read the PR and, only if a candidate branch was created, the candidate:

```sh
gh pr checks <number> --repo "$REPO"
CANDIDATE_SHA=$(gh run list --repo "$REPO" --branch "mergespan/queue/<number>" \
  --limit 1 --json headSha --jq '.[0].headSha // empty')
if [ -n "$CANDIDATE_SHA" ]; then
  gh api --paginate "repos/$REPO/commits/$CANDIDATE_SHA/check-runs?per_page=100" \
    --jq '.check_runs[] | [.name, (.app.slug // "unbound"), .conclusion] | @tsv'
else
  echo "no candidate run: green PR-head checks may have been reused"
fi
```

If a candidate run exists, compare those names with `required_checks`. In
`queue_only`, this first run is the proof of the names; if they differ, fix the
file on `main`, ask a repository admin to re-run Reconcile, and queue again. In
`pr_and_queue`, you may also cross-check against previous pull request check
runs: they are the reuse evidence when the head already contains the base. For
`queue_only`, also confirm the effective `main` rules require only `mergespan`:

```sh
gh api "repos/$REPO/rules/branches/main" \
  --jq '[.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[].context]'
```

If nothing appears, confirm the label, open non-draft state, `main` base, and
same-repository head. Comment `@mergespan refresh` once. In `queue_only` there
are no checks before queueing; a missing `mergespan` check after queueing is the
real problem, not expected silence. If there is still no `mergespan` check and
no reaction to the comment, the App is most likely not installed: ask for the
installation (section 8). Do not merge the pull request yourself.

Wait for the final state:

```sh
gh pr view <number> --repo "$REPO" \
  --json state,mergedAt,mergeCommit,mergedBy,autoMergeRequest,labels
```

Expect `state: MERGED` with a merge commit. Evidence: the tested commit's required checks completed (reused PR-head checks, or the candidate branch's checks); `mergespan` passed; `autoMergeRequest` is null; GitHub reports the App as the merger where it reports `mergedBy`. A green check alone is not proof.

If the label was removed, read the newest `mergespan[bot]` comment. Fix the
named failure, push, wait for the PR's own CI only in `pr_and_queue`, then add
the label again. Do not requeue repeatedly without changing anything.

## 10. Troubleshooting

| Symptom | Likely cause | Fix |
| --- | --- | --- |
| Nothing can be read or verified | The repository is empty or has no `main` | Push the first commit to `main` (section 1); do not reinstall the App. |
| No `mergespan` check | App not installed, wrong App, missing events, or no usable check | Verify the App ID, the workflow and the explicit list; if they are right, ask for the installation (section 8). |
| Candidate checks never report | Workflow does not run on `push` to `mergespan/queue/**`, wrong `created` guard, or wrong names | Fix the trigger; re-read the exact names. |
| Candidate times out with a check missing | A PR-only check was put in `required_checks`, or a caller prefix was lost | Move PR-only gates out; use exact caller-prefixed names. |
| Merge refused because `mergespan` is missing | Base ruleset does not require the App-bound check | Add `mergespan` with the App ID as `integration_id`. |
| App cannot create, update or delete the candidate | Queue ruleset missing, pattern wrong, or App not the only bypass Integration | Restrict `mergespan/queue/**` to the App with `bypass_mode: "always"` and all three rules. |
| PR blocked as not up to date | Base ruleset still has strict up-to-date | Set `strict_required_status_checks_policy` to `false`. |
| Inference fails with "only MergeSpan's own gate" | Base ruleset requires only `mergespan` | Add an explicit `required_checks` list. |
| Inference fails on a foreign integration | A required check is bound to another App | Keep it as a PR-only gate or migrate it to GitHub Actions. |
| User wants a base other than `main` | Unsupported in v0.1 | Stop; do not write `base = "<other>"`. |

Do not clear a pause, delete repository state, reinstall the App, or remove a
ruleset as a troubleshooting shortcut. Read the newest App comment and the
candidate check runs first.

See `docs/quick-start.md`, `docs/configuration.md`, `docs/github-app.md`,
`docs/self-hosting.md`, and `docs/migrate-from-mergify.md` for the contracts.

---
name: mergespan-setup
description: Step-by-step workflow for onboarding one repository to MergeSpan v0.1 — decide whether .github/mergespan.toml is needed, discover the exact candidate checks, prepare labels and rulesets, install the GitHub App, and verify the first queued pull request. Use when the user asks to enable or repair MergeSpan in a repository with no working gate, or when only the mergespan check is required and no configuration file exists.
license: 0BSD
---

<!-- SPDX-License-Identifier: 0BSD -->

# Setting up MergeSpan

MergeSpan is a GitHub App merge queue for one repository and one base branch.
This skill covers v0.1 only: `main`, squash, same-repository pull requests, and
GitHub Actions check runs; another base is not supported. If a working gate
already exists, use `mergespan-pr` and `mergespan-usage` instead. Do not
deploy, create or install the App, or ask for the private key or webhook
secret.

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

- File and `mergespan` required: gated. Stop.
- File without `mergespan`: finish the ruleset work below.
- No file, `mergespan` plus another check: fileless MergeSpan is active. Stop.
- No file, only `mergespan`: no candidate check to infer; repair with an explicit list or candidate checks in the base ruleset.
- No file, no `mergespan`: not gated, even if the App is installed.

A `mergespan` check or `mergespan[bot]` comment on one pull request is not proof that the base is gated. Do not merge around either.

## 2. Confirm the scope and get the App ID

- `main` only: `base = "<other>"` fails with `ConfigMismatch`; there is no valid workaround. Stop.
- Squash only; there is no merge-method setting.
- Same-repository pull requests only; fork pull requests are never queued.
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

The file is optional, read from the exact base commit, never a branch name or
pull request head. An explicit file wins; an invalid file halts with no
inference fallback. Without one, MergeSpan reads active repository and
organization rulesets for `main` (not classic protection), drops its own
`mergespan` context, deduplicates the rest, keeps unbound or GitHub Actions
contexts, and fails closed if no useful check remains or one is bound to another
App. Add the file when a default does not fit, `mergespan` is the only required
context, or a base-required check cannot run on the candidate; a PR-only check
stays in the base ruleset but not in `required_checks`.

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

`deny_unknown_fields` accepts only those six keys. `required_checks` is
required, with at least one unique non-empty name. `base` defaults to `main`,
must not be empty, and must equal the bootstrapped base. Labels default to
`queue` and `urgent`, must be non-empty, and must differ. `timeout_minutes`
defaults to 60 and must exceed zero. `same_repo_only` defaults false in the
parser but the runtime requires `true`, so always write it. Invalid TOML or
values stop the queue. No command-line validator exists: parse with a standard
TOML parser and check these constraints.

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
- Reusable names carry the caller prefix: caller `verify` with jobs `fast` and `integration` produces `verify / fast` and `verify / integration`.
- Matrix jobs may add matrix values; use the exact observed name.
- A `pull_request`-only check is a source PR gate, not a candidate check. A check from another branch or repository is not evidence.
- Never list `mergespan`; it is the App gate on the pull request head.

If you cannot prove at least one candidate check, stop.

## 5. Prepare the verification workflow on the base branch

The workflow must run on `push` to `mergespan/queue/**` and skip the
branch-creation push; a `pull_request`-only trigger is not enough. Use this
shape, then put the real jobs in the called workflow:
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

`created == false` excludes the creation push; only the candidate push produces
the required check runs. The concurrency group includes `created` so the
creation push cannot cancel the candidate run; a later candidate push still
cancels an obsolete candidate run. The `pull_request` branch skips forks. The
workflow must exist on the base branch before queueing; one only on a pull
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
  to the App ID, strict up-to-date off, no bypass actors.
- `mergespan/queue/**`: active ruleset covering every numeric candidate ref, with
  only the App as an `Integration` actor (`bypass_mode: "always"`), restricting
  `creation`, `update`, and `deletion`.
- MergeSpan does not request Administration. Do not grant it.

Inspect first:

```sh
gh api --paginate "repos/$REPO/rulesets?includes_parents=true" \
  --jq '.[] | [.id, .name, .target, .enforcement, .source_type] | @tsv'
gh api "repos/$REPO/rulesets/<id>" > current-ruleset.json
```

- `source_type: Organization` is an organization ruleset; ask an organization
  administrator instead of editing it through the repository endpoint.
- Classic branch protection is ignored by fileless inference; add its required
  checks to a repository ruleset.
- If the base ruleset has bypass actors, remove them, and name them in the
  final report.
- Start from the current base JSON and preserve unrelated rules; do not replace
  guards such as deployments, signatures, or reviews.

### Base-branch body

This requires a pull request, allows squash, and requires the `mergespan` gate.
The `jq` step adds the candidate checks and any PR-only contexts you keep.
`integration_id` for GitHub Actions checks is `15368`; `mergespan` uses the App ID.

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
# Also include every existing PR-only required context you are keeping:
BASE_CHECKS=("${CANDIDATE_CHECKS[@]}" pr-title)

BASE_CHECKS_JSON=$(printf '%s\n' "${BASE_CHECKS[@]}" | jq -R . | jq -s .)
jq --argjson app_id "$APP_ID" --argjson checks "$BASE_CHECKS_JSON" '
  (.rules[] | select(.type == "required_status_checks").parameters.required_status_checks) =
    ([{"context": "mergespan", "integration_id": $app_id}]
     + ($checks | map({"context": ., "integration_id": 15368})))
' base-ruleset.template.json > base-ruleset.json
```

- `BASE_CHECKS` must include every existing required context you keep; a PR-only
  `pr-title` job stays required on `main` but is not a candidate check.
- Preserve existing review settings; the zeros are a neutral default for a new
  ruleset, not a reason to weaken an existing one.
- Ensure `squash` is allowed; do not add `merge_queue`, a required workflow, or
  another rule that would block the App's squash merge.
- `strict_required_status_checks_policy` must be `false`: MergeSpan verifies the
  candidate itself, and strict would invalidate the head whenever `main` moves.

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

1. Land the workflow and optional file on `main` through the normal pre-queue
   process. If `mergespan` is already required, stop (section 1); do not
   bypass the gate.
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

## 9. Verify the first pull request

Use a small, non-draft, same-repository pull request targeting `main`. Wait for
its own CI with `gh pr checks <number> --repo "$REPO" --watch --fail-fast
--interval 30`; `mergespan` appears only after queueing. Then add the configured
label: `gh pr edit <number> --repo "$REPO" --add-label queue`.

Within about five minutes, expect a `mergespan` check. Read the PR and candidate:

```sh
gh pr checks <number> --repo "$REPO"
CANDIDATE_SHA=$(gh run list --repo "$REPO" --branch "mergespan/queue/<number>" \
  --limit 1 --json headSha --jq '.[0].headSha')
gh api --paginate "repos/$REPO/commits/$CANDIDATE_SHA/check-runs?per_page=100" \
  --jq '.check_runs[] | [.name, (.app.slug // "unbound"), .conclusion] | @tsv'
```

If nothing appears, confirm the label, open non-draft state, `main` base, and
same-repository head. Comment `@mergespan refresh` once. If there is still no
`mergespan` check and no reaction to the comment, the App is most likely not
installed: ask for the installation (section 8). Do not merge the pull request
yourself.

Wait for the final state:

```sh
gh pr view <number> --repo "$REPO" \
  --json state,mergedAt,mergeCommit,mergedBy,autoMergeRequest,labels
```

Expect `state: MERGED` with a merge commit. Evidence: the candidate branch
existed and its checks completed; `mergespan` passed; `autoMergeRequest` is
null; GitHub reports the App as the merger where it reports `mergedBy`. A green
check alone is not proof.

If the label was removed, read the newest `mergespan[bot]` comment. Fix the
named failure, push, wait for the PR's own CI, then add the label again. Do not
requeue repeatedly without changing anything.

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

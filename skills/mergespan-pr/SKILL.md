---
name: mergespan-pr
description: Step-by-step workflow for an agent to land its own pull request through the MergeSpan merge queue — prepare the branch, open the pull request, wait for its CI when the repository runs PR CI, add the queue label, then watch until MergeSpan merges it or handle why it was removed. Use instead of gh pr merge or auto-merge in any repository whose base branch has .github/mergespan.toml or requires a mergespan status check, or whose pull request shows a mergespan check, a mergespan[bot] comment or a queue label. Queue-only repositories (`ci_mode = "queue_only"`) have no PR CI; run local checks and queue directly. If the user asks to enable MergeSpan on a repository with no MergeSpan gate, use mergespan-setup instead.
license: 0BSD
---

<!-- SPDX-License-Identifier: 0BSD -->

# Landing a pull request through MergeSpan

MergeSpan merges pull requests for you. Your job is to hand it a pull request
that is ready, then wait. The `mergespan-usage` skill explains the queue's
behavior; read it when something below is unclear.

The repository's own instructions (AGENTS.md, CONTRIBUTING.md) still apply.
If they say something different about how to merge, follow them and say which
line you followed.

## 1. Check that MergeSpan gates this repository

```sh
git fetch origin
git rev-parse --verify origin/<base>
git show origin/<base>:.github/mergespan.toml
gh api 'repos/{owner}/{repo}/rules/branches/<base>' \
  --jq '.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[] | {context, integration_id}'
```

- Any of these fails (network, permissions, a missing local ref): the answer
  is unknown. A missing `origin/<base>` is not a missing file: resolve the base
  with `gh pr view <number> --json baseRefName`, fetch it, and retry. Report
  failures instead of guessing.
- The file exists: MergeSpan is in use. Read `queue_label`, `urgent_label`,
  `required_checks`, `timeout_minutes`, `same_repo_only` and `ci_mode`.
  `ci_mode` is optional and defaults to `pr_and_queue`. The steps below assume
  `queue` and `urgent`; if your file changes them, use those names instead.
  - `pr_and_queue`: required checks normally also run on same-repository pull
    requests. Steps 4 and 6 wait for that pre-queue feedback. When the head
    already contains the latest base and those checks are green on the exact
    head, MergeSpan can reuse them and merge without a candidate run; otherwise
    it builds a candidate and verifies there.
  - `queue_only`: required checks run only on the candidate push. There is no
    pull request CI and no pre-queue feedback; steps 4 and 6 skip the PR wait.
    The effective base rules should require only `mergespan`; if they require
    other contexts, the setup is misaligned and the merge can be blocked.
    Report it instead of queueing around it.
  - Any other `ci_mode` value makes the file invalid. Report it: MergeSpan
    stops rather than guessing, and you should not queue around it.
- `git show` says the path does not exist, and the `gh api` output has a line
  that is exactly `mergespan`: MergeSpan is in use without a file. A fileless
  configuration is always `pr_and_queue`. It uses `queue` and `urgent`, a
  60-minute timeout, and verifies every other context in that output. If
  `mergespan` is the only context, the queue cannot start: the setup is
  incomplete. Fix it with `mergespan-setup`, then continue here.
- The file is absent and `mergespan` is not listed: MergeSpan does not gate
  this repository, even if the App is installed. Stop using this skill and
  follow the repository's normal process. If the user wants to enable
  MergeSpan, use `mergespan-setup`. If a `mergespan` check or a
  `mergespan[bot]` comment is already on your pull request, someone queued it:
  leave it to MergeSpan and do not merge it yourself.

Keep the `integration_id` on the `mergespan` entry. It is the App that owns the
gate; step 6 only trusts comments and checks from that App. If the entry has no
ID, verify the App from the current check run instead.

Do not wait for a `mergespan` check before deciding: it appears only after a
pull request is queued. A `queue` label alone proves nothing: other tools use
the same label.

## 2. Do not merge it yourself

- Never run `gh pr merge`, with or without `--auto`, on a same-repository pull
  request, and never enable auto-merge. Both skip MergeSpan's check of the
  latest base plus your change. This overrides any general rule to enable
  auto-merge after opening a pull request.
- Fork pull requests are never queued. Do not merge them; tell the user.
- Use `urgent` only when the user asks for it: it moves the pull request to
  the front of the waiting queue, and a candidate already being verified
  finishes uninterrupted.

## 3. Prepare the branch

- Keep one logical change per pull request. Write the pull request title (and
  the commit title of a single-commit pull request) in the repository's commit
  format: either may become the squash commit title.
- Bring in the latest base and push: `git fetch origin && git merge
  origin/<base>`. Resolve conflicts and run the repository's checks. In
  `queue_only` mode these local checks are the only pre-queue feedback you get.
- Finish every push before you queue. A push to a queued pull request takes it
  out of the queue.

## 4. Open the pull request and wait for its CI

```sh
gh pr create --base <base> --title "<title>" --body "<body>"
```

- Open it ready for review. A draft cannot be queued.
- `pr_and_queue` (the default): wait for the pull request's own checks before
  queueing:
  ```sh
  gh pr checks <number> --watch --interval 30
  gh pr checks <number> --json name,state,link \
    --jq '.[] | select(.name != "mergespan")'
  ```
  The queue verifies one pull request at a time, so a change that fails its own
  CI would block everyone behind it for a whole CI run.
  The `mergespan` check is the queue gate, not your PR CI. Exclude it from this
  preflight even when it still shows the previous attempt's removal. Do not use
  `--fail-fast`: it stops on that stale gate result, not on your CI. `gh pr
  checks --watch` may still exit non-zero because of the gate; ignore that exit
  status and read the filtered list above.
- `queue_only`: do not wait for pull request checks before queueing. There are
  none by design, and `gh pr checks` reports no checks. Run the repository's
  local checks, finish your pushes, open the ready pull request, then go
  straight to step 5. The candidate run is the first CI, and a failure there
  occupies the queue for one CI run.
- In `pr_and_queue`, a check fails because of your change: fix it, push, wait
  again. A check fails for a reason unrelated to your change: report it to the
  user and stop. Do not queue around it.

## 5. Queue it

```sh
queued_at=$(date +%s000)
gh pr edit <number> --add-label queue
```

Commenting `@mergespan queue` does the same thing. Record `queued_at` (epoch
milliseconds) before adding the label.

In `queue_only` mode the queue's candidate run is the first CI. There is
nothing to wait for before this step, and no pull request checks will appear.

Within about five minutes the pull request should show a `mergespan` check in
Queued or Validating state, a 👍 on your comment, or a status comment that
describes this attempt. Re-read the labels and status (step 6). The marker's
`updated_at` uses the same epoch-millisecond unit. A failure or removal with
`updated_at` below `queued_at` is from the previous attempt: wait for the
status to update. Do not treat an immediately failed `mergespan` check as the
result of this attempt. If nothing appears:

1. Confirm the label is on the pull request and the pull request is open,
   ready, targets the base and comes from this repository.
2. Comment `@mergespan refresh` once.
3. Still nothing: the App is probably not installed, or the setup is
   incomplete. Follow `mergespan-setup`, which asks the user only for what an
   agent cannot do. Do not fall back to merging the pull request yourself.

## 6. Watch until it is merged

Wait in the background instead of ending your turn. `gh pr checks <number>
--watch --interval 60` returns once the `mergespan` check completes. In
`queue_only` mode first confirm the `mergespan` check exists, for example with
`gh pr checks <number>`; a watch started before it appears can exit at once with
no checks reported. Poll once or retry the watch instead of treating that as a
result. Set an upper bound of roughly (your position in the queue + 1) × the CI
duration, and never less than `timeout_minutes`. When the bound is hit, report
where things stand.

MergeSpan keeps one status comment on the pull request, edited in place. Its
raw body contains:

```text
<!-- mergespan:status v1 {json} -->
```

The marker's `state` is the current state, `updated_at` is epoch milliseconds,
and the visible text has the failure links, base evidence and next steps. The
`mergespan` check output mirrors the state. Read the whole body, not just the
marker.

Verify the App first. The `mergespan` entry from step 1 has an
`integration_id`; when it is present, require it on the status comment
(`performed_via_github_app.id`) and the check run (`.app.id`). If it is absent,
use the current check run's `.app` and its login. Never match any `[bot]` or a
check name alone.

```sh
app_id=$(gh api "repos/{owner}/{repo}/rules/branches/<base>" \
  --jq '[.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[] | select(.context == "mergespan")][0].integration_id')
```

Read the status comment from that App:

```sh
gh api "repos/{owner}/{repo}/issues/<number>/comments?per_page=100" --paginate \
  --jq ".[] | select(.performed_via_github_app.id != null and .performed_via_github_app.id == ${app_id:-null}) | select(.body | contains(\"<!-- mergespan:status v1 \")) | .body"
```

If there is no status comment, read the current check run from the same App:

```sh
head=$(gh pr view <number> --json headRefOid --jq .headRefOid)
gh api "repos/{owner}/{repo}/commits/$head/check-runs?per_page=100" \
  --jq "[.check_runs[] | select(.name == \"mergespan\" and (${app_id:-null} == null or .app.id == ${app_id:-null}))] | sort_by(.id) | last | if . == null then null else {app_id:.app.id, login:(.app.slug + \"[bot]\"), output:.output} end"
```

- `gh pr checks --json description` is empty for check runs; use `.output`.
- If `app_id` is a number, trust only that App. If neither output above appears,
  the verified App has not acted yet: wait for the queue to publish them; do
  not read another App's comment.
- Only when the ruleset has no App ID, use the check run's `login` without
  `[bot]`, or the deployment's login if there is no run. Read the latest
  actionable status or removal comment from that exact login, skipping help
  and replies; `mergespan-usage` shows the command. Sandbox/Mux use
  `mergespan-nightly[bot]`; self-hosted deployments use `<slug>[bot]`.
- The status describes MergeSpan's latest attempt. If its head is not the pull
  request's current head, do not act on that result: finish any push, then
  queue the current head.
- Read the labels:
  `gh pr view <number> --json labels --jq '.labels[].name'`.
- With a status marker, compare `updated_at` with `queued_at` from step 5:
  - below `queued_at`: previous attempt; do not act, wait for the status to
    update.
  - at or above `queued_at`: use the marker's `state`. `queued` or
    `validating` means keep waiting for the current attempt, even if a check
    still shows the previous failure or labels have not caught up. `removed`
    means use the body's links and next step; `merged` means confirm the PR
    is `MERGED`. The label alone does not establish a terminal result.
- A `mergespan` check titled `Queue paused` (or ending `(queue paused)`), or a
  status body naming a queue pause, means MergeSpan stopped itself after a
  critical command failed. Do not requeue, remove the label, or push. Report the
  concrete reason and ask a repository maintainer to investigate and resume the
  queue. The normal check and status comment return after the pause is released.

Wait in the background instead of ending your turn. `gh pr checks <number>
--watch --interval 60` returns once the `mergespan` check completes. If it
returns at once with a failure, re-read the labels and status before
concluding: the rules above decide whether it is current. If the status is
current but the check still shows the old failure, wait for the new run to
appear before watching again; do not loop on the old result. Set an upper
bound of roughly (your position in the queue + 1) × the CI duration, and never
less than `timeout_minutes`. When the bound is hit, report where things stand.

Then re-run the status command above and read the labels and pull request:

```sh
gh pr view <number> --json state,mergedAt,mergeCommit,labels
```

- `state` is `MERGED`: done. Clean up your local branch and worktree as the
  repository asks.
- A current `queued` or `validating` marker: keep waiting. The candidate may
  be rebuilt because the base moved.
- A current `removed` marker (`updated_at` at or above `queued_at`): act on
  its links and next step. If no marker is available, use a current legacy
  removal comment as evidence; label absence alone is not a removal result.
  - Still open and still labelled `queue`: it is waiting, or its validation is
    being rebuilt because the base moved. Keep waiting.
  - In `queue_only`, "repeat step 4" below means push and queue again without a
    pull request wait.
  - In `pr_and_queue` mode, the same required check may also have failed on a
    linked `<base>@<sha>`: open the link and report the likely base failure to
    the user. Wait until the check passes on the base branch before adding the
    configured queue label again.
  - In `queue_only` mode there is normally no base or pull request run, so no
    `<base>@<sha>` link exists. The comment names the candidate failure only;
    diagnose from that run and do not wait for base evidence.
  - A required check failed: open the linked run. If your change caused it,
    fix it, push, repeat step 4 and queue again. If not, report to the user
    before queueing again more than once.
  - The pull request conflicts with the base: merge the base, resolve, push,
    repeat step 4 and queue again.
  - The comment says GitHub refused the candidate merge on workflow-permission
    grounds. MergeSpan expects the App to already have Workflows read and write,
    approved by the App owner and accepted by this installation; do not change
    App settings yourself. On the checked-out pull request branch, check
    whether the head already includes the current base:

    ```sh
    git fetch origin && git merge-base --is-ancestor origin/<base> origin/<branch>
    ```

    When the head is behind, the usual cause is that both sides edited a
    workflow file, so the candidate merge would synthesize content that exists
    in neither parent. As a workaround, update from the base, resolve if
    needed, push, wait for CI when your setup needs it, then add the configured
    queue label again:

    ```sh
    git fetch origin && git merge origin/<base>
    ```

    Synchronizing the branch only reuses workflow content that is already in
    the pull request head; it does not fix missing App access. If the head
    already includes the base, or the refusal returns after synchronizing, stop
    and ask the user to have a repository administrator check the workflow rules
    and confirm this installation has the approved Workflows write access and
    has accepted it. Do not queue again blindly.
  - Validation timed out: report to the user. Do not queue again blindly.
  - Someone pushed while it was queued: make sure all pushes are done, then
    queue again.

## 7. Report

One sentence: pull request #N was merged by the queue as `<short commit>`. Add
one more only if it left the queue on the way, saying why and what you did. Do
not narrate the queue's steps.

---
name: mergespan-pr
description: Step-by-step workflow for an agent to land its own pull request through the MergeSpan merge queue — prepare the branch, open the pull request, wait for its CI, add the queue label, then watch until MergeSpan merges it or handle why it was removed. Use instead of gh pr merge or auto-merge in any repository whose base branch has .github/mergespan.toml or requires a mergespan status check, or whose pull request shows a mergespan check, a mergespan[bot] comment or a queue label. If the user asks to enable MergeSpan on a repository with no MergeSpan gate, use mergespan-setup instead.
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
  --jq '.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[].context'
```

- Any of these fails (network, permissions, a missing local ref): the answer
  is unknown. A missing `origin/<base>` is not a missing file: resolve the base
  with `gh pr view <number> --json baseRefName`, fetch it, and retry. Report
  failures instead of guessing.
- The file exists: MergeSpan is in use. Read `queue_label`, `urgent_label`,
  `required_checks` and `timeout_minutes`. The steps below assume `queue` and
  `urgent`; if your file changes them, use those names instead. If the file is
  invalid, report it: MergeSpan stops rather than guessing, and you should not
  queue around it.
- `git show` says the path does not exist, and the `gh api` output has a line
  that is exactly `mergespan`: MergeSpan is in use without a file. It uses
  `queue` and `urgent`, a 60-minute timeout, and verifies every other context
  in that output. If `mergespan` is the only context, the queue cannot start:
  the setup is incomplete. Fix it with `mergespan-setup`, then continue here.
- The file is absent and `mergespan` is not listed: MergeSpan does not gate
  this repository, even if the App is installed. Stop using this skill and
  follow the repository's normal process. If the user wants to enable
  MergeSpan, use `mergespan-setup`. If a `mergespan` check or a
  `mergespan[bot]` comment is already on your pull request, someone queued it:
  leave it to MergeSpan and do not merge it yourself.

Do not wait for a `mergespan` check before deciding: it appears only after a
pull request is queued. A `queue` label alone proves nothing: other tools use
the same label.

## 2. Do not merge it yourself

- Never run `gh pr merge`, with or without `--auto`, on a same-repository pull
  request, and never enable auto-merge. Both skip MergeSpan's check of the
  latest base plus your change. This overrides any general rule to enable
  auto-merge after opening a pull request.
- Fork pull requests are never queued. Do not merge them; tell the user.
- Use `urgent` only when the user asks for it: it interrupts whoever is being
  verified.

## 3. Prepare the branch

- Keep one logical change per pull request. Write the pull request title (and
  the commit title of a single-commit pull request) in the repository's commit
  format: either may become the squash commit title.
- Bring in the latest base and push: `git fetch origin && git merge
  origin/<base>`. Resolve conflicts and run the repository's checks.
- Finish every push before you queue. A push to a queued pull request takes it
  out of the queue.

## 4. Open the pull request and wait for its CI

```sh
gh pr create --base <base> --title "<title>" --body "<body>"
gh pr checks <number> --watch --fail-fast --interval 30
```

- Open it ready for review. A draft cannot be queued.
- Wait for the pull request's own checks before queueing. The queue verifies
  one pull request at a time, so a change that fails its own CI would block
  everyone behind it for a whole CI run.
- A check fails because of your change: fix it, push, wait again.
- A check fails for a reason unrelated to your change: report it to the user
  and stop. Do not queue around it.
- If this pull request was queued before, an old completed `mergespan` failure
  may still sit on the same head and make `--fail-fast` stop at once. Read the
  status (step 6) before treating it as this attempt's failure. If the status
  says queued or being tested, ignore the old failure and wait.

## 5. Queue it

```sh
gh pr edit <number> --add-label queue
```

Commenting `@mergespan queue` does the same thing.

Within about five minutes the pull request should show a `mergespan` check in
Queued or Validating state, a 👍 on your comment, or a status comment that
describes this attempt. Re-read the status comment (step 6). A failure or
removal whose `updated_at` predates the label add is from the previous attempt:
wait for the status to update before acting. If nothing appears:

1. Confirm the label is on the pull request and the pull request is open,
   ready, targets the base and comes from this repository.
2. Comment `@mergespan refresh` once.
3. Still nothing: the App is probably not installed, or the setup is
   incomplete. Follow `mergespan-setup`, which asks the user only for what an
   agent cannot do. Do not fall back to merging the pull request yourself.

## 6. Watch until it is merged

Read the current status before acting on a `mergespan` result. MergeSpan keeps
one status comment on the pull request, edited in place. Its raw body contains:

```text
<!-- mergespan:status v1 {json} -->
```

The JSON records the current state, the pull request head it applies to, the
failed checks and when it was last updated. The visible text says the same
state for a person. Read the raw comment first:

```sh
gh api "repos/{owner}/{repo}/issues/<number>/comments?per_page=100" --paginate \
  --jq '.[] | select(.user.login | endswith("[bot]")) | select(.body | contains("<!-- mergespan:status v1 ")) | .body' \
  | tail -1
```

If it has no marker, read the current `mergespan` check output (title and
summary). If that is not enough, read the newest `mergespan[bot]` comment
(legacy). `gh pr checks --json description` is empty for check runs; read the
output from the API:

```sh
head=$(gh pr view <number> --json headRefOid --jq .headRefOid)
gh api "repos/{owner}/{repo}/commits/$head/check-runs?per_page=100" \
  --jq '[.check_runs[] | select(.name == "mergespan")] | sort_by(.id) | last | .output'
```

- The status describes MergeSpan's latest attempt. If its head is not the pull
  request's current head, do not act on that result: finish any push, then
  queue the current head.
- A completed `mergespan` failure can be left on the same head by an earlier
  attempt. When the status says the pull request is queued or being tested,
  that failure is stale: keep waiting. A removal whose `updated_at` predates
  your last queue action is also from an earlier attempt: do not act on it;
  wait for the status to update.

Wait in the background instead of ending your turn. `gh pr checks <number>
--watch --interval 60` returns once the `mergespan` check completes. If it
returns at once with a failure, read the status before concluding: it may be
the stale failure above. Set an upper bound of roughly (your position in the
queue + 1) × the CI duration, and never less than `timeout_minutes`. When the
bound is hit, report where things stand.

Then re-read the status and the pull request:

```sh
gh pr view <number> --json state,mergedAt,mergeCommit,labels
```

- `state` is `MERGED`: done. Clean up your local branch and worktree as the
  repository asks.
- Still open and still labelled `queue`: it is waiting, or its candidate is
  being rebuilt because the base moved or an urgent pull request went first.
  Keep waiting.
- The `queue` label is gone: act on the status comment for the current
  attempt. If it has no marker, read the newest `mergespan[bot]` comment
  (legacy).
  - The same required check also failed on a linked `<base>@<sha>`: open the
    link and report the likely base failure to the user. Wait until the check
    passes on the base branch before adding the configured queue label again.
  - A required check failed: open the linked run. If your change caused it,
    fix it, push, repeat step 4 and queue again. If not, report to the user
    before queueing again more than once.
  - The pull request conflicts with the base: merge the base, resolve, push,
    repeat step 4 and queue again.
  - Validation timed out: report to the user. Do not queue again blindly.
  - Someone pushed while it was queued: make sure all pushes are done, then
    queue again.

## 7. Report

One sentence: pull request #N was merged by the queue as `<short commit>`. Add
one more only if it left the queue on the way, saying why and what you did. Do
not narrate the queue's steps.

---
name: mergespan-pr
description: Step-by-step workflow for an agent to land its own pull request through the MergeSpan merge queue — prepare the branch, open the pull request, wait for its CI, add the queue label, then watch until MergeSpan merges it or handle why it was removed. Use instead of gh pr merge or auto-merge in any repository whose base branch has .github/mergespan.toml, or whose pull request shows a mergespan check, a mergespan[bot] comment or a queue label.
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

## 1. Check that MergeSpan is enabled

```sh
git fetch origin
git rev-parse --verify origin/<base>
git show origin/<base>:.github/mergespan.toml
```

- `git fetch origin` is the first gate. If it fails, stop: the base ref was never fetched locally. Treat the failure as unknown; do not infer anything about a config file.
- If `git rev-parse --verify origin/<base>` fails, learn the base from `gh repo view --json defaultBranchRef` or `gh pr view <number>`, fetch that ref, and retry. A missing ref is not file absence.
- `git show origin/<base>:.github/mergespan.toml`
  - `fatal: path '.github/mergespan.toml' does not exist in 'origin/<base>'` after the ref resolved means the file is confirmed absent. That is the normal fileless setup, not proof that MergeSpan is off.
  - Any other failure (network, permissions) is unknown; report it instead of guessing.

File confirmed absent: treat MergeSpan as possibly enabled only when there is other evidence — a `mergespan` check, a `mergespan[bot]` comment, or the console Diagnostics setup row. A bare `queue` label alone does not prove installation, because other tools use the same label; when ambiguous, check setup or ask the user before treating the queue as enabled. The inferred defaults are base `main`, `queue`/`urgent`, 60 minutes, `same_repo_only = true`, and the exact required checks come from the active rulesets on `main`.

File present: MergeSpan is in use. Read `queue_label`, `urgent_label`, `required_checks` and `timeout_minutes`. The steps below assume `queue` and `urgent`; if your file changes them, use those names instead. If the file is invalid, report it: MergeSpan stops rather than guessing, and you should not queue around it.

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

## 5. Queue it

```sh
gh pr edit <number> --add-label queue
```

Commenting `@mergespan queue` does the same thing.

Within about five minutes the pull request should show a `mergespan` check in
Queued or Validating state, or a 👍 on your comment. If nothing appears:

1. Confirm the label is on the pull request and the pull request is open,
   ready, targets the base and comes from this repository.
2. Comment `@mergespan refresh` once.
3. Still nothing: report to the user. The App may not be installed, or the
   console Diagnostics may show an inferred-configuration failure. Do not fall
   back to merging the pull request yourself.

## 6. Watch until it is merged

Wait in the background instead of ending your turn. `gh pr checks <number>
--watch --interval 60` returns once the `mergespan` check completes. Set an
upper bound of roughly (your position in the queue + 1) × the CI duration, and
never less than `timeout_minutes`. When the bound is hit, report where things
stand.

Then read the result:

```sh
gh pr view <number> --json state,mergedAt,mergeCommit,labels
```

- `state` is `MERGED`: done. Clean up your local branch and worktree as the
  repository asks.
- Still open and still labelled `queue`: it is waiting, or its candidate is
  being rebuilt because the base moved or an urgent pull request went first.
  Keep waiting.
- The `queue` label is gone: read the newest `mergespan[bot]` comment.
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

Give the pull request number, the merge commit, the candidate run that
verified it (`gh run list --branch mergespan/queue/<number>`), and anything
that took it out of the queue along the way.

---
name: mergespan-usage
description: How the MergeSpan merge queue behaves in a repository that uses it — the queue and urgent labels, @-mention comment commands, the mergespan check, what removes a pull request from the queue and how to recover. Use when a repository's base branch has .github/mergespan.toml, or a pull request shows a mergespan check, a mergespan[bot] comment or a queue label.
license: 0BSD
---

<!-- SPDX-License-Identifier: 0BSD -->

# MergeSpan: how the queue works

MergeSpan is a GitHub App merge queue. It lands one pull request at a time:
it builds a candidate from the latest base branch plus the pull request, runs
the repository's required checks on that candidate, and squash-merges the pull
request only when the candidate passed and nothing moved in the meantime.

To land your own pull request, follow the `mergespan-pr` skill. This skill is
the reference it relies on.

## Is MergeSpan enabled here?

Installing the App enables MergeSpan; `.github/mergespan.toml` is an optional override, not the on switch.

```sh
git fetch origin
git rev-parse --verify origin/main   # use the repository's base branch
git show origin/main:.github/mergespan.toml
```

- `git fetch origin` fails: unknown. Do not conclude anything about the file; report the fetch failure and retry.
- `git rev-parse --verify origin/<base>` fails: the local ref is missing, not the file. Resolve the base with `gh repo view --json defaultBranchRef` or `gh pr view <number>`, fetch it, and retry.
- `git show` reports `path '.github/mergespan.toml' does not exist in 'origin/<base>'` after the ref resolved: the file is confirmed absent. This is a supported **fileless** setup, not proof that MergeSpan is off.
- The file exists: an explicit configuration wins. Read `queue_label`, `urgent_label`, `required_checks`, `timeout_minutes` and `same_repo_only`. If it is invalid, MergeSpan halts instead of falling back; report it.
- Any other read failure is unknown, not absence.

For a fileless setup, the defaults are base `main`, labels `queue` and `urgent`, a 60-minute timeout, and `same_repo_only = true`. Required checks are the exact required status check contexts from the active branch rulesets on `main`, excluding MergeSpan's own `mergespan` gate. Unbound contexts and contexts bound to GitHub Actions are expected to be Actions check runs on the candidate; a check bound to another App makes inference fail closed. That inference reads rulesets only, never classic branch protection, and requests no new permission. Confirm the result in the console Diagnostics setup row when you can.

A bare `queue` label does not prove MergeSpan is installed: other tools use that label. Treat the queue as enabled only with a `mergespan` check, a `mergespan[bot]` comment, a console setup row, or an explicit config file. If those are absent or the evidence is ambiguous, ask the user or follow the repository's normal process; do not merge the pull request yourself.

The App answers to `@<app-slug>`. For the hosted MergeSpan App that is
`@mergespan`; its comments come from `mergespan[bot]`. A self-hosted deployment
may use another slug: use the login of its `[bot]` account without `[bot]`.
The rest of this skill says `queue` and `urgent`; use the configured names when
an explicit file changes them.

## Who can use it

- Every command needs write access to the repository.
- A comment command from someone without write access gets a 😕 reaction and
  nothing else: no reply, no label change.
- Comments from bots and from the App itself are ignored.

## Entering the queue

A pull request is queued only when all of these hold:

- it is open and not a draft;
- it targets the configured base branch;
- its head branch is in this repository (with `same_repo_only = true`, fork
  pull requests are never queued);
- it carries the `queue` label.

Ways to put it in:

- add the label: `gh pr edit <number> --add-label queue`;
- comment `@mergespan queue`.

A labelled pull request that is not eligible (draft, fork, wrong base) is not
queued. It joins the queue on its own once the reason is fixed.

Never run `gh pr merge`, with or without `--auto`, on a MergeSpan-enabled
repository: it bypasses candidate verification. Wait for MergeSpan to merge
the pull request.

## Comment commands

Write `@mergespan <command>` as the first non-empty line of a new comment, with
nothing else on that line. One command per comment, case-insensitive.

| Command | Effect |
| --- | --- |
| `queue` | adds the `queue` label |
| `urgent` | adds `urgent`, and `queue` if it is missing |
| `dequeue` | removes `queue` and `urgent` |
| `refresh` | re-reads the pull request and reconciles it |
| `help` | replies with the command list |

- 👍 on your comment: accepted.
- A reply that mentions you: rejected, with the reason (for example, the pull
  request is a draft).
- 😕 on your comment: you lack write access.
- Editing a comment does not run it again. Post a new comment instead.
- `dequeue` cannot cancel a squash merge that was already issued.

Labels are the source of truth. Commands only change labels; removing the
`queue` label by hand also takes the pull request out of the queue.

## While a pull request is queued

1. MergeSpan creates the branch `mergespan/queue/<number>` at the current base,
   then pushes the candidate (base plus the pull request) to it. Never push to
   or delete these branches; a ruleset normally restricts them to the App.
2. The checks listed in `required_checks` run on that candidate push. Find the
   run with `gh run list --branch mergespan/queue/<number>`.
3. The pull request carries a `mergespan` check: Queued, then Validating, then
   Success or Failure.
4. When the candidate passes, MergeSpan re-reads the pull request and the base.
   If neither moved, it squash-merges the pull request through the GitHub API
   and deletes the candidate branch. The squash commit title follows the
   repository's squash-merge setting (usually the pull request title, or the
   commit title of a single-commit pull request).
5. If the base moved first, MergeSpan rebuilds the candidate on the new base and
   verifies again. No action is needed.

An `urgent` pull request goes to the front and interrupts the candidate being
verified. The interrupted pull request stays queued and is rebuilt later.

## What removes a pull request from the queue

In these cases MergeSpan removes the `queue` label and posts a comment saying
why:

| Reason | What to do |
| --- | --- |
| The comment links `<base>@<sha>` where the same required check failed | The PR likely did not cause the failure. Wait for the check to pass on the base branch, then add the configured queue label again. |
| A required check failed on the candidate | Open the linked run. Fix it if your change caused it, push, then add `queue` again. |
| The pull request conflicts with the base | Merge the base into the branch, resolve, push, add `queue` again. |
| Validation exceeded `timeout_minutes` | Find out why the check was slow before queueing again. |
| Someone pushed to the pull request while it was queued | Finish all pushes, then add `queue` again. |

A pull request also leaves the queue when it is closed, converted to draft or
retargeted, or when its `queue` label is removed (by hand or with `dequeue`).
A draft or retargeted pull request that still has the label rejoins on its own
once it is eligible again.

## Paused or frozen queue

The `mergespan` check summary on a queued pull request can say
`Queue manually paused: <reason>` (no new candidates, no merges) or
`Queue frozen: <reason>` (candidates are still verified, nothing is merged).
The pull request keeps its place. Do not remove the label or push to get around
it. Wait, and tell the user if it blocks your task.

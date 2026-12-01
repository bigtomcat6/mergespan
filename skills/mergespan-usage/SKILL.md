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

```sh
git fetch origin
git show origin/main:.github/mergespan.toml   # use the repository's base branch
```

- The file exists: MergeSpan is in use. Read `queue_label`, `urgent_label`,
  `required_checks`, `timeout_minutes` and `same_repo_only`. The rest of this
  skill assumes the usual labels `queue` and `urgent`.
- The file is missing: MergeSpan is not in use. Follow the repository's normal
  merge process.

The App answers to `@<app-slug>`. For the hosted MergeSpan App that is
`@mergespan`; its comments come from `mergespan[bot]`. A self-hosted deployment
may use another slug: use the login of its `[bot]` account without `[bot]`.

## Who can use it

- Every command and console action needs write access to the repository.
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
- comment `@mergespan queue`;
- a maintainer uses "Add pull request" in the MergeSpan console.

A labelled pull request that is not eligible (draft, fork, wrong base) is not
queued. The console lists it with the reason, and it joins the queue once the
reason is fixed.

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

Labels are the source of truth. Commands and console actions only change
labels; removing the `queue` label by hand also takes the pull request out of
the queue.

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
| A required check failed on the candidate | Open the linked run. Fix it if your change caused it, push, then add `queue` again. |
| The pull request conflicts with the base | Merge the base into the branch, resolve, push, add `queue` again. |
| Validation exceeded `timeout_minutes` | Find out why the check was slow before queueing again. |
| Someone pushed to the pull request while it was queued | Finish all pushes, then add `queue` again. |

A pull request also leaves the queue when it is closed, converted to draft or
retargeted, or when its `queue` label is removed (by hand or with `dequeue`).
A draft or retargeted pull request that still has the label waits in the
console's list and rejoins on its own once it is eligible again.

## Pause and freeze

Maintainers can **pause** the queue (no new candidates, no merges) or **freeze**
it (candidates are still verified, nothing is merged) from the console, with a
reason. The `mergespan` check summary on queued pull requests shows the state
and the reason. Agents never pause, freeze, resume or unfreeze unless the user
asks.

## Console

The operator's MergeSpan console shows the queue, the activity log,
statistics and setup checks. Its URL depends on the deployment, and it needs a
GitHub login with access to the repository. Ask the user when you need it.

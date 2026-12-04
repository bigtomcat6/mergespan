---
name: mergespan-usage
description: How the MergeSpan merge queue behaves in a repository that uses it — the queue and urgent labels, @-mention comment commands, the mergespan check, what removes a pull request from the queue and how to recover. Use when a repository's base branch has .github/mergespan.toml or requires a mergespan status check, or a pull request shows a mergespan check, a mergespan[bot] comment or a queue label. If the user asks to enable MergeSpan on a repository with no MergeSpan gate, use mergespan-setup instead.
license: 0BSD
---

<!-- SPDX-License-Identifier: 0BSD -->

# MergeSpan: how the queue works

MergeSpan is a GitHub App merge queue. It lands one pull request at a time:
it builds a candidate from the latest base branch plus the pull request, runs
the repository's required checks on that candidate, and squash-merges the pull
request only when the candidate passed and nothing moved in the meantime.

To land your own pull request, follow the `mergespan-pr` skill. To set up a
repository that is not gated yet, follow the `mergespan-setup` skill. This
skill is the reference `mergespan-pr` relies on.

## Is MergeSpan in use here?

MergeSpan gates a repository when its base branch has `.github/mergespan.toml`,
or when the base branch's rules require the `mergespan` status check. The file
is optional; the required `mergespan` check is what makes merging go through
the queue. A pull request that has not been queued yet shows no `mergespan`
check, so do not wait for one before deciding.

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
- The file exists: MergeSpan is in use with that explicit configuration. Read
  `queue_label`, `urgent_label`, `required_checks`, `timeout_minutes` and
  `same_repo_only`. If it is invalid, MergeSpan halts instead of falling back;
  report it.
- `git show` says the path does not exist, and the `gh api` output has a line
  that is exactly `mergespan`: MergeSpan is in use without a file. It uses base
  `main`, labels `queue` and `urgent`, a 60-minute timeout and
  `same_repo_only = true`, and verifies every other context in that output on
  the candidate. If `mergespan` is the only context, there is nothing to
  verify and the queue cannot start: the setup is incomplete; fix it with
  `mergespan-setup`.
- The file is absent and `mergespan` is not listed: MergeSpan does not gate
  this repository, even if the App is installed. Follow the repository's
  normal merge process. If the user wants to enable MergeSpan, use
  `mergespan-setup`. If a `mergespan` check or a `mergespan[bot]` comment is
  already on a pull request, someone queued it: leave it to MergeSpan.

The inferred check list comes from rulesets only, never from classic branch
protection. A required check bound to an App other than GitHub Actions makes
inference fail closed, and the queue does not start.

A `queue` label alone proves nothing: other tools use the same label.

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

## Reading the current state

Once a pull request has been queued, MergeSpan keeps one status comment on it,
edited in place as the state changes. The raw comment contains a
machine-readable marker:

```text
<!-- mergespan:status v1 {json} -->
```

The JSON records the current state, a reason code, the pull request head it
applies to, the candidate commit, the failed checks and their URLs, and when
it was last updated. The visible text says the same state for a person. The
`mergespan` check shows the same state in its output title and summary.

Read the raw comment first:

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

The status comment describes MergeSpan's latest attempt. If its head is not the
current pull request head, do not act on that result: the attempt is for an
earlier push.
A completed `mergespan` failure can be left on the same head by an earlier
attempt: when the status says the pull request is queued or being tested, that
failure is stale; wait for the current attempt. A removal whose `updated_at`
predates your last queue action is also from an earlier attempt; do not act on
it.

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
   Success or Failure. The status comment tracks the same state.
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

In these cases MergeSpan removes the `queue` label and records the reason in
the status comment (older versions posted a new comment). Read the status
comment's marker; if it has no marker, read the newest `mergespan[bot]` comment
(legacy). The reasons are:

| Reason | What to do |
| --- | --- |
| The status comment links `<base>@<sha>` where the same required check failed | The PR likely did not cause the failure. Wait for the check to pass on the base branch, then add the configured queue label again. |
| A required check failed on the candidate | Open the linked run. Fix it if your change caused it, push, then add `queue` again. |
| The pull request conflicts with the base | Merge the base into the branch, resolve, push, add `queue` again. |
| Validation exceeded `timeout_minutes` | Find out why the check was slow before queueing again. |
| Someone pushed to the pull request while it was queued | Finish all pushes, then add `queue` again. |

A pull request also leaves the queue when it is closed, converted to draft or
retargeted, or when its `queue` label is removed (by hand or with `dequeue`).
A draft or retargeted pull request that still has the label rejoins on its own
once it is eligible again.

## Paused or frozen queue

The `mergespan` check summary and the status comment on a queued pull request
can say `Queue manually paused: <reason>` (no new candidates, no merges) or
`Queue frozen: <reason>` (candidates are still verified, nothing is merged).
The pull request keeps its place. Do not remove the label or push to get around
it. Wait, and tell the user if it blocks your task.

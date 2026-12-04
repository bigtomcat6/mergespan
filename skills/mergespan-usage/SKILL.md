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
  --jq '.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[] | {context, integration_id}'
```

- Any of these fails (network, permissions, a missing local ref): the answer
  is unknown. A missing `origin/<base>` is not a missing file: resolve the base
  with `gh pr view <number> --json baseRefName`, fetch it, and retry. Report
  failures instead of guessing.
- The file exists: MergeSpan is in use with that explicit configuration. Read
  `queue_label`, `urgent_label`, `required_checks`, `timeout_minutes` and
  `same_repo_only`. If it is invalid, MergeSpan halts instead of falling back;
  report it.
- `git show` says the path does not exist, and the `gh api` output has an entry
  whose `context` is `mergespan`: MergeSpan is in use without a file. It uses
  base `main`, labels `queue` and `urgent`, a 60-minute timeout and
  `same_repo_only = true`, and verifies every other context in that output on
  the candidate. If `mergespan` is the only context, there is nothing to
  verify and the queue cannot start: the setup is incomplete; fix it with
  `mergespan-setup`.
- The file is absent and no entry has `context` `mergespan`: MergeSpan does
  not gate this repository, even if the App is installed. Follow the
  repository's normal merge process. If the user wants to enable MergeSpan,
  use `mergespan-setup`. If a `mergespan` check or a `mergespan[bot]` comment is
  already on a pull request, someone queued it: leave it to MergeSpan.

The `integration_id` on the `mergespan` entry identifies the App that owns the
gate. Status comments and check runs from any other App are not the gate. When
the ID is absent, verify the App from the current check run's `.app`.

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

`state` is the current state, `updated_at` is epoch milliseconds, and the
visible text has the failure links, base evidence and next steps. The
`mergespan` check output mirrors the state.

Verify the App. The base ruleset's `mergespan` entry has an `integration_id`;
when present, require it on the comment (`performed_via_github_app.id`) and the
check run (`.app.id`). When absent, use the current check run's `.app` and its
login. Never match any `[bot]` or a check name alone.

```sh
app_id=$(gh api "repos/{owner}/{repo}/rules/branches/<base>" \
  --jq '[.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[] | select(.context == "mergespan")][0].integration_id')
```

Read the status comment from that App and print the whole body:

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
  not use another App's comment.
- Only when the ruleset has no App ID, use the check run's `login` without
  `[bot]`, or the deployment's login if there is no run (sandbox/Mux:
  `mergespan-nightly[bot]`; self-hosted: its `<slug>[bot]`). Read the latest
  actionable status or removal comment from that exact login, skipping help
  and replies:

```sh
slug=mergespan-nightly   # sandbox/Mux; use the verified App slug
owner=$(gh repo view --json owner --jq .owner.login)
repo=$(gh repo view --json name --jq .name)
gh api graphql -f owner="$owner" -f name="$repo" -F number=<number> -f query='
  query($owner:String!,$name:String!,$number:Int!){
    repository(owner:$owner,name:$name){
      pullRequest(number:$number){
        comments(last:100){nodes{author{login} body createdAt lastEditedAt}}
      }
    }
  }' --jq "(.data.repository.pullRequest.comments.nodes | map(select((.author.login == \"$slug\") or (.author.login == \"$slug[bot]\")) | select((.body | contains(\"<!-- mergespan:status v1 \")) or (.body | contains(\"from the queue because\")))) | sort_by(.lastEditedAt // .createdAt) | last) | .body"
```

The status describes MergeSpan's latest attempt. If its head is not the current
pull request head, do not act on it: the attempt is for an earlier push.
Read the labels with `gh pr view <number> --json labels --jq '.labels[].name'`
and compare `updated_at` with the `queued_at` recorded when the label was
added:

- `updated_at` below `queued_at`: previous attempt; wait for the status to
  update.
- `updated_at` at or above `queued_at`: read the marker's `state`. `queued`
  or `validating` means keep waiting, even if a check still shows the previous
  failure. `removed` means follow the status body's next step. `merged` means
  confirm the PR is `MERGED`. Do not infer removal from an absent label alone.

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
3. The pull request carries a `mergespan` check: Queued while waiting, then
   Validating, then Success or Failure. An idle queue can start directly at
   Validating. The status comment tracks the same state.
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

When MergeSpan removes a pull request, it removes the `queue` label and
records the reason in the status comment. Read that comment from the verified
App; if it has no marker, use the latest actionable comment from the same exact
bot login (skip help and replies). The reasons are:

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

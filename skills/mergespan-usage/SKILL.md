---
name: mergespan-usage
description: How the MergeSpan merge queue behaves in a repository that uses it — the queue and urgent labels, @-mention comment commands, the mergespan check, PR-plus-queue versus queue-only CI, what removes a pull request from the queue and how to recover. Use when a repository's base branch has .github/mergespan.toml or requires a mergespan status check, or a pull request shows a mergespan check, a mergespan[bot] comment or a queue label. If the user asks to enable MergeSpan on a repository with no MergeSpan gate, use mergespan-setup instead.
license: 0BSD
---

<!-- SPDX-License-Identifier: 0BSD -->

# MergeSpan: how the queue works

MergeSpan is a GitHub App merge queue. It lands one pull request at a time.
In the default `pr_and_queue` mode, when the pull request head already contains
the latest base and its required checks are green on that exact head, MergeSpan
can reuse those checks and squash without building a candidate. Otherwise it
builds a candidate from the latest base branch plus the pull request, runs the
required checks on that candidate, and squash-merges only when the tested commit
passed and nothing moved in the meantime. In `queue_only` mode it always builds
a candidate.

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
  `queue_label`, `urgent_label`, `required_checks`, `timeout_minutes`,
  `same_repo_only` and `ci_mode`. If it is invalid, MergeSpan halts instead of
  falling back; report it.
- `git show` says the path does not exist, and the `gh api` output has a line
  that is exactly `mergespan`: MergeSpan is in use without a file. It uses the
  repository's actual default branch as base, labels `queue` and `urgent`, a
  60-minute timeout and `same_repo_only = true`, and verifies every other
  context in that output on the exact pull request head or candidate. If
  `mergespan` is the only context, there is nothing to verify and the queue
  cannot start: the setup is incomplete; fix it with `mergespan-setup`.
- The file is absent and `mergespan` is not listed: MergeSpan does not gate
  this repository, even if the App is installed. Follow the repository's
  normal merge process. If the user wants to enable MergeSpan, use
  `mergespan-setup`. If a `mergespan` check or a `mergespan[bot]` comment is
  already on a pull request, someone queued it: leave it to MergeSpan.

The `integration_id` on the `mergespan` entry identifies the App that owns the
gate. Status comments and check runs from any other App are not the gate. When
the ID is absent, verify the App from the current check run's `.app`.

The inferred check list comes from rulesets only, never from classic branch
protection. A required check bound to an App other than GitHub Actions makes
inference fail closed, and the queue does not start.

A `queue` label alone proves nothing: other tools use the same label.

## CI modes

`ci_mode` in `.github/mergespan.toml` says where the repository's required
checks run. The queue always verifies `required_checks` on the tested commit.

- `pr_and_queue` (the default, and the only fileless mode): required checks
  normally run on same-repository pull requests and again on the candidate.
  When a pull request head already contains the current base and every required
  check has a completed `success` run on that exact head, MergeSpan can reuse
  those checks and merge without a candidate run. Otherwise it builds the
  candidate and verifies the checks there. You get pre-queue feedback from the
  pull request run.
- `queue_only` (explicit file only): required checks run only on the candidate.
  There is no pull request or `main`-push validation and no pre-queue feedback;
  the first result arrives after queueing. A failing candidate occupies the
  queue for one candidate CI run.

Queue-only alignment: `required_checks` must list every candidate check
exactly; the effective `main` required status checks must require only
`mergespan`, pinned to the App, with strict up-to-date off; and the
`mergespan/queue/**` ruleset still restricts candidate refs to the App.
Queue-only cannot be inferred because fileless inference drops `mergespan` and
then has no candidate check left.

Base-failure evidence is best effort. In `pr_and_queue`, a dequeue comment can
link `<base>@<sha>` when the same required check also failed on the base. In
`queue_only` there is normally no base or pull request run, so no link appears;
the comment reports the candidate failure only. Absence of a base link is
expected, not proof that the base is healthy.

Only write `ci_mode` when the running deployment includes it. v0.1.0 and older
reject both values as unknown keys and stop. Releases with configuration
compatibility ignore an unknown top-level key with a warning, so a misspelled
`ci_mode` leaves the default `pr_and_queue`; keep the key exact. The diagnostics
payload lists the ignored field and any close-key suggestion in addition to the
Setup detail. To check support, read the running build's `version` and `commit`
from the diagnostics payload; release notes and tags do not prove what is
deployed. If the running version is unknown, ask the user for the deployed
version and commit or omit `ci_mode` and keep the default.

`min_version` is an optional strict SemVer gate, for example `0.2.0`: the queue
stops if it is invalid or newer than the running release. Add it only when the
running deployment supports `min_version` and the file uses a key introduced in
that release; an aware older build then fails closed instead of ignoring the
key. v0.1.0 and older reject `min_version` itself. Do not infer the deployed
build from release notes.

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

Before adding the label, check the mode. In `pr_and_queue`, wait for the pull
request's own CI first: when the head already contains the current base and all
required checks are green on that exact head, MergeSpan can reuse them without
building a candidate; otherwise it builds one and verifies there. A change that
already fails would block the queue for a candidate run. In
`queue_only`, there is no pull request CI by design: run local checks, finish
pushes, then queue directly. The first CI result comes from the candidate run.

A labelled pull request that is not eligible (draft, fork, wrong base) is not
queued. It joins the queue on its own once the reason is fixed.

Never run `gh pr merge`, with or without `--auto`, on a MergeSpan-enabled
repository: it bypasses verification. Wait for MergeSpan to merge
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

1. In `pr_and_queue`, MergeSpan may reuse green required checks on the exact
   pull request head and squash without creating `mergespan/queue/<number>`;
   otherwise it creates the branch at the current base and pushes the
   candidate (base plus the pull request) to it. Never push to or delete these
   branches; a ruleset normally restricts them to the App.
2. When a candidate is built, the checks listed in `required_checks` run on
   that candidate push. Find the run with `gh run list --branch
   mergespan/queue/<number>`. In `queue_only` these are the only checks; in
   `pr_and_queue` the pull request run is separate feedback. It can be the
   reused result when the head already contains the base, but it is not a
   candidate run. When head checks are reused, no new candidate run appears.
3. The pull request carries a `mergespan` check: Queued, then Validating, then
   Success or Failure. The status comment tracks the same state.
4. When the tested commit passes, MergeSpan re-reads the pull request and the
   base. If neither moved, it squash-merges through the GitHub API and removes
   the candidate branch if one exists. The squash commit title follows the
   repository's squash-merge setting (usually the pull request title, or the
   commit title of a single-commit pull request).
5. If the base moved first, MergeSpan starts the ordinary candidate flow on
   the new base and verifies again. No action is needed.

An `urgent` pull request goes to the front of the waiting queue, directly
behind the active candidate. The candidate that is already being verified
finishes normally, and the urgent pull request is built and verified next.

## What removes a pull request from the queue

When MergeSpan removes a pull request, it removes the `queue` label and
records the reason in the status comment. Read that comment from the verified
App; if it has no marker, use the latest actionable comment from the same exact
bot login (skip help and replies). The reasons are:

| Reason | What to do |
| --- | --- |
| `pr_and_queue` only: the comment links `<base>@<sha>` where the same required check failed | The PR likely did not cause the failure. Wait for the check to pass on the base branch, then add the configured queue label again. In `queue_only` this row does not apply; there is no base run to link. |
| A required check failed on the tested commit (PR head or candidate) | Open the linked run. Fix it if your change caused it, push, then add `queue` again. |
| The pull request conflicts with the base | Merge the base into the branch, resolve, push, add `queue` again. |
| The comment says GitHub refused the candidate merge on workflow-permission grounds | MergeSpan expects the App to already have Workflows read and write, approved by the App owner and accepted by this installation; do not change App settings. On the checked-out pull request branch, check whether it already includes the current base with `git fetch origin && git merge-base --is-ancestor origin/<base> origin/<branch>`. If it is behind, both sides may have edited a workflow file, so the candidate merge would synthesize content that exists in neither parent. As a workaround, run `git fetch origin && git merge origin/<base>`, resolve if needed, push, wait for PR CI in `pr_and_queue`, and add `queue` again. Synchronizing does not fix missing App access. If the head already includes the base, or the refusal returns after synchronizing, ask the user to have a repository administrator check the workflow rules and confirm the installation has the approved Workflows write access and has accepted it. Do not requeue blindly. |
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

A fail-closed safety pause is different: MergeSpan stopped itself after a
critical command failed. The blocked pull request's `mergespan` check is a
failure titled `Queue paused` and names the concrete reason. Every pull
request still in the queue shows a check whose title ends with
`(queue paused)`, and its status comment carries the same reason and a
maintainer instruction. Do not requeue, remove the label, push, or retry the
command. Report the reason and ask a repository maintainer to investigate and
resume the queue. Normal checks and status comments return after the pause is
released.

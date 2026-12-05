# Repository agent notes

This file records repository-specific merge and CI facts. General rules —
commit format, worktree placement, hosted-runner policy — live in the global
agent instructions and are not repeated here.

## Merge flow

- Once the active `main` ruleset requires the `mergespan` check, eligible
  same-repository, non-draft pull requests targeting `main` land through the
  MergeSpan queue. Treat the ruleset as the source of truth, not this note
  alone.
- The queue needs the `ci` check from `.github/workflows/ci.yml` to pass on
  the exact tested commit. In the default `pr_and_queue` mode, when the pull
  request head already contains `main` and `ci` is green on that exact head,
  MergeSpan can reuse it and merge without a candidate run; otherwise it builds
  a candidate and verifies `ci` there. Add the `queue` label
  (`gh pr edit <N> --add-label queue`) or comment `@mergespan queue` only when
  the user or task has authorized landing, the pull request's CI and review
  requirements are met, and every push is done. Use the `mergespan-pr` skill
  when available.
- Do not run `gh pr merge` or enable GitHub auto-merge; only MergeSpan
  squash-merges. Add `urgent` only when the maintainer asks.
- If MergeSpan removes the label, its comment names the
  cause. Fix that, then add the label again. Draft and fork pull requests are
  never queued, and once `main` requires the `mergespan` check there is no
  bypass. If the maintainer asks you to land an outside fork's changes,
  review and copy them to a same-repository branch, then open a separate
  same-repository pull request for MergeSpan instead.
- `.github/mergespan.toml` is absent on purpose: MergeSpan infers the
  candidate checks from the active `main` ruleset. Keep `ci` as the only
  GitHub Actions candidate check unless the ruleset changes.

## CI contract

- `.github/workflows/ci.yml` owns the `ci` check. It runs on pull requests to
  `main` and on the non-creation push to `mergespan/queue/**`
  (`github.event.created == false`). Keep the `ci` job name, both triggers, the
  `github.event.created` concurrency key, and the exact candidate verification:
  the head run is the reusable fast path, and the queue push run remains the
  fallback on the exact candidate SHA.
- `release.yml` publishes from `v*` tags (and its read-only PR/dispatch
  checks); `site.yml` only verifies docs and site changes. Do not widen their
  triggers as part of merge-queue work.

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

- `.github/workflows/ci.yml` owns the single required `ci` check. It runs on
  pull requests to `main` and on the non-creation push to
  `mergespan/queue/**` (`github.event.created == false`). Keep the `ci` job
  name, both triggers, the `github.event.created` concurrency key, and the
  exact candidate verification: the head run is the reusable fast path, and
  the queue push run remains the fallback on the exact candidate SHA.
- The `scope` job classifies the change once (docs, web or full), then the
  independent `lint_test`, `musl_amd64`, `musl_arm64`, `worker` and `web` jobs
  run in parallel. The final `ci` job uses `always()`, the same event/fork
  guard as the source jobs, and explicitly checks every dependency result
  against the expected set: docs skips all builds, web runs dashboard and
  packaging-input checks plus amd64/Worker, full runs everything. Missing,
  unknown, failed, cancelled or unexpectedly skipped results fail `ci`.
- `.github/workflows/ci-cache.yml` is the only cache writer. It runs only on a
  push to `main` and saves the Cargo registry/git cache, the lint/test target
  and the pinned worker-build 0.9.0 binary. Pull-request and queue runs use
  only `actions/cache/restore` through `.github/actions/ci-build`; they must
  never use full `actions/cache` or `actions/cache/save`, even in a public
  repository. Release passes `cache: false` and restores nothing.
- Key/path changes must stay identical between `ci-cache.yml` and the
  `ci-build` restores. The Cargo registry prefix may cross lockfile revisions
  but stays within the same OS/architecture. The target key separates the
  toolchain and lockfile hashes, and its prefix contains the entire toolchain
  hash. The worker-build binary uses an exact key with version, OS/architecture
  and toolchain hash; it has no cross-toolchain fallback. Keep only the three
  approved entries, measure actual usage after merge, and do not add automatic
  deletion. Musl and Worker targets are measured in logs but not cached until
  their restore benefit is established.
- `.github/scripts/check-ci-cache-policy.rb` enforces the three cache/trigger
  rules across every workflow and every `action.yml`/`action.yaml` in the
  repository: no `pull_request_target`, `workflow_run` or `issue_comment`
  triggers; full `actions/cache` and `actions/cache/save` writers only in the
  warmer; and the warmer's exact push-to-main trigger. It inspects structural
  step `uses` fields (not arbitrary nested env/with data), matches cache action
  repository refs case-insensitively, accepts YAML aliases while matching an
  exact `on` key, and fails closed on a malformed, empty or missing warmer.
  Safe restore-only usage is not restricted. The checker and its `.test.sh`
  run only in the required lint job, not in the release/shared `all` path.
- `release.yml` publishes from `v*` tags (and its read-only PR/dispatch
  checks); `site.yml` only verifies docs and site changes. Do not widen their
  triggers as part of merge-queue work, and do not change release semantics,
  events or paths for CI speed work.

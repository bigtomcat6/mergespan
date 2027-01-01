# Comparison

This page compares MergeSpan with Mergify and GitHub's native merge queue. It is written for readers evaluating the options, not for marketing. Where MergeSpan lacks a feature, it says so.

## At a glance

| Capability | MergeSpan | GitHub native merge queue | Mergify |
| --- | --- | --- | --- |
| Squash merge | Yes (only method) | Yes (merge, rebase, squash) | Yes (merge, rebase, squash, fast-forward, merge-batch) |
| Batched / grouped pull requests | **No** | Yes (merge groups) | Yes (configurable batches) |
| Parallel speculative candidates | **No** | Yes (up to the build-concurrency limit) | Yes |
| Multiple target bases in one configuration | **No** (one repository/base; bound to the default branch) | Per repository/branch setup | Multiple queue rules per repository |
| Priority / urgent handling | Binary `urgent` label, manual | Manual jump to the top of the queue | Priority rules |
| Two-step / custom CI | Repository CI only; no queue-injected workflow | `merge_group` CI required | Two-step CI support |
| Pause / freeze from a UI | Yes (console) | Repository rules/settings | Yes (dashboard, CLI, API) |
| Fork pull requests | **Never queued** (`same_repo_only = true`) | Repository setting | Configurable |
| Queue tests open a draft pull request | No, a temporary branch | No, a temporary branch | By default; can be turned off |
| Private repositories | Yes | Organizations on GitHub Enterprise Cloud only | Yes |
| Self-hosting | Yes: Workers, ingress Worker, native systemd/Docker | No | Enterprise Server plan |
| Public hosted service | **No** | Built into GitHub | Yes |
| Price and license | Free, AGPL-3.0-only | Part of the GitHub plan | Commercial, with a free tier |
| Atomic merge guarantee | **No** | No atomic compare-and-swap either | Not claimed here |

## MergeSpan in detail

MergeSpan is deliberately narrower than both alternatives:

- **One queue per repository and base branch.** The queue is bound to the repository's default branch at bootstrap and requires the configuration's `base` to match it at initialization. Multiple target bases in one installation are not supported. A running queue never rebinds; if the default branch is renamed, the queue fails closed until restored.
- **Squash only.** There is no merge-method option. Merge commits, rebase merges, fast-forward merges, and batch merges are not implemented.
- **No batching.** Each queued pull request is verified alone: green required checks on its exact PR head may be reused when that head already contains the current base; otherwise the queue verifies it on its candidate SHA. There is no grouping of multiple pull requests into one candidate or one CI run.
- **No fork pull requests.** The runtime refuses any configuration with `same_repo_only` unset or `false`, so only same-repository heads are admitted.
- **No speculative parallel checks.** The queue serializes: one active validation or candidate at a time. This trades throughput for simplicity and predictable resource use on small queues.
- **No general rule engine.** Labels and comment commands are the only triggers. There are no `pull_request_rules`, path filters, author conditions, review requirements, or merge-protection expressions.
- **Not atomic.** GitHub's merge API does not provide compare-and-swap on the base branch. MergeSpan re-reads the PR and base immediately before merging, and reconciles the squash commit's parent and tree against the tested commit. A concurrent merge can still land first; a mismatch pauses the queue and is never reported as success.
- **No public hosted service.** You run MergeSpan yourself, with your own GitHub App. The instance at `console.mergespan.dev` runs the maintainer's own repositories.
- **Console is read-mostly.** It offers Reconcile, dequeue, urgent, pause, freeze, and resume. It is not a general dashboard for repository automation.

### What MergeSpan does well

- **Commit-pinned checks.** Required checks must be GitHub Actions runs with a completed `success` conclusion on the exact tested commit: the PR head when reused, or candidate C when built. It does not accept neutral, skipped, or stale results.
- **Read-before-write recovery.** Candidate creation, merge, and cleanup start with fresh reads; an interrupted squash is recovered read-first and never retried as a blind PUT.
- **Fail-closed pauses.** A post-merge parent/tree mismatch pauses the queue and comments; it is never reported as success.
- **Low operational surface.** One SQLite database per repository, no external database, no queue analytics pipeline, no paid observability requirement.
- **No external assets.** The console bundles all JS/CSS; it does not load third-party scripts or fonts.

### What MergeSpan deliberately does not claim

- It does not claim atomicity or a CAS primitive.
- It does not claim to replace Mergify's rule engine, batching, or multi-repository workflows.
- It does not claim a public hosted service or a one-click install.
- It does not claim performance numbers. The sandbox record contains measurements for the ingress Worker only, not a general throughput benchmark.

## GitHub's native merge queue

GitHub's native merge queue is built into repository settings and rulesets. It supports merge groups, configurable merge methods (merge, rebase, squash), build concurrency, and "only merge non-failing pull requests" behavior. It is available in public repositories owned by an organization, and in private repositories only on GitHub Enterprise Cloud. It requires CI workflows to trigger on `merge_group`, and it cannot be enabled with branch protection patterns that use wildcard characters.

See GitHub's official documentation:

- [Managing a merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)
- [How merge queues work](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/how-merge-queues-work)

MergeSpan differs in that it is an App and can run on self-hosted infrastructure, but it gives up batching, multiple merge methods, and multiple base branches.

## Mergify

Mergify is a commercial merge-queue and automation service. Its queue supports queue rules, merge methods, batching, priority rules, two-step CI, and parallel checks. It also has a general rule engine for pull-request automation. It can also test one pull request at a time, and can test a queue branch without opening a draft pull request. These capabilities come with a hosted service and configuration surface that MergeSpan does not replicate.

See Mergify's official documentation:

- [Using Queue Rules](https://docs.mergify.com/merge-queue/rules)
- [Merge Strategies](https://docs.mergify.com/merge-queue/merge-strategies/)
- [Mergify documentation home](https://docs.mergify.com/)

MergeSpan's migration guide describes which Mergify concepts map and which must remain in GitHub branch protection or CI: [Migrate from Mergify](migrate-from-mergify.md).

## When to choose what

| Situation | Fit |
| --- | --- |
| You need a self-hosted queue with commit-pinned checks and a small serial workload | MergeSpan |
| You need batches, multiple merge methods, or multi-branch queues | GitHub native or Mergify |
| You need fork pull requests in the queue | GitHub native or Mergify (MergeSpan never queues forks) |
| You want a hosted queue that someone else runs | Mergify or GitHub native |
| You need to avoid a hosted dependency and can run Workers or a Linux process | MergeSpan |
| You need atomic merge semantics | None of the three provide a base compare-and-swap; verify behavior with your own integration test |

## Official sources

- GitHub: [Managing a merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)
- GitHub: [How merge queues work](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/how-merge-queues-work)
- GitHub: [Configuring continuous integration (CI) workflows for merge queues](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/configuring-continuous-integration-ci-workflows-for-merge-queues)
- Mergify: [Using Queue Rules](https://docs.mergify.com/merge-queue/rules)
- Mergify: [Merge Strategies](https://docs.mergify.com/merge-queue/merge-strategies/)
- Mergify: [Queue Setup](https://docs.mergify.com/merge-queue/setup)
- Mergify: [Run CI on a Batch](https://docs.mergify.com/merge-queue/batches/ci) (with or without a draft pull request)
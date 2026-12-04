<img src=".github/mergespan-monogram.png" alt="MergeSpan logo" width="88" height="88">

# MergeSpan v0.1

MergeSpan is a GitHub App merge queue for one repository and one base branch. It builds a candidate commit from the current base plus the pull request, runs the repository's required checks on that exact candidate SHA, and squash-merges only when the candidate is green and the base has not moved.

Configuration is optional. MergeSpan reads `.github/mergespan.toml` from the base commit when it exists; without the file, it infers base `main`, the `queue`/`urgent` labels, a 60-minute timeout, `same_repo_only = true`, and the required candidate checks from the active rulesets on `main`. An invalid file stops initialization instead of falling back. Installing the App on the repository is the enable/cutover action.

Self-hosted only. There is no hosted service and no install button.

## Why a queue

Without a merge queue, a pull request's checks run against an old base. Two pull requests can each be green alone and then fail together. The usual workarounds are strict up-to-date checks, manual serialization, or repeated rebases. A merge queue makes that serialization automatic and evidence-based.

Mergify solves this with queue rules, guard workflows, and bypass actors: its recommended ruleset setup asks for a bypass actor with `exempt` mode on every ruleset that applies to the base or queue branches. That works, but it widens the set of actors who can move a base branch directly, and the guard workflows exist only to keep the bypass narrow. MergeSpan takes the opposite approach:

- The App owns the `mergespan` required check on the pull request head.
- The base branch ruleset has **no bypass actors**.
- The `mergespan/queue/**` ruleset restricts writes to the MergeSpan App; it is branch ownership, not a bypass on the base.
- No guard workflow is needed to enforce the queue gate. The App publishes the check itself, and the required-check rule rejects any merge without it.

The check is not a lock: any actor with write permission can still merge once the check is green, and another App with `checks: write` can create check runs. MergeSpan narrows the bypass surface; it does not claim atomicity. GitHub's merge API has no base compare-and-swap. MergeSpan re-reads the PR, base, and candidate before merging, then reconciles the squash commit's parent and tree; a mismatch pauses the queue and is never reported as success.

## What it does

```mermaid
flowchart LR
    A[PR labelled queue] --> B[Create mergespan/queue/&lt;n&gt; at base A]
    B --> C[Push candidate C = base + PR head]
    C --> D[Required checks on exact candidate SHA]
    D -- fail / timeout --> E[Dequeue, remove label, comment]
    D -- pass --> F[Re-read PR, base, candidate]
    F -- changed --> C
    F -- fresh --> G[Squash merge]
    G -- parent/tree mismatch --> H[Pause queue, comment]
    G -- ok --> I[Delete candidate branch]
```

One active candidate per repository. No batching, no parallel speculative checks, no merge method other than squash, and no fork pull requests. Those are deliberate v0.1 limits, documented in [Comparison](docs/comparison.md).

## Quick start

1. Prepare the base branch before installing the App:
   - Add the verification workflow that runs on `push` to `mergespan/queue/**` and skips the branch-creation push; its jobs are the required candidate checks.
   - Create the `queue` and `urgent` labels (or the labels you will configure).
   - Add a base ruleset requiring a pull request, the `mergespan` check scoped to the MergeSpan App, and every candidate check by its exact name; leave strict up-to-date off and use no bypass actors. Restrict `mergespan/queue/**` to the MergeSpan App.
   - Optionally add `.github/mergespan.toml` to override the inferred defaults:

     ```toml
     base = "main"
     queue_label = "queue"
     urgent_label = "urgent"
     required_checks = ["ci"]
     timeout_minutes = 60
     same_repo_only = true
     ```

     Without the file, the active base ruleset is the source of `required_checks`: MergeSpan takes the exact required status check contexts, excluding its own `mergespan` gate. Rulesets are required for this inference; classic branch protection is not read.
2. Deploy a runtime (Workers or native systemd/Docker) and install the App on the repository only when ready. **Installation enables MergeSpan.** If another queue is active, stop it and clear its labels first; do not install early to stage the App.
3. Open the console and click **Reconcile**. Setup reports whether the effective configuration is explicit or inferred, its source, and the required checks, or a failure with remediation. A confirmed missing file is a supported fileless setup, not "Not enabled".
4. Open a non-draft PR, wait for its own CI, then add the `queue` label or comment `@mergespan queue`.
5. Watch the `mergespan` check until it succeeds.

A freshly installed App can be initialized without waiting for the first webhook: open the console and click **Reconcile**. It reads the explicit configuration or infers it from the base rulesets at the current base commit, then scans queue-labeled pull requests.

Full steps: [Quick Start](docs/quick-start.md).

## Documentation

- [Book landing](docs/README.md)
- [Quick Start](docs/quick-start.md)
- [How It Works](docs/how-it-works.md)
- [Configuration](docs/configuration.md)
- [GitHub App](docs/github-app.md)
- [Self-Hosting](docs/self-hosting.md)
- [Console](docs/console.md)
- [Migrate from Mergify](docs/migrate-from-mergify.md)
- [Comparison](docs/comparison.md)
- [Versions and Upgrades](docs/versions-and-upgrades.md)
- [Sandbox Notes](docs/sandbox-notes.md)

The sandbox deployment record (U1–U3 prerequisites, App permissions/events, repository config, verification workflow, ruleset, secrets, fail-closed behavior, local validation, and the live test scenario) is preserved in [docs/sandbox-notes.md](docs/sandbox-notes.md).

## Build the documentation site

The site is built with mdBook and Python 3:

```sh
./site/build.sh
```

Output is written to `_site/`. The build includes link and Markdown checks.

## Status

v0.1 is early software. Tagged releases and their artifacts are published on the [releases page](https://github.com/bigtomcat6/mergespan/releases). Production Workers deploy only from a stable release tag. Report security problems privately; see [SECURITY.md](SECURITY.md). See [Versions and Upgrades](docs/versions-and-upgrades.md) for the release, upgrade, and rollback policy.

## License

MergeSpan is licensed under AGPL-3.0-only. Deployment templates in `deploy/` are 0BSD. See [LICENSING.md](LICENSING.md).
<img src=".github/mergespan-monogram.png" alt="MergeSpan logo" width="88" height="88">

# MergeSpan v0.1

MergeSpan is a GitHub App merge queue for one repository and one base branch.
When the pull request head already contains the current base and every required check has a completed `success` run on that exact head, the queue (default `pr_and_queue` mode, including fileless) can reuse those checks and squash without building a candidate.
Otherwise, it builds a candidate commit from the current base plus the pull request head, runs the required checks on that exact tested commit, and squash-merges only when the tested commit is green and the base has not moved.
In `queue_only` mode the candidate is always built.

## Get started

- **Hosted:** [https://mergespan.dev](https://mergespan.dev) — log in and install the MergeSpan App on your repository.
- **Self-hosted:** deploy a Cloudflare Worker or the native runtime and install the App yourself; see [Self-Hosting](docs/self-hosting.md).

Installation enables MergeSpan. [Reconcile](docs/console.md#reconcile) initializes a freshly installed repository before the first webhook. Then follow the [Quick Start](docs/quick-start.md).

## Documentation

- [Docs website](https://mergespan.dev/docs/)
- [Repository docs](docs/)
- [Releases](https://github.com/bigtomcat6/mergespan/releases)

## Status and safety

v0.1 is early software. Production Workers deploy only from a stable release tag. Report security problems privately; see [SECURITY.md](SECURITY.md).

## License

MergeSpan is licensed under AGPL-3.0-only. Deployment templates in `deploy/` are 0BSD. See [LICENSING.md](LICENSING.md).
<img src=".github/mergespan-monogram.png" alt="MergeSpan logo" width="88" height="88">

# MergeSpan

MergeSpan is a free, open-source GitHub merge queue that you host yourself. Each repository gets one queue, on its default branch.
When the pull request head already contains the current base and every required check has a completed `success` run on that exact head, the queue (default `pr_and_queue` mode, including fileless) can reuse those checks and squash without building a candidate.
Otherwise, it builds a candidate commit from the current base plus the pull request head, runs the required checks on that exact tested commit, and squash-merges only when the tested commit is green and the base has not moved.
In `queue_only` mode the candidate is always built.

## Get started

1. Run MergeSpan as a Cloudflare Worker or a Linux process, with your own GitHub App: [Self-Hosting](docs/self-hosting.md).
2. Prepare a repository, install your App on it and queue a pull request: [Quick Start](docs/quick-start.md). Installing the App enables the queue.

There is no public hosted service. The instance at `console.mergespan.dev` and the GitHub App named `mergespan` run the maintainer's own repositories.

## Documentation

- [Docs website](https://mergespan.dev/docs/)
- [Repository docs](docs/)
- [Releases](https://github.com/bigtomcat6/mergespan/releases)

## Status and safety

MergeSpan is early software. Run a stable [release](https://github.com/bigtomcat6/mergespan/releases) in production, never a release candidate. Report security problems privately; see [SECURITY.md](SECURITY.md).

## License

MergeSpan is licensed under AGPL-3.0-only. Deployment templates in `deploy/` are 0BSD. See [LICENSING.md](LICENSING.md).
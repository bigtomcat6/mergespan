<img src=".github/mergespan-monogram.png" alt="MergeSpan logo" width="88" height="88">

# MergeSpan v0.1

MergeSpan is a GitHub App merge queue for one repository and one base branch. It builds a candidate commit from the current base plus the pull request, runs the repository's required checks on that exact candidate SHA, and squash-merges only when the candidate is green and the base has not moved.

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
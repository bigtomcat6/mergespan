# Cloudflare runtime

Follow the [root README](../../README.md) for the App, repository ruleset, deployment, secrets, and local checks. Run `worker-build --release` from this directory; `wrangler.toml` references its `build/worker/shim.mjs` entry point.

`POST /webhook` forwards only authenticated hints to the private `REPOSITORY` binding. One SQLite-backed DO per repository ID atomically stores delivery receipts with the coordinator snapshot and its outbox. Each alarm executes at most one work item, with a hard cap of 45 GitHub requests. Reconciliation checks the complete open and labeled list and reads missing tracked PRs individually. A repository is first discovered by a supported webhook; `/health` is only a liveness probe.

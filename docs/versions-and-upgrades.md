# Versions and Upgrades

## Release status

Check the [tags page](https://github.com/bigtomcat6/mergespan/tags) and the [releases page](https://github.com/bigtomcat6/mergespan/releases) for the current list, or run `git ls-remote --tags origin` and `gh release list`. Until a release tag exists, non-production deployments may pin a specific commit SHA and record the version and commit reported by the console diagnostics page. Both `mergespan-prod` and `mergespan-prod-ingress` must wait for a release tag. The tag-driven release workflow is present on `main`; the first published tag will be the first release. This tree's workspace version is `0.1.0`; a release tag for this tree must be `v0.1.0`.

This documentation describes the code at `main`. It does not invent version numbers or release dates beyond the workspace version checked into this tree.

## Version and build identity

The release version has one source of truth: `[workspace.package] version` in the root `Cargo.toml`. Every crate and runtime inherits it with `version.workspace = true`, so the native binary, Worker and dashboard report the same version. Diagnostics also report the full Git commit compiled into the build.

`crates/engine/build.rs` resolves the repository's actual `HEAD` at compile time and embeds the full commit; `crates/engine/src/build_info.rs` exposes it as `GIT_COMMIT` and the workspace version as `VERSION`. The commit is `unknown` when the workspace is not the Git top-level or has no Git metadata. Both the native runtime and the Worker depend on this crate, so one build script gives both artifacts the same identity. `GET /health` remains a liveness-only response and does not carry version or commit data.

## Release procedure

1. Change `[workspace.package] version` with a normal pull request. Use a `0.x` minor bump for any breaking Durable Object storage or configuration-format change. Run `cargo check --workspace` without `--locked` to refresh `Cargo.lock`, review the lockfile diff to confirm only workspace package versions changed, then commit the updated lockfile with the pull request.
2. Merge the pull request to `main` with the repository's squash-merge policy.
3. From a clean local `main` that contains the squash commit, manually tag that commit and push it:

   ```sh
   git fetch origin --tags
   git switch main
   git pull --ff-only origin main
   git tag -a vX.Y.Z -m "MergeSpan vX.Y.Z"
   git push origin vX.Y.Z
   ```

   Lightweight tags are also peeled correctly, but the repository convention is an annotated release tag. The tag must be `v` plus the exact workspace version, and its peeled commit must be on `origin/main`.

4. The tag push runs [`.github/workflows/release.yml`](https://github.com/bigtomcat6/mergespan/blob/main/.github/workflows/release.yml). It runs the same [`.github/actions/ci-build`](https://github.com/bigtomcat6/mergespan/blob/main/.github/actions/ci-build/action.yml) source used by CI (the same cache, toolchain, fmt, clippy, test, JS, wasm, static-ELF and Worker-budget steps), builds both static Linux binaries and the Worker, packages all artifacts, verifies the six release assets, and only then publishes them with generated notes. It does not deploy anything.

Published tags are immutable by policy: never move or delete a `vX.Y.Z` tag after it is published. The publish job refreshes refs with the job token and revalidates the tag immediately before `gh release create --verify-tag`, but GitHub offers no atomic tag-to-commit lock here, and this workflow does not depend on a repository ruleset or change repository settings. The refresh uses the job token only for that one fetch, creates no new secret, and persists no credential. That is a best-effort close-to-publish check, not an atomic immutability guarantee. If a tag was moved or deleted, or a release must be retried after its assets were published, publish a new version and tag; do not reuse the old one. Re-running the workflow for an unchanged tag is only for a failed run before publication.

A manual `workflow_dispatch` is a dry run: it validates the current `main` version and HEAD (or an optional existing tag input), runs all checks, builds and verifies the artifacts, and skips the publish job:

```sh
gh workflow run release.yml --ref main
# Optional: dry-run an existing tag instead of the current main commit
gh workflow run release.yml --ref main -f tag=vX.Y.Z
```

The workflow must be on the default `main` branch before its dispatch entry is generally available.

## Release artifacts and verification

Release assets are exactly six files:

- `mergespan-linux-amd64` and `mergespan-linux-arm64` — static ELF64 binaries.
- `mergespan-worker-<version>.tar.gz` — the built Worker package.
- one `.sha256` file for each of the three artifacts.

Choose the Worker tarball for Cloudflare and the matching `mergespan-linux-*` binary for a native systemd or Docker deployment. The three artifacts and their checksums are the complete release asset set.

The Worker package contains `build/index.js`, `build/index_bg.wasm`, `build/package.json`, `build/worker/shim.mjs`, the complete `web/` dashboard asset directory, a `README.md`, and a generated `wrangler.toml` copied from `runtimes/cloudflare/wrangler.toml` with its `[build]` table removed and `[assets] directory` set to `web`. It is a deployment artifact, not a source tree: it has no `crates/`, `runtimes/`, `Cargo.toml`, `Cargo.lock` or CI files. Extract it and deploy it with the pinned Wrangler CLI; do not run `cargo` or `worker-build` inside it.

The release workflow verifies the published artifact set before publishing:

- The asset set is exactly the six names above, with no extras, and every file is non-empty.
- Each `.sha256` file names its matching artifact and passes `sha256sum -c --strict`.
- Both Linux binaries are ELF64 and contain no `PT_INTERP` or `DT_NEEDED` entries.
- The Worker archive contains the required build and web files, has no source-tree directories or files, and its `wrangler.toml` has the correct entry point, assets directory, and no `[build]` command.
- The validated full commit is embedded in both Linux binaries, the Worker wasm, and the package `README.md`.

The native binaries are the same artifacts used by systemd or the distroless Dockerfile in [deploy/README.md](https://github.com/bigtomcat6/mergespan/blob/main/deploy/README.md). After downloading an asset set, verify it with the matching `.sha256` files before deploying.

## Deploy a tagged release (Worker)

The two Wrangler configurations each define a default and a production Worker:

| Directory | Default (top level) | Production (`-e production`) |
| --- | --- | --- |
| `runtimes/cloudflare` | `mergespan` | `mergespan-prod` |
| `runtimes/cloudflare-ingress` | `mergespan-ingress` | `mergespan-prod-ingress`, bound to `mergespan-prod` |

The default Workers follow `main`. Deploy them from a normal `main` branch with a plain `wrangler deploy`. Only the production Workers are release targets, and they are deployed only from a tagged `vX.Y.Z` commit, never from `main` and never from an untagged commit. The production Workers have their own Durable Object namespace and SQLite storage; the first production deploy creates new storage and does not read or migrate the default Worker's data.

Configure the production bindings before the first production deploy. Do not reuse the default/dev App's values:

- Plain vars: set the production `GITHUB_APP_ID` and, for dashboard login, `GITHUB_APP_CLIENT_ID` in `[env.production.vars]` in `runtimes/cloudflare/wrangler.toml`. They are not secrets. A plain `wrangler deploy` deletes Worker vars that are not in the configuration, so if you manage these in the Cloudflare dashboard instead, add `--keep-vars` to every production deploy.
- Worker secrets, entered at Wrangler prompts:

  ```sh
  cd runtimes/cloudflare
  wrangler secret put GITHUB_APP_PRIVATE_KEY -e production
  wrangler secret put GITHUB_WEBHOOK_SECRET -e production
  wrangler secret put GITHUB_APP_CLIENT_SECRET -e production
  wrangler secret put SESSION_SECRET -e production
  ```

- Ingress secret: only `GITHUB_WEBHOOK_SECRET`, with the same value as `mergespan-prod`'s webhook secret (not the dev Worker's):

  ```sh
  cd runtimes/cloudflare-ingress
  wrangler secret put GITHUB_WEBHOOK_SECRET -e production
  ```

The dashboard-related vars and secrets are optional: without them pages still serve, but auth/API answer 503. The production GitHub App's callback is `https://<mergespan-prod host>/auth/callback`; its webhook URL is the production ingress `/webhook` or, as a fallback, `mergespan-prod`'s `/webhook`.

Deploy from a clean tagged worktree so the generated build identity is the tag commit:

```sh
git fetch origin --tags
git switch --detach vX.Y.Z

cd runtimes/cloudflare
wrangler deploy -e production --tag vX.Y.Z --message "MergeSpan vX.Y.Z"

# Deploy the ingress only after the production Worker. It has no build step.
cd ../cloudflare-ingress
wrangler deploy -e production --tag vX.Y.Z --message "MergeSpan ingress vX.Y.Z"
```

Alternatively, extract the verified Worker package (which has no build step) and deploy its production environment. The artifact version is the plain workspace version; unlike the tag, it has no leading `v`:

```sh
tar -xzf mergespan-worker-X.Y.Z.tar.gz
cd mergespan-worker-X.Y.Z
```

Set the production `GITHUB_APP_ID` and, for dashboard login, `GITHUB_APP_CLIENT_ID` in `[env.production.vars]` in the extracted `wrangler.toml` (they are plain vars, not secrets). If you set them in the Cloudflare dashboard instead, add `--keep-vars` to the deploy command so Wrangler does not delete them.

```sh
wrangler deploy --dry-run -e production   # validate without uploading
wrangler deploy -e production --tag vX.Y.Z --message "MergeSpan vX.Y.Z"
```

`wrangler deploy` selects the target from the checked-in configuration and `-e`; without `-e production` it targets the default `mergespan` Worker. Never omit the environment for a production release. `--tag` and `--message` attach Worker Version metadata only; they do not select a Worker, change routing, bypass rules or make `wrangler deploy` idempotent. The source `[build]` command still runs `worker-build --release` from the tagged source; the extracted package has no build command. Verify the pinned CLI supports these flags before relying on them: Wrangler 4.169.1 documents both for `wrangler deploy`.

For native deployments, replace the binary or rebuild the container using the matching `mergespan-linux-*` artifact from the same tag.

## Storage schema

The durable coordinator state uses an explicit schema version:

```rust
pub const SCHEMA_VERSION: u32 = 1;
```

(`crates/engine/src/coordinator.rs`)

On load, `Coordinator::from_state` rejects any checkpoint whose `schema` field does not equal `SCHEMA_VERSION`:

```rust
if state.schema != SCHEMA_VERSION {
    return Err(StateError::Schema {
        found: state.schema,
        expected: SCHEMA_VERSION,
    });
}
```

There is no automatic migration between schema versions in v0.1. A future version that bumps `SCHEMA_VERSION` will need either:

- a documented manual migration path (export/import), or
- an in-place migration function added to `from_state`.

Neither exists today. **Upgrading across a schema-version bump without a published migration procedure will make existing checkpoints unreadable.** Back up the SQLite database (Worker DO storage or native `repos/repo-*.sqlite3`) before upgrading.

### Native runtime startup refusal

The native runtime refuses to start if it finds an unexpected legacy database file outside the per-repository layout:

- `<data-dir>/mergespan.sqlite3` (legacy single-database layout)
- orphaned SQLite sidecars in `repos/` without a matching repository database

It never adopts, overwrites, or migrates these files. This is a deliberate safety measure; see `runtimes/native/src/service.rs` for the exact checks.

### Store migrations (idempotent column additions)

`SqlStore::open` applies idempotent schema migrations via `MIGRATION_COLUMNS` (`crates/engine/src/store.rs`). These are additive column additions only; they do not change semantics or drop data. They run on every open and are safe to re-run.

## Upgrade procedure

These steps apply whether you deploy a verified release asset or, for a non-production target, a pinned commit. Because there is no automatic schema migration in v0.1:

1. **Back up** the durable state:
   - Cloudflare Worker: export the Durable Object's SQLite storage or rely on Cloudflare's backup policy.
   - Native: copy `<data-dir>/repos/*.sqlite3` and `-wal`/`-shm` files while the process is stopped.
2. **Stop** the runtime.
3. **Deploy** the new binary, Worker bundle, or verified release asset.
4. **Start** the runtime.
5. **Verify** with one non-draft pull request and the console diagnostics page. Confirm the reported version and commit match the artifact you deployed.
6. **Keep the backup** until you have observed at least one successful merge cycle.

If the new version introduces a `SCHEMA_VERSION` bump and no migration procedure is documented, **do not upgrade**. Wait for the migration guide.

## Downgrade and rollback

Roll back code by redeploying the previous clean tag:

```sh
git switch --detach vA.B.C
cd runtimes/cloudflare
wrangler deploy -e production --tag vA.B.C --message "rollback to MergeSpan vA.B.C"
```

For the production ingress, run `wrangler deploy -e production` in `runtimes/cloudflare-ingress` after the production Worker. Roll back the default `mergespan`/`mergespan-ingress` Workers with a plain `wrangler deploy` from the chosen `main` commit.

For native deployments, replace the binary or rebuild the container using the earlier `mergespan-linux-*` artifact. `wrangler rollback [version-id]` restores a previous Worker version, but neither rollback path reverts Durable Object SQLite storage or a deployed storage migration. MergeSpan state, deduplication records and the outbox stay at the newer format. Check code/storage compatibility before rolling back a release that changed Durable Object storage or configuration formats; restore data separately if the older code cannot read the newer storage.

Downgrading to an older version that expects a lower `SCHEMA_VERSION` will fail on load with `StateError::Schema`. There is no downgrade path in v0.1. If you must downgrade across a schema version, restore from backup.

For `0.x` releases, treat any breaking Durable Object storage or configuration-format change as a minor bump, and state the incompatibility explicitly in the release notes. `--generate-notes` derives notes from merged pull request titles and will not explain a storage or configuration incompatibility by itself.

## What changes between versions

Across releases, expect changes in these areas to require attention:

- **Configuration keys**: the parser uses `deny_unknown_fields`. Adding a key in a newer version means older versions reject the config. Removing a key means newer versions use the default.
- **App permissions / events**: the console setup checks validate against the documented set. A permission change requires updating both the App settings and the documentation.
- **Candidate branch naming**: fixed at `mergespan/queue/<number>`. A change would break rulesets and verification workflows.
- **Check name**: fixed at `mergespan`. A change would break required-check configurations and branch protection.
- **Webhook hint shape**: the ingress Worker and Rust ingress share a wire contract. Changes require coordinated updates to both.
- **Console API routes**: `/api/v1/*` routes are versioned by prefix. Breaking changes would require a new major version or a compatibility layer.

## Source map

| Concern | File |
| --- | --- |
| Workspace version | `Cargo.toml` (`[workspace.package] version`) |
| Build identity | `crates/engine/build.rs`, `crates/engine/src/build_info.rs` |
| Schema version constant | `crates/engine/src/coordinator.rs` (`SCHEMA_VERSION`) |
| Schema validation on load | `crates/engine/src/coordinator.rs` (`Coordinator::from_state`) |
| Store migrations | `crates/engine/src/store.rs` (`MIGRATION_COLUMNS`, `SqlStore::open`) |
| Native startup refusal | `runtimes/native/src/service.rs` |
| Release workflow | `.github/workflows/release.yml` |
| Shared CI/release checks | `.github/actions/ci-build/action.yml` |
| Release helpers | `.github/scripts/check-release-tag.sh`, `fetch-origin.sh`, `package-worker.sh`, `verify-release-assets.sh` |
| Diagnostics build fields | `crates/engine/src/dashboard/service.rs`, `crates/engine/src/dashboard/model.rs` |

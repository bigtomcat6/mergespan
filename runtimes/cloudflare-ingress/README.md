# MergeSpan ingress-only Worker (A2 trial)

This directory is the host configuration for an **optional** second Worker.
It is a reversible code trial, not a deployment or a reroute. The existing
`runtimes/cloudflare` Worker remains the default, unchanged, and keeps serving
the App's `/webhook`.

## What it is

- Built from the existing `mergespan-runtime-cloudflare` crate with
  `--features ingress-only`; there is no new Rust crate and no root workspace
  change.
- The artifact contains only `GET /health`, `POST /webhook`, the bounded raw
  body reader, GitHub HMAC verification/parser, `HintEnvelope::from_webhook`,
  `Signal::from_hint`, `InternalSigner`, and the signed
  `POST /internal/notify` call. The Durable Object class, SQLite store,
  GitHub orchestration, and RSA/WebCrypto signing are compiled out.
- Status codes, body cap, ping/unsupported/ignore/no-op behavior, and the
  signed internal contract are the same code as the default Worker.
- The ingress Worker needs only `GITHUB_WEBHOOK_SECRET` (same value as the
  existing Worker). It must not receive the App private key.

## Cross-script Durable Object binding

```toml
[[durable_objects.bindings]]
name = "REPOSITORY"
class_name = "RepositoryObject"
script_name = "mergespan"
```

The target is the existing `mergespan` / `RepositoryObject` class and its
existing namespace. There is deliberately no `[[migrations]]` here: this
script defines no class and creates no storage. The numeric repository ID is
still the exact u64 decimal object name, and the Durable Object re-verifies the
internal HMAC and owns delivery deduplication.

## Build and deploy (private Free trial)

Prerequisites: the existing Worker is deployed on the same account, and
`worker-build` 0.9.0 is installed.

```sh
cd runtimes/cloudflare-ingress
wrangler secret put GITHUB_WEBHOOK_SECRET   # same value, entered at the prompt
wrangler deploy
curl -fsS "https://<ingress-host>/health"
```

`wrangler deploy` runs `build.sh`, which builds the feature into `build/`.
There is no custom domain, route, or migration. The generated `workers.dev`
URL is unlisted; do not add it to the App or a public route.

Rollback: delete this Worker and leave the existing Worker and App webhook
unchanged. No DO data or migration is involved.

## Trial status

- **Not deployed by this change.** The GitHub App webhook still points at the
  existing Worker. Switching it is a separate, approved rollout step.
- No local wall-clock comparison of this Rust split against an older artifact is
  evidence of a per-request CPU improvement; there is **no** live Free-plan CPU
  claim yet.
- The Durable Object alarm transport emits one non-secret structured marker
  only when the App-JWT installation-token response passes the GitHub client's
  acceptance checks:

  ```json
  {"event":"installation_token","result":"ok"}
  ```

  A failed exchange emits no marker.

  Exact path: `runtimes/cloudflare/src/token_marker.rs` is called from
  `FetchTransport::send` in
  `runtimes/cloudflare/src/runtime/orchestration.rs`; it goes through
  `mergespan_engine::platform::log` to the console sink (`worker::console_log!`).
  Observe it with the existing Free-plan tail, without enabling traces:

  ```sh
  npx --yes wrangler@4.169.0 tail mergespan --format json \
    | jq -r '.logs[]?.message | if type == "array" then join(" ") else . end' \
    | grep -E '"event":"(installation_token|outbox_result|poll_result)"'
  ```

  `wrangler tail --format json` escapes the console line as a JSON string inside
  each event, so grepping the outer text never matches; `jq -r` decodes the
  nested string first. The filter then reads the raw in-memory line and emits
  only matching lines, with no headers or payloads.

  The F1 `outbox_result` / `poll_result` records remain the command-level
  proof; the marker proves the exchange, not that the rest of the connection
  or alarm succeeded. It also fires on a work-free alarm that exchanged its
  App JWT successfully. No headers, tokens, or bodies are persisted.
- No generic logging system, quota, backstop, or paid observability was added.

## Local validation

```sh
# From the repository root.
cargo check --locked -p mergespan-runtime-cloudflare --target wasm32-unknown-unknown
cargo check --locked -p mergespan-runtime-cloudflare --features ingress-only --target wasm32-unknown-unknown
cargo test --locked --workspace
```

The split artifact is built with `sh build.sh` and can be compared with the
default Worker built from `runtimes/cloudflare` with
`worker-build --release`. Both artifacts are local; nothing is published.

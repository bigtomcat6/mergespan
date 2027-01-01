# MergeSpan ingress-only Worker

This directory is the host configuration for an **optional** second Worker
that receives GitHub webhooks in front of the default `runtimes/cloudflare`
Worker. The sandbox App's webhook URL points here. The default Worker keeps
its own `/webhook` as the fallback.

## What it is

- The Wrangler entry is `src/index.mjs`: a zero-npm JavaScript ES module with
  only `GET /health` and `POST /webhook`.
- It verifies the raw-body GitHub HMAC with WebCrypto, parses the signed
  delivery into the same versionless `HintEnvelope` as the Rust ingress, skips
  deliveries whose `Signal::from_hint` is `None`, and forwards only the hint to
  the existing repository Durable Object.
- The artifact contains no Durable Object class, SQLite store, GitHub
  orchestration, RSA signing, or dashboard route. It uses only the Workers
  runtime globals (`crypto.subtle`, `TextEncoder`, `Request`, `Response`,
  `Headers`); there is no npm install, lockfile, or build command.
- It replaced an earlier Rust/Wasm ingress build, which exceeded 10 ms CPU on
  fresh isolates. That build has been removed; the Rust webhook handler now
  exists only inside the default Worker.
- The ingress Worker needs only `GITHUB_WEBHOOK_SECRET` (same value as the
  existing Worker). If the existing Worker sets `ALLOWED_OWNERS`, set the same
  value here too. It must not receive the App private key or
  `SESSION_SECRET`.

## Wire contract

- `GET /health` returns the same JSON and `no-store` / `nosniff` headers as the
  Rust runtime.
- `POST /webhook` keeps the Rust order: missing signature (401), missing event
  (400), missing delivery (400), missing secret (500), bounded body (413/400),
  signature verification (401), parse (400), ping (200 `pong`), filtered or
  unsupported event (202), Durable Object 2xx (202), DO failure (502).
- The body is read incrementally and stopped at 1 MiB; `Content-Length` is
  checked first but cannot bypass the stream cap.
- `X-Hub-Signature-256` is `sha256=<64 hex>`; the prefix comparison is
  case-insensitive and the HMAC is over the exact raw body bytes.
- Parsing mirrors the Rust webhook models: required repository and installation
  for non-ping events, GitHub SHA-1/SHA-256 object IDs, ref/action/delivery
  byte limits, Rust defaults (`false`/empty vectors/absent options) versus
  `null` rejection for non-optional fields, and unknown check statuses or
  conclusions mapped to `"unknown"`. Fields that are parsed but not emitted
  (for example `check_run.details_url` and `workflow_run.path`) are still type
  and Unicode checked. The JS entry uses one `JSON.parse` of the verified bytes
  and then validates the used fields' shape and type; it does not re-scan raw
  lexemes.
- `installation` (`action: deleted`) and `installation_repositories`
  (`action: removed`) are modeled. They fan out one hint per explicit
  repository in the signed payload, cap the fan-out at 100 with
  `data.truncated: true`, and never route `repositories_added` or any other
  installation action. An empty list is a 202 with no Durable Object call.
  The per-repository receipt id is `<delivery>:<repository_id>`, so a replay of
  the same delivery remains idempotent per object.

- Invalid UTF-8 is still a 400. A single leading UTF-8 BOM is stripped by the
  default `TextDecoder` behavior before `JSON.parse`; `serde_json` rejects a
  BOM. This is a deliberate JS-only loosening.
- Decoded strings follow Rust's `String` invariant: every string in a modeled
  field must be well-formed UTF-16, so an unpaired surrogate escape is a 400
  before any Durable Object call, and a valid surrogate pair passes through
  unchanged. This includes modeled fields that are not emitted. Unknown fields
  are never traversed and are not Unicode-checked, matching serde's ignored
  values; the top-level best-effort `label.name` treats an ill-formed value as
  a fallback rather than a 400, as described below.
- Duplicate object keys follow `JSON.parse` last-value-wins semantics, including
  modeled fields and the top-level `label`/`name` used for enrichment. Rust's
  serde-derived structs reject a duplicated modeled field instead, so this is a
  deliberate JS-only loosening. Duplicate unknown keys remain ignored.
- A modeled `u64` accepts any JSON number that `JSON.parse` resolves to a
  non-negative safe integer. Equivalent spellings such as `1.0` or a
  representable exponent form are therefore accepted and used as the same
  integer; fractional, negative, non-number, or unsafe values are still 400.
  `JSON.parse` is also the syntax authority, so it does not impose
  serde_json's 128-level nesting limit.
- **Safe-integer divergence:** Rust accepts the full `u64` range. JavaScript
  requires `Number.isSafeInteger` for every modeled `u64` before it reaches
  routing or the hint wire. A signed payload with a value above
  `2^53 - 1` is a 400 here even though the Rust ingress would accept it.
- The hint shape matches the production Rust ingress exactly:
  `HintEnvelope::from_webhook` output followed by `with_verified_label` over
  the same verified bytes. A signed `pull_request` delivery with action
  `labeled` or `unlabeled` and a top-level `label.name` (or Serde's one-field
  sequence form `"label": ["queue"]`) that is nonempty after Rust `str::trim`
  becomes `kind: "pull_request_label"` carrying `number`,
  `head_sha`, the exact untrimmed `changed_label`, and the verified
  `sender_login` when present. Missing, null, wrong-typed, or ill-formed
  Unicode labels keep the ordinary `kind: "pull_request"` hint, matching the
  best-effort Rust parse; a duplicated `label` or `name` now follows the JS
  last-value-wins rule instead of Rust serde's fallback. The trim check uses
  Rust's Unicode whitespace set, not JavaScript `trim`.
- The webhook verification key import and the internal signing key derivation
  are cached per isolate for the current `GITHUB_WEBHOOK_SECRET` value. A
  rotated secret replaces the cache entry, concurrent cold calls share one
  import/derive, and a transient WebCrypto rejection is evicted so the next
  delivery retries. The internal key is derived only when a verified delivery
  routes to the Durable Object; invalid and ignored deliveries never derive it.
- The internal call is byte-for-byte the Rust contract: HMAC key
  `SHA-256("mergespan/internal/key/v1\0" || secret)`, canonical string
  `mergespan/internal/v1\n<milliseconds>\nPOST\n/internal/notify\n<hex sha256(body)>`,
  headers `x-mergespan-internal-timestamp` and
  `x-mergespan-internal-signature`, and the compact hint JSON in Rust field
  order. No header, body, key, signature, or delivery ID is logged.
- The Durable Object name is exactly `String(repository_id)` and the target is
  `https://internal/internal/notify` through the `REPOSITORY` binding.

## Cross-script Durable Object binding

```toml
[[durable_objects.bindings]]
name = "REPOSITORY"
class_name = "RepositoryObject"
script_name = "mergespan"
```

The target is the existing `mergespan` / `RepositoryObject` class and its
existing namespace. There is deliberately no `[[migrations]]` here: this
script defines no class and creates no storage, and the Durable Object
re-verifies the internal HMAC and owns delivery deduplication.

## Build and deploy

Prerequisites: the existing Worker is deployed on the same account, and
Wrangler 4.169.0 (or the installed pinned CLI) is available.

```sh
cd runtimes/cloudflare-ingress
wrangler secret put GITHUB_WEBHOOK_SECRET   # same value, entered at the prompt
wrangler deploy
curl -fsS "https://<ingress-host>/health"
```

There is no build step for the JS entry. No custom domain, route, or migration
is created. The App's webhook URL is `https://<ingress-host>/webhook` on the
generated `workers.dev` host; do not add a route or custom domain.

Rollback: point the App's webhook URL back at the default Worker's `/webhook`,
then this Worker can be deleted. No DO data or migration is involved.

## Status

- Deployed for the sandbox App. Live Free-plan CPU, all deliveries 202 and no
  1102 in any run:
  - J2 (225 deliveries): per-event p95 3–4 ms, max 6 ms, including the first
    request after deployment.
  - V2 (2026-12-01, 100 `issue_comment` commands plus 100 non-queue label
    events as a control): p95 about 5.4 ms, max 9.1 ms. With deliveries
    spaced out, both groups measured p95 about 6.4 ms (comment 6.435 ms,
    control 6.410 ms), so the tail comes from the platform, not from one
    event path. An earlier 20-comment burst had one 12.4 ms sample, also
    without a 1102.
- Acceptance for ingress changes: no 1102 errors, and the changed event path is
  not slower than a control group of other events measured in the same run. A
  fixed p95/max line is not used, because spaced-out traffic alone puts every
  event type near 6.4 ms p95.
- Known risk: comment commands have no reconcile backstop. If an
  `issue_comment` delivery fails with 1102, GitHub does not retry it and the
  command is lost; the commenter sees no 👍 and has to post it again. Other
  events are recovered by the Durable Object's 60 s reconcile.
- The Durable Object alarm transport emits one non-secret structured marker
  only when the App-JWT installation-token response passes the GitHub client's
  acceptance checks:

  ```json
  {"event":"installation_token","result":"ok"}
  ```

  A failed exchange emits no marker. It is observable with the existing
  Free-plan tail, without enabling traces:

  ```sh
  npx --yes wrangler@4.169.0 tail mergespan --format json \
    | jq -r '.logs[]?.message | if type == "array" then join(" ") else . end' \
    | grep -E '"event":"(installation_token|outbox_result|poll_result)"'
  ```

  The F1 `outbox_result` / `poll_result` records remain the command-level
  proof; the marker proves the exchange, not that the rest of the connection
  or alarm succeeded. No headers, tokens, or bodies are persisted.
- No generic logging system, quota, backstop, or paid observability was added.

## Local validation

```sh
# From the repository root.
node --test runtimes/cloudflare-ingress/test/webhook.test.mjs
cargo test --locked -p mergespan-runtime-cloudflare --test ingress_vectors
```

Both tests read the same vectors in
`runtimes/cloudflare-ingress/test/vectors/webhook.json` and the existing
`crates/github/tests/fixtures`. The Rust test calls the production
`ingress::verified_hint` helper in `runtimes/cloudflare/src/ingress.rs` — the
same decode, `with_verified_label`, and `Signal::from_hint` filter that
`handle_webhook` calls — plus `InternalSigner`; the Node test exercises the
actual JS handler and captured Durable Object call.

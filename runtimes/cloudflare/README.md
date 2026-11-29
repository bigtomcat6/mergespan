# Cloudflare runtime

Follow the [root README](../../README.md) for the App, repository ruleset, deployment, secrets, and local checks. Run `worker-build --release` from this directory; `wrangler.toml` references its `build/worker/shim.mjs` entry point.

`GET /health` and `POST /webhook` keep their exact old behavior. The default
Worker also hosts the dashboard: Workers Static Assets stores `web/` and owns
the SPA fallback, while `/auth/*` and `/api/v1/*` run the runtime-neutral
dashboard service. Only after a valid session and a fresh GitHub collaborator-permission
check does the Worker send a signed `/internal/dashboard` request to the
repository's DO; the DO re-verifies the HMAC, the numeric repository identity
and the operation's minimum permission. The optional ingress-only Worker does
not expose any dashboard route.

Dashboard bindings: `GITHUB_APP_CLIENT_ID` (plain var),
`GITHUB_APP_CLIENT_SECRET` (secret) and `SESSION_SECRET` (secret, >=32 bytes);
the OAuth callback is `https://<host>/auth/callback`. The Worker and the
repository DO derive the internal dashboard relay key from `SESSION_SECRET`
with the purpose label `mergespan/dashboard-do/v1`; the webhook secret is only
used for `/webhook` and `/internal/notify`, and the ingress-only Worker never
receives `SESSION_SECRET`. The App uses only its mandatory Metadata repository
permission (read), not Administration. `wrangler deploy` requires task B's
`web/` directory; `worker-build` does not.

Repository discovery uses at most 30 outgoing GitHub calls per page and
reserves 10 for the backend summaries (40 total, below the Workers Free
50-subrequest limit). Denied candidates count against the same budget. When
work remains, `GET /api/v1/repos` returns a same-origin relative
`Link: </api/v1/repos?cursor=...>; rel="next"` with a signed, expiring,
user-bound cursor; the JSON body stays the section-3 `RepoSummary[]` array.

`[assets]` sets `run_worker_first = true` and a `binding = "ASSETS"` so every
page/asset response can carry the section-6 CSP, nosniff and referrer headers
that Cloudflare does not attach when it serves an asset directly. This costs a
small amount of Worker CPU per static request. If direct edge serving is
preferred later, add a `web/_headers` file with the same policy and switch
`run_worker_first` back to the `/api`, `/auth`, `/health` and `/webhook`
prefixes.

`POST /webhook` forwards only authenticated hints to the private `REPOSITORY` binding. One SQLite-backed DO per repository ID atomically stores delivery receipts with the coordinator snapshot and its outbox. Each alarm executes at most one work item, with a hard cap of 45 GitHub requests. Reconciliation checks the complete open and labeled list and reads missing tracked PRs individually. A repository is first discovered by a supported webhook; `/health` is only a liveness probe.

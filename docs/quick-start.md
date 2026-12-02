# Quick Start

This guide takes one repository from a fresh GitHub App and runtime to a queued pull request. It is written to be delegated verbally: run the steps in order. No webhook delivery is required at any point; **Reconcile** initializes a repository with zero config history and zero deliveries.

## 1. Deploy the runtime, configure the App, and install it

1. Create the GitHub App with the permissions and event subscriptions in [GitHub App](github-app.md). Set its webhook URL to `https://<worker-host>/webhook` (active, JSON) and use the same secret as `GITHUB_WEBHOOK_SECRET`.
2. Deploy the runtime from [Self-Hosting](self-hosting.md). For the default Cloudflare Worker set:
   - `GITHUB_APP_ID` as a plain var;
   - `GITHUB_APP_PRIVATE_KEY` and `GITHUB_WEBHOOK_SECRET` as secrets;
   - the console OAuth bindings below.
3. Install the App on exactly the one target repository.

For the console, the Worker needs `GITHUB_APP_CLIENT_ID` (plain var), `GITHUB_APP_CLIENT_SECRET` (secret), and `SESSION_SECRET` (secret, at least 32 bytes). The OAuth callback is `https://<host>/auth/callback`. The native runtime uses `dashboard_origin`, `app_client_id`, `app_client_secret_file`, and `session_secret_file` (or the default credential paths); see [Self-Hosting](self-hosting.md).

Immediate errors at this stage:

- `GET /health` is not 200: the runtime is not reachable; fix deployment before continuing.
- `/auth/*` or `/api/v1/*` returns 503: the dashboard OAuth bindings are absent. Pages still serve, but sign-in and the API do not.
- After sign-in, `NotFound` means the App is not installed on the repository or the signed-in user is not a collaborator.
- Sign in as a collaborator with repository **write** or **admin**. `write` can Reconcile, dequeue, urgent, pause, and freeze; `read` can inspect but cannot mutate. GitHub `maintain` maps to admin and `triage` maps to write.

Do not wait for a first webhook. A new installation with no deliveries is a supported starting state.

## 2. Sign in and inspect the initial setup

Open the console, sign in, and open the repository page. The setup evidence is on the repository's **Diagnostics** page (also reachable from the setup banner).

If `.github/mergespan.toml` is confirmed missing on the base branch, the repository selector shows **Not enabled**. The setup panel shows the same status and instructions instead of the full checklist. Follow step 3 to enable MergeSpan.

For other setup results, Diagnostics shows the full checklist. Before setup is complete, you may see:

- `app_permissions` and `app_events`: **passed** when the App matches [GitHub App](github-app.md).
- `repository_config`: **failed** if the file exists but is invalid, or **unknown** if the console cannot confirm the base branch or read the file.
- `config_loaded`: **unknown** because no durable coordinator snapshot exists yet.
- `delivery_health`: **unknown** with zero delivery attempts. This is not a failure and does not block initialization.
- `base_rules`: **failed** until the ruleset in step 3 is applied.
- `base_bypass` and `queue_branch_rules`: may be **restricted** because MergeSpan does not request Administration read; confirm those rules manually. A restricted result is not a failed setup.

The summary is **Failed** if any check failed, **Unknown** while evidence is missing, or **Restricted** if all readable checks passed but some need repository administrator confirmation. A fully green summary is not expected before the first candidate.

## 3. Add the configuration, candidate CI, labels, and rulesets

### 3.1 Add the verification workflow to the base branch

The workflow must run on `push` to `mergespan/queue/**` and skip the branch-creation push. A `pull_request` trigger alone does not verify the candidate. Use the exact shape in [Configuration → Verification workflow requirements](configuration.md#verification-workflow-requirements); the required check names are the caller-prefixed job names, for example `verify / fast`.

Merge the workflow to the base branch before queueing. The candidate is built from the base commit, so a workflow that exists only on a pull request head is not the base's verification contract.

### 3.2 Add `.github/mergespan.toml` to the base branch

```toml
base = "main"
queue_label = "queue"
urgent_label = "urgent"
required_checks = ["ci"]
timeout_minutes = 60
same_repo_only = true
```

`required_checks` is mandatory and has no default. Omitting the key is a TOML parse error containing ``missing field `required_checks` ``; writing `required_checks = []` is a validation error: ``invalid mergespan.toml: `required_checks` must list at least one check``. `same_repo_only` must be `true`; the parser default is `false` and the runtime rejects it with `SameRepoOnlyRequired`. Merge the file to the base branch; it is read from the exact base commit, never from a branch name or the pull request head.

### 3.3 Create the configured labels

MergeSpan does not create labels. Create the names from the config (the defaults are `queue` and `urgent`), or reuse existing labels with those exact names:

```sh
gh label create queue --description "MergeSpan queue" --color 0E8A16
gh label create urgent --description "MergeSpan urgent" --color D93F0B
```

If a label already exists, keep it; do not create a duplicate. Adding a label that does not exist is rejected by GitHub and no queue entry is created.

### 3.4 Configure squash and rulesets

- Repository settings: allow **squash only** (disable merge commits and rebase if you want the UI to enforce it).
- Base branch ruleset: require a pull request, require the `mergespan` status check scoped to the MergeSpan App, leave strict up-to-date **off**, and use no bypass actors.
- `mergespan/queue/**` ruleset: restrict creations, updates, and deletions to the MergeSpan App, with no human bypass.

See [Sandbox Notes → Ruleset](sandbox-notes.md#ruleset--sandbox-only) for the exact shape. Recheck setup after these changes. Expected now: `repository_config` **passed** with ``Base `main` configuration is valid: N required check(s), same_repo_only=true.``; `base_rules` **passed**; `config_loaded` still **unknown** until Reconcile; `required_checks_observed` may remain **unknown** until GitHub has check-run evidence; `delivery_health` remains **unknown** with zero deliveries.

## 4. Reconcile and verify the configuration loaded

On the repository page click **Reconcile** (write permission required). The click is asynchronous: the request is persisted first and the API returns accepted (HTTP 202); it does not mean initialization finished. On a later slice or alarm the runtime reads the base commit and `.github/mergespan.toml`, creates the coordinator, and scans queue-labeled pull requests. If a reconcile is already running or a merge is unresolved, the request waits; a failed pass is retried on a backoff and the Diagnostics page records the last result and next run.

Wait until Diagnostics shows a completed reconcile and `config_loaded` is **passed** with ``Loaded configuration: base `main`, N required check(s), same_repo_only=true.`` A 202 alone is not proof that the config loaded.

Immediate errors at this stage:

- Any non-Reconcile write before initialization: HTTP 409 with `MergeSpan has not received any events for this repository yet. Try Reconcile first.`
- Reconcile while the queue is safety-blocked: HTTP 409; resolve the safety pause first (resume requires admin).
- Read-only session: HTTP 403; sign in with write or admin.
- `repository_config` failed: Reconcile cannot initialize. Fix the file on the base branch, then click Reconcile again. The setup diagnostic is the actionable evidence; `config_loaded` stays unknown.

Before labeling the test pull request, confirm the queue is empty: no `queue`/`urgent` labels and no active candidate.

## 5. Queue one test pull request and read the result

1. Open a non-draft pull request from this repository targeting the configured base. Wait for its own CI to pass.
2. Add the `queue` label (`gh pr edit <number> --add-label queue`), or comment `@mergespan queue`.
3. Watch the `mergespan` check and the console. A green `mergespan` check is not, by itself, proof that a squash happened: the App can publish the gate as **Success** with `Candidate verified; authorizing the guarded squash` before the final freshness reads and merge. Confirm both:
   - GitHub shows the pull request **merged** with a merge commit; and
   - the console shows the **Merged** event with the merge SHA and post-merge evidence (or a post-merge mismatch pause).
4. Only after that confirmation, clean up your local branch. If the check is **Failure** or the label was removed, read the newest `mergespan[bot]` comment; common reasons are in [How It Works → What removes a pull request](how-it-works.md#what-removes-a-pull-request-from-the-queue).

If the check is green but GitHub still shows the pull request open, wait and inspect the console; do not merge it yourself or re-add the label.

## Next steps

- [How It Works](how-it-works.md) — the full pipeline, failure surfaces, and recovery.
- [Configuration](configuration.md) — every key, type, default, and exact error.
- [GitHub App](github-app.md) — permissions and event subscriptions.
- [Console](console.md) — diagnostics, manual controls, and Reconcile.

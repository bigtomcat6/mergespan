# Full CI B sandbox setup

This is the operator checklist for the dedicated sandboxes used by
`.github/workflows/sandbox-e2e.yml`. It is intentionally separate from the
nightly harness: the harness never installs an App, creates a repository, or
writes a repository setting.

Do not reuse the development Worker, App `5961926`, an existing sandbox, a
repository that holds production secrets, or any runner host. Create new
repositories, a new App and a separate sandbox Worker.

## 1. Decide the allowlist

`config/sandboxes.tsv` is the only write allowlist. Its default entries are:

```
primary    bigtomcat6/mergespan-sandbox-e2e-primary    public
coldstart  bigtomcat6/mergespan-sandbox-e2e-coldstart public
infer      bigtomcat6/mergespan-sandbox-e2e-infer     public
noinfer    bigtomcat6/mergespan-sandbox-e2e-noinfer   private
```

If the owner/names must change, change this file in a reviewed commit first.
Do not add a wildcard. The harness refuses any repository not in this file.

## 2. Create the four dedicated repositories (operator, before setup)

The setup script does **not** create repositories, empty repositories, or a
first `main` through the ref API. Create each repository yourself with the
visibility above and make the first `main` commit contain the dedicated marker:

```text
.sandbox-e2e/config.json
{"role":"<primary|coldstart|infer|noinfer>","harness":"full-ci-b","schema":1}
```

The first commit may also contain the rest of the fixture tree from
`full-ci-b/fixtures/github/` (the `sandbox-verify*.yml` workflows,
`.sandbox-e2e/check.sh`, `.sandbox-e2e/README.md`, and for primary/coldstart
`.github/mergespan.toml`). Any fixture file that is still missing can be added
later by the setup script, but only after it has proven the repository's exact
owner/name, visibility, default branch `main` and dedicated marker. It never
creates a repository, initializes an empty one, or creates `main`.

## 3. Preview and apply fixtures

The setup script takes an admin-scoped `GH_TOKEN`, never the E2E token. Preview
is the default and writes nothing. Every stage re-validates the repository
before its first write, including the ruleset stage. Applying rulesets requires
**Administration: write** on the targeted sandboxes for this separate setup token.

```sh
export GH_TOKEN=...        # admin token for the sandbox owner
bash full-ci-b/bin/setup-sandbox.sh                       # preview, stage=all
bash full-ci-b/bin/setup-sandbox.sh --stage fixtures --apply
bash full-ci-b/bin/setup-sandbox.sh --stage rulesets --apply --role primary,infer,noinfer
```

There is no `repos` stage. The script refuses a missing repository, a different
`full_name`, a non-`main` default branch, a changed visibility, an archived
repository, a missing marker, or a marker whose role differs. It checks Contents
at the captured `main` SHA for every selected sandbox before writing any fixtures.
Only a confirmed GitHub 404 means a path is missing; other errors or malformed
responses stop setup. It adds those files by fast-forward only; it never
rewrites an existing file, creates `main`, deletes a repository, or forces a ref.

## 4. Create the sandbox GitHub App

Create a **new** App for the sandboxes (not the development App):

- Webhook URL: `https://<dedicated-sandbox-worker-host>/webhook`
- Webhook secret: a new random value, stored only in the sandbox Worker.
- Permissions:
  - Metadata: read
  - Contents: read & write
  - Pull requests: read & write
  - Issues: read & write
  - Checks: read & write
  - Actions: read & write
  - No Administration, Members, or organization permissions.
- Events: `push`, `pull_request`, `check_run`, `check_suite`, `workflow_run`,
  `issue_comment`.
- Install it on exactly the four sandboxes. For `coldstart`, do not install it
  until step 8 has created the prepared PR.

Record the App's numeric id as `SANDBOX_E2E_APP_ID`. Never install this App on
`bigtomcat6/mergespan` or any other repository.

## 5. Standard rulesets

Each sandbox gets the two checked-in standard rulesets. Apply them with the
App id after the App exists (the fixtures stage is independent of this):

- `sandbox-e2e main`: pull request required, squash is the only allowed merge
  method, the App's `mergespan` gate is required, strict status checks off.
  For `infer`, it additionally requires the Actions-bound
  `sandbox-verify / fast` so fileless inference succeeds. For `noinfer` it has
  no usable check on purpose.
- `sandbox-e2e queue branches`: active on `refs/heads/mergespan/queue/**` with
  deletion/non-fast-forward/creation/update rules and exactly one bypass actor,
  this App, with `bypass_mode: always`.

The setup script refuses to overwrite a drifted ruleset. Nightly runs only read
these; they never write them. The `noinfer` main ruleset is the negative half
of S7 and must remain unusable.

The `noinfer` repository is private: its owner needs a GitHub plan that supports
rulesets on private repositories (GitHub Pro, Team, or Enterprise Cloud, as
applicable). Verify ruleset availability before onboarding. This feature gate
is separate from the Actions minutes and billing prerequisite below.

## 6. Separate sandbox Worker, DO namespace and credentials

Deploy a **separate** runtime for the sandboxes. This repository's checked-in
`runtimes/cloudflare/wrangler.toml` names the development Worker
(`mergespan`); never run a plain `wrangler deploy` from that directory for the
sandbox. A plain deploy targets the existing development Worker.

Instead, prepare a separate Wrangler configuration (not part of this change)
with:

- a distinct Worker name, for example `mergespan-sandbox-e2e` (and a distinct
  ingress name if the optional ingress is used);
- its own Durable Object binding/namespace and migrations. A different Worker
  script name gives the same class its own Durable Object namespace and SQLite
  storage; it must not bind to, or share storage with, the development Worker's
  namespace;
- only the sandbox App's id, private key and webhook secret as secrets.

Deploy it yourself with the dedicated config (for example
`wrangler deploy --config <sandbox-wrangler.toml>`). This harness does not
deploy, and the review environment must not deploy it. Never repoint the
development App or reuse its private key.

## 7. MergeSpan repository settings and environment authorization

The sandbox operator configures `bigtomcat6/mergespan` before onboarding the
token. In **Settings → Environments → `full-ci-sandbox-e2e`**, use **Selected
branches and tags** with one **Branch** rule for the exact default branch name
(no wildcard) and **no Tag rules**. Verify the policy is active before adding
the Environment secret. Required reviewers are optional and also gate
scheduled runs. If the current plan/visibility does not support Environment
secrets **and** deployment branch/tag restrictions, leave the trial disabled
and do not onboard the token until both are available. The workflow's full-ref
condition is defense in depth, not an authorization boundary.

After verifying the policy, the sandbox operator runs:

```sh
gh secret set SANDBOX_E2E_GH_TOKEN --env full-ci-sandbox-e2e --repo bigtomcat6/mergespan
gh variable set SANDBOX_E2E_APP_ID --repo bigtomcat6/mergespan --body "$SANDBOX_E2E_APP_ID"
gh variable set SANDBOX_E2E_ENABLED --repo bigtomcat6/mergespan --body false
```

`SANDBOX_E2E_GH_TOKEN` is issued by you. Use a fine-grained token limited to the
four sandboxes: Contents, Pull requests and Issues read/write, Checks read,
Actions read/write (dispatch for the smoke), Administration read (ruleset
baseline) and Metadata read. It must not have Administration write, Workflows
write, Secrets, Variables or Environments write, and it must not be the
development App or a classic `repo`-scoped token. The preflight only proves the
access it needs on the dedicated allowlist; it does not probe the public/main
repository or read `/user`, so least privilege remains your responsibility.

Do not create a same-name repository secret or other unprotected fallback;
other workflow refs could read it. If such a secret was previously configured,
the operator must remove it and rotate the token before onboarding. Leave
`SANDBOX_E2E_ENABLED` unset or `false` by default.

### Private Actions billing prerequisite

The `noinfer` sandbox is private. GitHub Actions on private repositories
consumes the account's included minutes and requires working billing/quota. If
private Actions cannot run, S7's noinfer half cannot be observed and must be
reported `not_configured`, never green. Public sandboxes still need Actions
enabled but not private-repo minutes.

## 8. One-time S1 cold start

S1 must not be run nightly and must not reuse a repository whose Cloudflare
state has already initialized.

1. With the App **not installed** on `coldstart`:
   ```sh
   export GH_TOKEN=<sandbox-only token>   # a token scoped to the sandboxes
   export SANDBOX_E2E_APP_ID=<app id>
   bash full-ci-b/bin/prepare-coldstart.sh
   ```
   It creates one unlabeled PR whose body carries the run marker, and prints
   the run id, the state directory and a base64 `coldstart_state`.
2. Install the App on only `coldstart`.
3. Apply the coldstart rulesets:
   ```sh
   bash full-ci-b/bin/setup-sandbox.sh --stage rulesets --apply --role coldstart
   ```
4. Run the one-time suite. Locally:
   ```sh
   FULL_CI_B_RUN_ID=<printed run id> \
   FULL_CI_STATE_DIR=<printed state dir> \
   bash full-ci-b/bin/run-suite.sh coldstart
   ```
   In the workflow, dispatch `suite=coldstart`, `run_id=<printed run id>` and
   `coldstart_state=<printed base64>`. Before the suite, the workflow's
   `register-coldstart.sh` proves the exact allowlist repo, PR head
   repository/ref/SHA, base `main`, run marker and branch SHA, then registers
   the objects for cleanup. If identity cannot be proven it registers nothing
   and fails the step.
5. The first business event is the `queue` label added by the scenario; the PR
   must merge with the recorded parent/tree. Absence of Cloudflare coordinator
   state is not directly readable from GitHub, so that limitation stays a
   caveat. Reusing the repository for another cold start is not supported.

## 9. First manual run and hosted-runner smoke

Keep the schedule disabled (`SANDBOX_E2E_ENABLED=false`). Dispatch the workflow
manually from the default branch only and select suites in this order:

1. `smoke` — must succeed on a runner named `GitHub Actions ...`.
2. `primary` — S2–S8 must pass or explain themselves. S8 additionally requires
   the single App status comment contract in `README.md`; without it S8 is a
   real product failure, not `not_configured`.
3. `s7` — infer merges; noinfer shows no candidate/gate/merge. Unless a
   dedicated, redacted Worker delivery record is present in the run state, S7
   is `not_configured`; absence of a candidate is never a green refusal.
4. `coldstart` — only after step 8.

Only after those pass, set `SANDBOX_E2E_ENABLED=true`. The nightly run is still
not a required check; it is a trial health signal.

## 10. S7 worker evidence contract

S7 only treats a refusal as verified when the run state contains
`s7-noinfer-delivery.json`, produced by the dedicated sandbox environment or
its log export, with redacted correlation fields:

```json
{
  "repo": "bigtomcat6/mergespan-sandbox-e2e-noinfer",
  "number": 123,
  "delivery_id": "non-secret id",
  "head_sha": "40-hex PR head",
  "action": "labeled",
  "outcome": "refused",
  "reason": "no inferable required check"
}
```

No token, cookie, headers, payload body or arbitrary URL is accepted or read.
If this file is absent or does not match the run's repo/PR/head, S7 reports
`not_configured`. No producer is supplied for hosted runs, so hosted/nightly
S7 rejection remains unverified and is never counted as a pass.

## 11. Follow-up options (not part of this PR)

- **Docker/native public webhook**: expose the native runtime through TLS (a
  tunnel or reverse proxy), point a separate sandbox App at it, and keep the
  key/webhook secret in credential files. The current CI host has no Docker
  daemon.
- Promotion of S2/S3 to a hard gate is a later decision; this workflow is not
  a required check and is not referenced by ci.yml or release.yml.

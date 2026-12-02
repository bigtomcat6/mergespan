# Configuration

MergeSpan reads `.github/mergespan.toml` from the **exact base commit** at initialization and whenever it reloads the file. The configuration is never read from a branch name or the pull request head; the file is fetched with `?ref=<base_sha>`. A missing or invalid configuration is a hard stop: the coordinator never falls back to defaults.

The parser uses `deny_unknown_fields`. Any key not listed below produces a parse error.

## Keys

| Key | Type | Default | Required | Notes |
| --- | --- | --- | --- | --- |
| `base` | string | `"main"` | no | Branch candidates are built from and merged into. v0.1 bootstraps from `main`; the config must declare `base = "main"` at first initialization. A different base is rejected with `ConfigMismatch`. |
| `queue_label` | string | `"queue"` | no | Label that enqueues a pull request. Must not be empty. Must differ from `urgent_label`. |
| `urgent_label` | string | `"urgent"` | no | Label that moves a pull request to the front and preempts the active candidate. Must not be empty. Must differ from `queue_label`. |
| `required_checks` | array[string] | — | **yes** | No default. Omitting the key is a TOML `missing field` parse error; `[]` passes parsing but fails validation with "must list at least one check". Exact GitHub Actions check run names, matched by name, source `GitHubActions`, and exact candidate SHA. Must not contain empty strings or duplicates. |
| `timeout_minutes` | integer | `60` | no | Maximum time to wait for all required checks on a candidate. Must be `> 0`. Expressed in minutes; the runtime multiplies by 60,000 ms with saturation. |
| `same_repo_only` | boolean | `false` (parser) / **required `true` by runtime** | no (parser) / **yes (runtime)** | When `true`, only pull requests whose head branch lives in this repository are queued. The v0.1 runtime rejects any config with `false` or omitted (`SameRepoOnlyRequired`). Must be set to `true` explicitly. |

## Example

```toml
base = "main"
queue_label = "queue"
urgent_label = "urgent"
required_checks = [
  "ci / fast",
  "ci / integration",
]
timeout_minutes = 60
same_repo_only = true
```

## Exact errors (from `Config::from_toml` and `Config::validate`)

| Trigger | Error message (user-facing) |
| --- | --- |
| Unknown key in TOML | ``invalid mergespan.toml: unknown field <key>, expected one of base, queue_label, urgent_label, required_checks, timeout_minutes, same_repo_only`` |
| `base` empty or whitespace | ``invalid mergespan.toml: `base` must not be empty`` |
| `queue_label` empty or whitespace | ``invalid mergespan.toml: `queue_label` must not be empty`` |
| `urgent_label` empty or whitespace | ``invalid mergespan.toml: `urgent_label` must not be empty`` |
| `queue_label == urgent_label` | ``invalid mergespan.toml: `queue_label` and `urgent_label` must differ`` |
| `required_checks` omitted | TOML parse error containing ``missing field `required_checks` ``; this happens before validation |
| `required_checks = []` | ``invalid mergespan.toml: `required_checks` must list at least one check`` |
| `required_checks` contains empty string | ``invalid mergespan.toml: `required_checks` must not contain an empty name`` |
| `required_checks` contains duplicate | ``invalid mergespan.toml: `required_checks` contains `<name>` more than once`` |
| `timeout_minutes == 0` | ``invalid mergespan.toml: `timeout_minutes` must be greater than zero`` |

## Runtime bootstrap constraints (additional to parser validation)

| Condition | Error code | Where |
| --- | --- | --- |
| `config.base != base_ref` (the branch read during bootstrap) | `ConfigMismatch { declared, expected }` | `QueueSession::load` |
| `same_repo_only != true` | `SameRepoOnlyRequired` | `QueueSession::load` |
| `.github/mergespan.toml` not found at base commit | `ConfigMissing` | `QueueSession::load` |
| File is not valid UTF-8 | `Invalid("mergespan.toml is not valid UTF-8")` | `load_config_at` |
| File parse error (above) | propagated from `Config::from_toml` | `load_config_at` |

The console setup check `repository_config` reports a fixed diagnostic rather than the parser's full error text (`crates/engine/src/dashboard/setup.rs:515-525`, `837-864`):

- missing file: `.github/mergespan.toml on the base branch cannot be used: the file is missing on the base branch.`
- invalid or incomplete file: `.github/mergespan.toml on the base branch cannot be used: configuration is missing fields or is invalid.`
- parser default left unchanged: ``same_repo_only is false on base `main`; MergeSpan requires true.``

`config_loaded` stays UNKNOWN until a durable coordinator snapshot exists; a failed connect leaves the file diagnostic as the actionable evidence.

A configuration change while a candidate is active is **deferred**: the old configuration stays effective until the candidate finishes (cleanup completes). The platform keeps the matching `QueueSession` until `Coordinator::apply_pending_config` returns the new configuration, then rebuilds its session before the next alarm work (`crates/engine/src/coordinator.rs:1575`, `crates/engine/src/durable.rs:535`). The live reload path used before candidate creation only offers a changed file when its `base` equals the session's base branch; a different `base` is not adopted and that attempt fails as `Stale("Baseline configuration changed")` (`crates/engine/src/orchestration.rs:420-438`). A running v0.1 queue cannot be retargeted in place: bootstrap is fixed to `main` (`QueueSession::load` with `DEFAULT_BASE`), so a different `base` is a `ConfigMismatch`, not a live reload.

## Verification workflow requirements

The `required_checks` names are **caller-prefix qualified** check run names from the push suite that runs on `mergespan/queue/**`. For example, if the reusable workflow is called `verify` and its jobs are `fast` and `integration`, the required names are `verify / fast` and `verify / integration`.

The workflow must run on `push` to `mergespan/queue/**` with `github.event.created == false`:

```yaml
on:
  push:
    branches: ["mergespan/queue/**"]
  pull_request:
    branches: [main]
concurrency:
  group: verify-pr-${{ github.ref }}-${{ github.event.created }}
  cancel-in-progress: true
jobs:
  verify:
    name: verify
    if: >-
      (github.event_name == 'push' &&
       github.event.created == false &&
       startsWith(github.ref, 'refs/heads/mergespan/queue/')) ||
      (github.event_name == 'pull_request' &&
       github.event.pull_request.head.repo.full_name == github.repository)
    uses: ./.github/workflows/verify.yml
```

Only the candidate push C (`created == false`) produces the required check runs. A same-repository pull request run is also allowed; fork pull requests are skipped because their head repository differs. See [Sandbox Notes](sandbox-notes.md#verification-workflow) for the exact workflow used in the sandbox deployment.

## Source map

| Function | File |
| --- | --- |
| `Config::from_toml` / `Config::validate` | `crates/core/src/config.rs` |
| `QueueSession::load` / `load_config_at` | `crates/engine/src/queue_api.rs` |
| `Coordinator::on_config` / `install_config` | `crates/engine/src/coordinator.rs` |
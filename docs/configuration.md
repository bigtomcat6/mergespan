# Configuration

MergeSpan's repository configuration is optional. It reads `.github/mergespan.toml` from the **exact base commit** at initialization and whenever it reloads the configuration, using `?ref=<base_sha>`. The file is never read from a branch name or the pull request head.

The precedence is strict:

1. **Explicit file wins.** If `.github/mergespan.toml` exists at the base commit, every value comes from that file.
2. **Confirmed absence is inferred.** If the file is confirmed absent at the base commit, MergeSpan uses conservative defaults and infers the required candidate checks from the active branch rulesets on the repository's actual default branch.
3. **Invalid file halts.** If the file exists but a known key has an invalid type or value, a required field is missing, or `min_version` cannot be satisfied, initialization stops. MergeSpan never falls back to inference or defaults for an invalid file; fix the file and ask a repository admin to re-run Reconcile (see [Console](console.md#reconcile)). Unrecognized top-level keys are not invalid; they are ignored with warnings (see [Compatibility](#compatibility-and-warnings)).

A 404 for the file is the only result that selects inference. A failed read, an unresolved ref, or an unreadable ruleset is unknown, not proof that the file is absent.

## Inferred configuration (no file)

With no `.github/mergespan.toml` on the base commit, MergeSpan uses:

| Setting | Inferred value |
| --- | --- |
| `base` | The repository's actual default branch (discovered with the installation token) |
| `queue_label` | `queue` |
| `urgent_label` | `urgent` |
| `timeout_minutes` | `60` |
| `same_repo_only` | `true` |
| `required_checks` | Exact required status check contexts from the active branch rulesets on that default branch, excluding the MergeSpan `mergespan` gate. |
| `ci_mode` | `pr_and_queue` |

`required_checks` inference works as follows:

1. MergeSpan reads the effective branch rules for the bound base branch (the repository's actual default at bootstrap), which layer every active ruleset that applies to the branch. It does not read classic branch protection, request Administration permission, or change any repository permission.
2. It collects the exact `context` of each required status check across those rulesets, deduplicated. It does not guess, glob, or strip caller prefixes.
3. It excludes the `mergespan` check that MergeSpan itself publishes on the pull request head. That gate is not a candidate check and can never pass on candidate C.
4. Unbound contexts are treated as GitHub Actions check runs; contexts bound to GitHub Actions are kept the same way. They must pass from GitHub Actions on the exact tested commit: PR head B when the queue reuses current-head checks, or candidate C when it builds one. Another source cannot satisfy them.
5. Inference **fails closed** if the rules cannot be read or interpreted, if no required-status-check rule applies, if no useful check remains, or if a required check is explicitly bound to an App other than GitHub Actions (MergeSpan matches only GitHub Actions check runs). The setup check reports the failure and remediation; MergeSpan does not queue with an empty or partial check list.

Fileless inference uses the repository's actual default branch and the default `pr_and_queue` mode. To use custom labels, a different timeout, an explicit check list, or queue-only CI, add `.github/mergespan.toml` to the base branch. An explicit file is an override, not a requirement. `queue_only` is explicit-file only: the base rules it needs require only the `mergespan` gate, which inference discards, so a fileless repository has no candidate check list to infer.

## Keys (explicit file)

Every key listed below is validated. An unrecognized top-level key is ignored and reported as a warning instead of failing the file; see [Compatibility](#compatibility-and-warnings).

| Key | Type | Default | Required | Notes |
| --- | --- | --- | --- | --- |
| `base` | string | repository default branch | no | Branch candidates are built from and merged into. Bootstrap discovers the repository's actual default branch. When omitted, `base` resolves to it; when present it must equal it, otherwise initialization fails with `ConfigMismatch`. A running queue never rebinds. |
| `queue_label` | string | `"queue"` | no | Label that enqueues a pull request. Must not be empty. Must differ from `urgent_label`. |
| `urgent_label` | string | `"urgent"` | no | Label that moves a pull request to the front and preempts the active candidate. Must not be empty. Must differ from `queue_label`. |
| `required_checks` | array[string] | — | **yes in an explicit file** | No default in an explicit file: omitting the key is a TOML `missing field` parse error; `[]` passes parsing but fails validation with "must list at least one check". In a fileless repository this list is inferred instead. Exact GitHub Actions check run names, matched by name, source `GitHubActions`, and the exact tested SHA (PR head B on the reuse path or candidate C). Must not contain empty strings or duplicates. |
| `ci_mode` | string | `"pr_and_queue"` | no | Where the repository runs its required checks. `pr_and_queue` (default) means they may also run on same-repository pull requests; when the PR head already contains the current base, completed successful head checks can be reused instead of building a candidate. `queue_only` means they run only on the candidate push and the candidate is always built. Values are case-sensitive. `queue_only` requires an explicit `required_checks` list and aligned base rules; see [CI modes](#ci-modes). It cannot be inferred. |
| `min_version` | string (strict SemVer) | — | no | Minimum running MergeSpan version, for example `"0.2.0"`. It is checked against the build that parses the file. Invalid syntax and a version newer than the running build fail closed. SemVer build metadata does not affect the comparison. Parse-time only; it is not part of the stored queue configuration. |
| `timeout_minutes` | integer | `60` | no | Maximum time to wait for all required checks on a candidate, when one is built. Must be `> 0`. Expressed in minutes; the runtime multiplies by 60,000 ms with saturation. |
| `same_repo_only` | boolean | `false` (parser) / **required `true` by runtime** | no (parser) / **yes (runtime)** | When `true`, only pull requests whose head branch lives in this repository are queued. The v0.1 runtime rejects any explicit config with `false` or omitted (`SameRepoOnlyRequired`). Inference sets it to `true`. |

## Compatibility and warnings

Unknown top-level keys are ignored for forward compatibility. They do not set a value, override a default, or make the file invalid. Each one is reported as a warning so a misspelled key does not silently leave its intended setting unset.

- The Setup `repository_config` check stays **passed** for an otherwise valid file and appends `Ignored unknown setting(s): ... They do not change queue policy.` to its detail. The setup evidence is returned by `GET /api/v1/repos/<owner>/<repo>/setup`.
- The diagnostics payload from `GET /api/v1/repos/<owner>/<repo>/diagnostics` also reports the ignored top-level fields and any close-key suggestion, in addition to the Setup detail. It also reports the running build's `version` and `commit`, which is the observable evidence for a `min_version` check.
- A warning names the unknown key. If the key is one or two edits from a known key, the warning also suggests it, for example `` `requird_checks` (Did you mean `required_checks`?) ``. The suggestion is advisory; MergeSpan does not apply it.
- Warnings are recomputed from the base file on each read, not stored in queue state.

`min_version` is an optional compatibility gate:

```toml
min_version = "0.2.0"
```

- The value must be a complete SemVer string (`MAJOR.MINOR.PATCH`, with optional prerelease and build metadata). A leading `v`, a partial version such as `0.2`, and a non-string value are invalid.
- The running build must be greater than or equal to `min_version` by SemVer precedence. Build metadata is ignored. A prerelease sorts before its release under normal SemVer rules.
- An invalid value or a version newer than the running build is a configuration error, not a warning. Initialization stops; MergeSpan does not ignore the key, apply a default, or infer a fileless configuration.
- With the key absent, there is no version requirement.

v0.1.0 and older do not have this compatibility behavior. They still reject every unknown key, including `min_version` and `ci_mode`, and stop initialization. The v0.1.0 tag predates both `ci_mode` and this compatibility behavior; no later release is tagged in this tree. Add `min_version` only when the running deployment already supports it, and read the running build's `version` and `commit` from the diagnostics payload rather than inferring them from a tag or release notes. When a file relies on a setting introduced in a later release, set `min_version` to the first release that supports that setting; an aware but older deployment then fails closed instead of silently using the default. A deployment that does not know `min_version` rejects the file rather than satisfying the gate. If the running build cannot be determined and no repository admin can supply its version and commit, omit `min_version` and other optional keys.

## Example explicit file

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

A minimal explicit override on the bound base only needs the values you are changing plus `same_repo_only = true`:

```toml
required_checks = ["ci / fast", "ci / integration"]
same_repo_only = true
```

**Do not write `ci_mode` unless the running deployment includes this feature.** v0.1.0 and older reject both `ci_mode` values as an unknown field and stop initialization. Releases with the compatibility behavior ignore an unknown key and keep the `pr_and_queue` default, so a misspelled `ci_mode` is not queue-only; keep the key exact. The v0.1.0 tag predates the feature, and no later release is tagged in this tree; confirm the running deployment's `version` and `commit` from its diagnostics before adding the key, and do not infer the deployed build from release notes or tags. If the running build is unknown and no repository admin can supply its version and commit, omit `ci_mode` and keep the default. If the running release also supports `min_version`, add it so an aware older build fails closed instead of ignoring the setting. Queue-only CI is an explicit choice; it also needs the complete candidate check list:

```toml
ci_mode = "queue_only"
required_checks = ["ci / fast", "ci / integration"]
same_repo_only = true
```

In queue-only mode the effective base rules must require only `mergespan`, pinned to the MergeSpan App, with strict up-to-date off. Candidate checks stay in `required_checks`; requiring them on the base would block the App's squash merge because they never run on the pull request head. See [CI modes](#ci-modes).

## Exact errors (explicit file)

A missing file does not produce these errors; it selects inference. These come from `Config::from_toml_with_warnings` and `Config::validate` when the file exists. Parse errors are wrapped as `invalid mergespan.toml: TOML parse error ...` and include the line and column. Unknown top-level keys are not in this table: they are ignored and reported as warnings, not errors.

| Trigger | Error message (user-facing) |
| --- | --- |
| `base` empty or whitespace | ``invalid mergespan.toml: `base` must not be empty`` |
| `queue_label` empty or whitespace | ``invalid mergespan.toml: `queue_label` must not be empty`` |
| `urgent_label` empty or whitespace | ``invalid mergespan.toml: `urgent_label` must not be empty`` |
| `queue_label == urgent_label` | ``invalid mergespan.toml: `queue_label` and `urgent_label` must differ`` |
| `required_checks` omitted | TOML parse error containing ``missing field `required_checks` ``; this happens before validation |
| `required_checks = []` | ``invalid mergespan.toml: `required_checks` must list at least one check`` |
| `required_checks` contains empty string | ``invalid mergespan.toml: `required_checks` must not contain an empty name`` |
| `required_checks` contains duplicate | ``invalid mergespan.toml: `required_checks` contains `<name>` more than once`` |
| `ci_mode` is not `pr_and_queue` or `queue_only` | TOML parse error containing ``unknown variant `<value>`, expected `pr_and_queue` or `queue_only` ``; this happens before validation |
| `timeout_minutes == 0` | ``invalid mergespan.toml: `timeout_minutes` must be greater than zero`` |
| `min_version` is not a string | ``invalid mergespan.toml: `min_version` must be a string containing a strict SemVer version, for example `0.2.0` `` |
| `min_version` is not strict SemVer | ``invalid mergespan.toml: `min_version` must be a strict SemVer string, for example `0.2.0`; got `<value>` `` |
| `min_version` newer than the running build | ``invalid mergespan.toml: `min_version` requires MergeSpan <required> or newer; this build is <running>`` |

## Runtime bootstrap constraints (additional to parser validation)

| Condition | Result | Where |
| --- | --- | --- |
| `config.base != base_ref` (the branch read during bootstrap) | `ConfigMismatch { declared, expected }` | `QueueSession::load` |
| `same_repo_only != true` in an explicit file | `SameRepoOnlyRequired` | `QueueSession::load` |
| `.github/mergespan.toml` confirmed absent at the base commit | inferred configuration, not an error | configuration load |
| Inference cannot produce a safe check list | hard stop; setup failure and remediation | configuration load / setup |
| File is not valid UTF-8 | `Invalid("mergespan.toml is not valid UTF-8")` | `load_config_at` |
| File parse error (above) | propagated from `Config::from_toml_with_warnings`; no inference fallback | `load_config_at` |
| `min_version` invalid or newer than the running build | propagated from `Config::from_toml_with_warnings`; no inference fallback | `load_config_at` |

The console setup check `repository_config` reports these diagnostics; an invalid file includes the parser or validation error:

- explicit valid file: **passed**, ``Base `main` configuration is valid: N required check(s), same_repo_only=true, ci_mode=<mode>.``
- explicit valid file with ignored keys: **passed**, with the same detail followed by `Ignored unknown setting(s): <keys>. They do not change queue policy.` An unknown key close to a known one also suggests that key, for example `(Did you mean required_checks?)`.
- fileless inference succeeded: **passed**. The `Base configuration` row says `.github/mergespan.toml` is absent, that the base was inferred from the active branch rules, and lists the exact required checks. `config_loaded` later reports the inferred configuration with its base and check count, and notes that adding a file would pin it.
- confirmed missing file with unusable inference: **failed**, `.github/mergespan.toml is absent and the effective configuration could not be inferred from the base branch's GitHub rules: <reason>.` The remediation is either an active base ruleset that requires at least one GitHub Actions check, or a valid explicit file with `required_checks`.
- invalid or incomplete file: **failed**, `.github/mergespan.toml on the base branch cannot be used: <parser or validation error>.`
- explicit parser default left unchanged: ``same_repo_only is false on base `main`; MergeSpan requires true.``

An invalid `ci_mode` or `min_version` is an invalid-file failure, not a silent default: the queue stops until the file is fixed.

`config_loaded` stays UNKNOWN until a durable coordinator snapshot exists. A successful setup row is not proof that the queue initialized; the diagnostics reconcile result and a passed `config_loaded` check are.

Because branch rules are live and are not part of the base commit, an inferred configuration is re-derived before validation begins (reuse check or candidate creation) and again immediately before the final merge gate. A changed ruleset therefore makes an in-flight validation fail closed instead of merging under a stale check list; if inference becomes unusable, the queue blocks. An **explicit** configuration change while a validation is active is deferred: the old configuration stays effective until it finishes. After changing the file or the rulesets that inference reads, ask a repository admin to re-run Reconcile and confirm `config_loaded` before queueing more work. A running queue cannot be retargeted in place: its base is bound at bootstrap, so a different `base` is a `ConfigMismatch`, not a live reload. Every reconciliation and every squash re-proves the repository's actual default branch; if it no longer matches the bound base, the queue fails closed and never rebinds. Restoring the default branch clears that hold automatically; unrelated pauses stay.

## CI modes

`ci_mode` records where the repository runs its required checks. In `pr_and_queue` (the default, including fileless), MergeSpan can reuse completed successful `required_checks` on the exact PR head B when the current base A is an ancestor of B; otherwise it builds candidate C and verifies the checks there. `queue_only` always builds and verifies C. Both paths verify freshness and squash-merge only when the tested commit is green and the base has not moved.

| Mode | How to select it | Where required checks run | Pre-queue feedback |
| --- | --- | --- | --- |
| `pr_and_queue` (default) | omit `ci_mode` | Same-repository pull requests and candidate C; the queue may reuse green head checks when that head already contains the current base | Yes, from the pull request run |
| `queue_only` | explicit `ci_mode = "queue_only"` only | Candidate C only | No; the `mergespan` check and the dequeue comment are the first CI result |

Fileless inference always selects `pr_and_queue`. Queue-only requires the explicit file because its aligned base rules require only `mergespan`, which inference drops; with no useful check left, inference fails closed.

Queue-only consequences:

- There is no CI to watch before queueing. Run local checks, open a ready pull request, and queue directly; `gh pr checks` reporting no checks is expected, not a result.
- The first required-check failure appears after queueing. Because one candidate is verified at a time, a failing pull request occupies the queue for one candidate CI run.
- Pull-request and `main`-push CI can be omitted for validation. A pull request run and a `main` push run use different refs and SHAs, and in `queue_only` their check runs do not count as candidate checks; only checks on C count. Tags, releases and other workflows are unaffected: `ci_mode` neither disables them nor turns them into candidate checks.
- Base-failure evidence is best effort. In `pr_and_queue`, a dequeue comment can link `<base>@<sha>` when the same required check also failed on the base. In `queue_only` there is normally no base run, so that link is absent and the comment reports the candidate run only; absence is expected, not proof that the base is healthy.

### Queue-only configuration and rules alignment

Queue-only moves every candidate check into the file and keeps it off the pull request head:

- `required_checks` must list every exact candidate check name. There is no inference fallback in this mode.
- The effective base required status checks must contain only `mergespan`, pinned to the MergeSpan App. Candidate checks never run on pull request head B, so requiring them on the base would block the App's squash merge. Keep `strict_required_status_checks_policy` `false`; MergeSpan verifies freshness itself.
- The `mergespan/queue/**` ruleset is unchanged: creation, update and deletion are restricted to the App.
- To switch modes, edit the file on the base branch and ask a repository admin to apply the change (re-run Reconcile). The deferred-configuration rule above still applies while a candidate is active.

**Version gate.** `ci_mode` is not in v0.1.0. MergeSpan v0.1.0 and older reject either `ci_mode` value as an unknown field and initialization stops; they do not ignore it. The minimum is the first release that includes the feature, and that release must be running on the deployment or production service that handles this repository before you write the key. `ci_mode` and this compatibility behavior are separate changes, so a release that has one is not guaranteed to have the other; a release that includes both also carries `min_version`. No release after v0.1.0 is tagged in this tree, so confirm the running deployment's `version` and `commit` from its diagnostics rather than guessing a tag or relying on release notes. If the deployment supports `min_version`, add it for the first release that includes the key so an aware older build fails closed instead of ignoring it. If the running build is unknown, omit both keys and keep the default `pr_and_queue`. A deployment that predates the compatibility behavior rejects both keys.

## Verification workflow requirements

The required check names, explicit or inferred, must match the exact GitHub Actions check-run names produced on the tested commit. With a reusable verification workflow, that means **caller-prefix qualified** names: if the workflow is called `verify` and its jobs are `fast` and `integration`, the required names are `verify / fast` and `verify / integration`.

Both modes need the workflow to run on `push` to `mergespan/queue/**` with `github.event.created == false` and a concurrency group keyed by the ref and `created`. The `pr_and_queue` shape adds same-repository pull request feedback:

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

`queue_only` uses the same push job without the pull request trigger:

```yaml
on:
  push:
    branches: ["mergespan/queue/**"]
concurrency:
  group: verify-pr-${{ github.ref }}-${{ github.event.created }}
  cancel-in-progress: true
jobs:
  verify:
    name: verify
    if: >-
      github.event.created == false &&
      startsWith(github.ref, 'refs/heads/mergespan/queue/')
    uses: ./.github/workflows/verify.yml
```

- `branches: ["mergespan/queue/**"]` is required in both modes. A `pull_request`-only trigger never runs on C and produces no candidate checks.
- `created == false` skips the branch-creation push A; only candidate push C produces candidate check runs on the queue branch. The concurrency group includes both the ref and `github.event.created`, so the creation push cannot cancel the candidate run. A later C push on the same ref still cancels an obsolete C run.
- In `pr_and_queue`, the same-repository pull request run supplies pre-queue feedback and the reusable head checks when B already contains the current base. Its check runs are bound to B, not C, so they cannot satisfy a candidate fallback run. Fork pull requests are skipped because their head repository differs.
- In `queue_only`, pull request and `main`-push CI can be omitted for validation; tags, releases and other workflows are unaffected.
- The workflow file must exist on the base branch before queueing.

See [Sandbox Notes](sandbox-notes.md#verification-workflow) for the exact `pr_and_queue` workflow used in the sandbox deployment.

## Source map

| Function | File |
| --- | --- |
| `Config::from_toml_with_warnings` / `Config::validate` / `ConfigWarning` | `crates/core/src/config.rs` |
| Configuration load and fileless inference | `crates/engine/src/queue_api.rs` |
| Setup evidence | `crates/engine/src/dashboard/setup.rs` |
| `Coordinator::new_with_source` / `on_config_with_source` | `crates/engine/src/coordinator.rs` |

# Migrate from Mergify

This guide maps a Mergify merge-queue setup to MergeSpan v0.1. It is intentionally conservative: only behavior that exists in MergeSpan is mapped as an equivalent. Everything else is marked **not supported** and must stay in GitHub branch protection, rulesets, or CI rather than being translated into a queue feature that does not exist.

> **Do not run both queues at once.** Mergify and MergeSpan both react to labels and merge pull requests. If both are active on the same base branch, either can merge a pull request the other is verifying. Disable one before enabling the other.

## What maps directly

| Mergify concept | MergeSpan equivalent | Notes |
| --- | --- | --- |
| One queue for a base branch | `.github/mergespan.toml` with `base` | v0.1 supports one base branch (bootstrapped from `main`). |
| Queue entry label / condition | `queue_label` (default `queue`) | MergeSpan uses a label, not a condition expression. |
| `merge_method: squash` | Always squash | v0.1 has no merge-method setting. |
| Required checks after the PR is up to date | `required_checks` | Exact GitHub Actions check names on candidate C. |
| Queue priority via label | `urgent_label` (default `urgent`) | Only a binary urgent label; no priority rule engine. |
| Queue timeout | `timeout_minutes` | Applies to candidate validation, not queue wait. |
| Branch protection / ruleset check injection | Manual branch protection setup | MergeSpan does not inject rules; configure rulesets yourself. |

Minimal translation:

```yaml
# .mergify.yml (illustrative)
queue_rules:
  - name: default
    queue_conditions:
      - base = main
      - label = queue
    merge_conditions:
      - check-success = ci
    merge_method: squash
```

becomes:

```toml
# .github/mergespan.toml
base = "main"
queue_label = "queue"
urgent_label = "urgent"
required_checks = ["ci"]
timeout_minutes = 60
same_repo_only = true
```

The `merge_method: squash` line has no equivalent because squash is the only method. Do not copy `queue_conditions` expressions; only the label maps. Reviews, file-path conditions, author conditions, and other expressions do not map.

## What does not map (v0.1)

| Mergify feature | Status in MergeSpan v0.1 | What to do instead |
| --- | --- | --- |
| Multiple `queue_rules` per repository | **Not supported** | Use one repository/base per queue, or split repositories. |
| Multiple target bases in one installation | **Not supported** | One queue per repository/base. |
| Batching (`batch_size`, merge batches) | **Not supported** | MergeSpan verifies one PR at a time. |
| Parallel/speculative checks | **Not supported** | Serial verification only. |
| `merge_method: merge`, `rebase`, `fast-forward`, `merge-batch` | **Not supported** | Squash only. |
| `priority_rules` / rich priority expressions | **Not supported** | Only the `urgent` label, applied manually. |
| `auto_merge_conditions` | **Not supported** | Add the `queue` label (manually, via `@mergespan queue`, or via your own workflow). |
| `pull_request_rules` actions (`comment`, `label`, `close`, `rebase`, `update`, `delete_head_branch`, etc.) | **Not supported** | Keep equivalent GitHub Actions or branch protection. MergeSpan does not run a general rule engine. |
| `merge_protections` / custom merge protections | **Not supported** | Encode requirements as required checks or ruleset rules. |
| `commands_restrictions` | **Not supported** | Comment commands require repository write access; there is no per-user allowlist. |
| Fork pull request queueing | **Not supported** (runtime requires `same_repo_only = true`) | Fork PRs stay out of the queue. |
| Queue branch prefix customization | **Not supported** | Fixed `mergespan/queue/<number>`. |
| Mergify dashboard analytics / wait-time history | **Partial** | MergeSpan has an event timeline and statistics view, not a migration of Mergify data. |

Mergify's public documentation describes queue rules, batching, and merge methods in [Using Queue Rules](https://docs.mergify.com/merge-queue/rules) and [Merge Strategies](https://docs.mergify.com/merge-queue/merge-strategies/). Use those pages when auditing which of your existing features have no MergeSpan equivalent.

## Which old guards and bypass actors to retire

Mergify's recommended setup asks for a bypass actor with the `exempt` mode on every ruleset that applies to the base or queue branches, because some merge methods update the base branch directly. MergeSpan does **not** need that bypass:

- **Base branch ruleset**: no bypass actors. MergeSpan merges through the pull request API with the App's `mergespan` check; a human or another App must not bypass the required check.
- **`mergespan/queue/**` ruleset**: restrict creations, updates, and deletions to the MergeSpan App. This is an ownership restriction on temporary branches, not a bypass on the base branch.
- **Remove Mergify's bypass actor** from every ruleset where it was added. If you keep Mergify installed for rollback, disable its queue behavior; do not leave its bypass active while MergeSpan is the queue.
- **Retire guard workflows** whose only job is to emulate queue serialization or to gate merges for Mergify. If a workflow performs real validation, keep it and list its check name in `required_checks`. If it only waits on a queue label/comment or posts a duplicate status, remove it after MergeSpan is live.
- **Turn off "Require branches to be up to date before merging"** on the base branch. MergeSpan validates the candidate itself; strict mode would invalidate the PR head whenever the base moves.
- **Stop using auto-merge** for these pull requests. `gh pr merge --auto` bypasses MergeSpan's candidate check. This is an operational rule, not a repository setting MergeSpan can enforce.

## Migration sequence

1. **Inventory** `.mergify.yml`:
   - every `queue_rules` entry,
   - every `merge_method`,
   - `batch_size` / parallel settings,
   - `priority_rules`,
   - `pull_request_rules` that queue or merge,
   - `merge_protections`.
2. **Decide what MergeSpan can own.** Keep only one queue rule's label and checks. Move every condition MergeSpan cannot express into branch protection, rulesets, or CI.
3. **Drain Mergify before any MergeSpan queue activity** (the config commit itself is a push):
   - Disable automatic queueing / remove `queue_rules` from the active Mergify config, or disable the Mergify app for this repository.
   - Wait until no Mergify queue entry is active; if a merge is in flight, let it settle.
   - Remove both configured labels (`queue` and `urgent`, or your custom names) from every open pull request so MergeSpan cannot pick them up before you are ready.
4. **Create labels and configure GitHub-side rules**:
   - Create `queue` and `urgent` labels (or confirm they exist with the exact names you will put in config).
   - Base ruleset: require PR, squash only, required check `mergespan` scoped to the MergeSpan App, strict off, no bypass actors.
   - `mergespan/queue/**` ruleset: restrict creations, updates, and deletions to the MergeSpan App; no human bypass.
   - Set required status checks / checks from App metadata in GitHub if required.
5. **Add config and deploy MergeSpan**:
   - Add `.github/mergespan.toml` with the verified labels and `same_repo_only = true`, then push it to the base branch.
   - Deploy the runtime (see [Self-Hosting](self-hosting.md)) and install the App on the repository with the permissions and events in [GitHub App](github-app.md). If MergeSpan was already installed, that is safe only while the config file and labels are absent.
6. **Initialize MergeSpan**: from the [Console](console.md), click **Reconcile** so the repository initializes without waiting for a webhook. Verify `config_loaded` shows the merged config before labeling anything.
7. **Verify** with one non-draft pull request:
   - add `queue`;
   - expect a `mergespan` check, `mergespan/queue/<n>`, checks on C, squash merge, branch deletion;
   - check the console event timeline.
8. **Retire** the old guards and bypass actors listed below only after step 7 succeeds and no MergeSpan candidate branches remain.
9. **Rollback plan ready** (next section) before you rely on the queue for critical merges.

## Safe rollback to Mergify

If MergeSpan misbehaves, roll back without leaving two queues active:

1. **Stop MergeSpan processing first**: pause MergeSpan in the console (no new candidates, no merges). Do not delete the runtime state or candidate branches; they are the recovery source.
2. **Clear MergeSpan state before resuming Mergify**:
   - settle any in-flight squash (wait for it to complete or fail; do not start Mergify on the same PR);
   - explicitly dequeue any parked candidate (`@mergespan dequeue` or remove `queue`/`urgent` manually);
   - verify the queue is stopped and labels are cleared in the console;
   - only then resume the old queue (enable Mergify's previous configuration, including its bypass actor if your rulesets require it).
3. **Remove `queue` labels** only from pull requests you are handing back. Do not remove labels from a pull request whose squash is already in flight; wait for the merge to settle.
4. **Confirm no MergeSpan candidate is active** in the console. If one is verifying, either let it finish or pause and wait; do not start Mergify on the same PR.
5. **Re-enable Mergify** with its previous configuration, including its bypass actor if your rulesets require it.
6. **Remove MergeSpan's required check** from the base branch ruleset and remove the `mergespan/queue/**` ownership rule only after no candidate branches remain. Keeping the ruleset while MergeSpan is paused is harmless; removing it too early lets other actors write to queue branches.
7. **Keep MergeSpan installed but paused** during the observation window. Re-enabling it later requires only unpausing; reinitializing is not required because the durable state remains.
8. **Do not reinstall the App or delete the database** as a diagnostic. The database, labels, and branches are the recovery source.

## Rollback limits

- A squash merge already issued cannot be cancelled by `dequeue` or by pausing. Check the pull request state before switching queues.
- MergeSpan does not migrate Mergify history, analytics, or queue positions.
- If you remove the `mergespan` required check while candidate branches still exist, GitHub may allow a human to merge a pull request that MergeSpan was verifying. Remove the check only after the pause is observed and no candidate is active.
- If Mergify's old bypass actor is restored, make sure the base branch's required `mergespan` check is removed first; otherwise Mergify may be blocked by a check only MergeSpan satisfies.

## References

- [Mergify queue rules](https://docs.mergify.com/merge-queue/rules)
- [Mergify merge strategies](https://docs.mergify.com/merge-queue/merge-strategies/)
- [Mergify GitHub rulesets compatibility](https://docs.mergify.com/merge-queue/github-rulesets)
- [Mergify setup](https://docs.mergify.com/merge-queue/setup)
- [GitHub: managing a merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)
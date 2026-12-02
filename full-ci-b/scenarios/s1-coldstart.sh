#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S1 — one-time cold start.
#
# This is an acceptance run, not a nightly scenario. It requires a dedicated
# repository that has never had a MergeSpan coordinator:
#   1. the operator prepares the PR *before* installing the App;
#   2. installs the App on only this repository;
#   3. the harness adds `queue` — the first business event;
#   4. the PR merges through the queue without a prior Reconcile.
#
# If the sandbox marker says a coordinator already ran here (or the harness
# cannot prove it did not), the scenario records not_configured. It never wipes
# Cloudflare state and never pretends a GitHub branch cleanup is a cold start.

set -euo pipefail

root=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
# shellcheck source=../lib/common.sh
source "$root/lib/common.sh"
# shellcheck source=../lib/api.sh
source "$root/lib/api.sh"
# shellcheck source=../lib/github.sh
source "$root/lib/github.sh"
# shellcheck source=../lib/evidence.sh
source "$root/lib/evidence.sh"
# shellcheck source=../lib/baseline.sh
source "$root/lib/baseline.sh"
# shellcheck source=../lib/scenario.sh
source "$root/lib/scenario.sh"
# shellcheck source=../lib/result.sh
source "$root/lib/result.sh"
# shellcheck source=../lib/suite.sh
source "$root/lib/suite.sh"

full_ci_scenario_title() { printf 'S1 冷启动（一次性）'; }
full_ci_scenario_expectation() {
    printf 'A PR prepared before App installation is queued by its first `queue` event and merges without Reconcile.'
}

full_ci_scenario_init S1
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite coldstart
full_ci_scenario_use_role coldstart || exit 0

# The marker proves this repository is dedicated. It cannot prove the
# Cloudflare coordinator state, so evidence about prior runs must come from
# GitHub: an already-initialized repository would have merged PRs/comments from
# MergeSpan. A pre-existing queue label on a PR also means the first business
# event is no longer ours.
# Keep any records written by prepare-coldstart.sh; run-suite.sh also avoids
# truncating these files. Cleanup must still know about the prepared PR even
# when the verify run uses a fresh state directory.

# The operator script writes the prepared PR metadata here before installing
# the App. This is the only supported way to run S1. register-coldstart.sh has
# already proven the PR/branch identity and recorded them for cleanup; this
# scenario re-checks the state it received and never records anything itself.
prepared="$FULL_CI_STATE_DIR/s1-prepared.json"
if [ ! -f "$prepared" ]; then
    full_ci_scenario_not_configured "S1 requires a PR prepared before App installation; run full-ci-b/bin/prepare-coldstart.sh first and pass its state directory"
    exit 0
fi
if ! jq -e '.number and .repo and .head_sha and .base_sha' "$prepared" >/dev/null; then
    full_ci_scenario_fail "S1 prepared state is incomplete"
    exit 0
fi
number=$(jq -r '.number' "$prepared")
recorded_run=$(jq -r '.run_id // empty' "$prepared")
if [ "$recorded_run" != "$(full_ci_run_id)" ]; then
    full_ci_scenario_not_configured "S1 prepared state belongs to run '$recorded_run', not '$(full_ci_run_id)'; dispatch with the prepared run_id"
    exit 0
fi
recorded_repo=$(jq -r '.repo' "$prepared")
if [ "$recorded_repo" != "$FULL_CI_REPO" ]; then
    full_ci_scenario_fail "S1 prepared state targets $recorded_repo, not the coldstart sandbox $FULL_CI_REPO"
    exit 0
fi
head_sha=$(jq -r '.head_sha' "$prepared")
base_sha=$(jq -r '.base_sha' "$prepared")
# Re-prove the object identity immediately before the first mutation. Locally
# this also performs the registration; in the workflow register-coldstart.sh
# already did it and this is an idempotent second proof.
if ! registration=$(full_ci_register_prepared_coldstart "$prepared" 2>&1); then
    full_ci_scenario_not_configured "S1 prepared object identity could not be proven: $registration"
    exit 0
fi

if ! pr=$(full_ci_pr_json "$number"); then
    full_ci_scenario_not_configured "prepared PR #$number could not be read"
    exit 0
fi
printf '%s' "$pr" | jq -e --arg sha "$head_sha" '.state == "open" and .merged == false and .head.sha == $sha' >/dev/null || {
    full_ci_scenario_not_configured "prepared PR #$number is missing, closed or was changed before the first queue event"
    exit 0
}
if ! issue=$(full_ci_get_issue "$number"); then
    full_ci_scenario_not_configured "prepared PR #$number labels could not be read"
    exit 0
fi
labels=$(full_ci_labels_json "$issue")
if full_ci_has_label "$labels" queue || full_ci_has_label "$labels" urgent; then
    full_ci_scenario_not_configured "prepared PR #$number already carries a queue label; the cold-start first event was consumed"
    exit 0
fi
# Evidence that another coordinator already ran in this repository. A Reconcile
# or an earlier webhook would have produced a mergespan check or comment.
if ! checks_before=$(full_ci_list_check_runs "$head_sha"); then
    full_ci_scenario_not_configured "PR head checks could not be read; cold-start absence is unproven"
    exit 0
fi
if printf '%s' "$checks_before" | jq -e '[.check_runs[] | select(.name == "mergespan")] | length > 0' >/dev/null; then
    full_ci_scenario_not_configured "PR head already has a mergespan check; this repository is not cold"
    exit 0
fi
if ! comments=$(full_ci_list_comments "$number"); then
    full_ci_scenario_not_configured "PR comments could not be read; cold-start absence is unproven"
    exit 0
fi
if printf '%s' "$comments" | jq -e --arg app "${SANDBOX_E2E_APP_ID:-}" \
    '.[] | select(((.performed_via_github_app.id? // 0) | tostring) == $app)' >/dev/null 2>&1; then
    full_ci_scenario_not_configured "PR already has a comment from the sandbox App; this repository is not cold"
    exit 0
fi
rc=0
refs=$(full_ci_list_refs_prefix 'mergespan/queue/' 2>/dev/null) || rc=$?
if [ "$rc" -ne 0 ]; then
    full_ci_scenario_not_configured "mergespan/queue refs could not be read (rc=$rc); cold-start absence is unproven"
    exit 0
fi
if [ "$(printf '%s' "$refs" | jq 'length')" -gt 0 ]; then
    full_ci_scenario_not_configured "repository already has mergespan/queue refs; this is not a cold start"
    exit 0
fi

# Add queue without the dashboard. This is the first business event.
FULL_CI_SCENARIO_EVIDENCE=$(jq -cn \
    --argjson number "$number" \
    --arg head_sha "$head_sha" \
    --arg base_sha "$base_sha" \
    --arg url "$(printf '%s' "$pr" | jq -r '.html_url')" \
    '{scenario: "S1", pr: $number, head_sha: $head_sha, base_sha: $base_sha, pr_url: $url, first_event: "label queue added by the harness after App installation"}')
full_ci_add_labels "$number" '["queue"]'

candidate=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "no candidate branch appeared after the first queue label" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$(printf '%s' "$pr" | jq -r '.html_url')\"}"
    exit 0
}
candidate_sha=$(printf '%s' "$candidate" | jq -r '.candidate_sha')
candidate_tree=$(printf '%s' "$candidate" | jq -r '.candidate_tree_sha')
candidate_base=$(printf '%s' "$candidate" | jq -r '.base_sha')
base_sha=$candidate_base
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg candidate_sha "$candidate_sha" --arg tree "$candidate_tree" --arg base "$candidate_base" \
    '. + {candidate_sha: $candidate_sha, candidate_tree_sha: $tree, candidate_base_sha: $base}')

full_ci_wait_pr_merged "$number" 600 >/dev/null || {
    full_ci_scenario_timed_out "PR did not merge through the queue" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$(printf '%s' "$pr" | jq -r '.html_url')\"}"
    exit 0
}
evidence=$(full_ci_verify_merge "$number" "$base_sha" "$candidate_tree") || {
    full_ci_scenario_fail "merged PR does not match the candidate tree or original base" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson verify "$(full_ci_json_object_or_empty "${evidence:-}")" '. + {merge: $verify}')" \
        "{\"pr\":\"$(printf '%s' "$pr" | jq -r '.html_url')\"}"
    exit 0
}
full_ci_scenario_caveat "coordinator_state_not_directly_observable: S1 certifies the absence of GitHub-side setup evidence (no mergespan check, no App comment, no queue ref) and the correct merge. The internal Cloudflare coordinator state is not directly readable from GitHub and must be reviewed by the operator in the dedicated Worker's redacted logs."
full_ci_scenario_pass "first queue event after installation produced a candidate and a correct squash merge" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson verify "$(full_ci_json_object_or_empty "${evidence:-}")" '. + {merge: $verify}')" \
    "{\"pr\":\"$(printf '%s' "$pr" | jq -r '.html_url')\",\"merge\":\"$(printf '%s' "$evidence" | jq -r '.merge_commit.sha')\"}"
trap - EXIT

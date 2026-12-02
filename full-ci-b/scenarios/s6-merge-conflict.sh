#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S6 — a merge conflict.
#
# Two PRs start from the same base and edit the same line. The first merges
# through the queue. The second is queued only afterwards, so its candidate must
# merge the old head into the new base and conflict. Expected evidence:
#   - the PR does not merge;
#   - queue is removed;
#   - a MergeSpan comment says the pull request conflicts with the base branch.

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

full_ci_scenario_title() { printf 'S6 合并冲突'; }
full_ci_scenario_expectation() {
    printf 'The conflicting PR stays unmerged, loses queue, and gets a comment that names the conflict.'
}

full_ci_scenario_init S6
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

base_sha=$FULL_CI_BASE_SHA
app_id=${SANDBOX_E2E_APP_ID:?}

# Both branches start from the same base and change the same line. The path is
# unique per round, so a rerun in the same repository never reuses a path an
# earlier merge already brought to main.
conflict_path=".sandbox-e2e/conflicts/$(full_ci_run_id).txt"
created_first=$(full_ci_create_pr_with_files s6 a \
    "$(jq -cn --arg path "$conflict_path" '{
        ($path): "first version\n",
        ".sandbox-e2e/sleep": "0\n"
    }')" \
    "conflict fixture A" "$base_sha")
first_number=$(printf '%s' "$created_first" | jq -r '.number')
first_url=$(printf '%s' "$created_first" | jq -r '.url')

created_second=$(full_ci_create_pr_with_files s6 b \
    "$(jq -cn --arg path "$conflict_path" '{
        ($path): "second version\n",
        ".sandbox-e2e/sleep": "0\n"
    }')" \
    "conflict fixture B" "$base_sha")
second_number=$(printf '%s' "$created_second" | jq -r '.number')
second_url=$(printf '%s' "$created_second" | jq -r '.url')

FULL_CI_SCENARIO_EVIDENCE=$(jq -cn \
    --argjson first "$first_number" --arg first_url "$first_url" \
    --argjson second "$second_number" --arg second_url "$second_url" \
    --arg base "$base_sha" --arg path "$conflict_path" \
    '{first_pr: {number: $first, url: $first_url},
      second_pr: {number: $second, url: $second_url},
      conflict_path: $path,
      base_sha: $base}')

# Merge the first PR through the queue so main advances.
full_ci_add_labels "$first_number" '["queue"]'
candidate_first=$(full_ci_wait_candidate "$first_number" 300) || {
    full_ci_scenario_timed_out "no candidate appeared for the first PR" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$first_url\"}"
    exit 0
}
first_tree=$(printf '%s' "$candidate_first" | jq -r '.candidate_tree_sha')
base_sha=$(printf '%s' "$candidate_first" | jq -r '.base_sha')
full_ci_wait_pr_merged "$first_number" 900 >/dev/null || {
    full_ci_scenario_timed_out "the first PR did not merge" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$first_url\"}"
    exit 0
}
if ! first_verify=$(full_ci_verify_merge "$first_number" "$base_sha" "$first_tree"); then
    full_ci_scenario_fail "the first merge is not correct, so the conflict setup is invalid" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$first_url\"}"
    exit 0
fi
new_base=$(full_ci_get_base_sha)
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg new_base "$new_base" '. + {new_base_sha: $new_base}')

# Queue the second PR against the advanced base.
full_ci_add_labels "$second_number" '["queue"]'
full_ci_wait_label_absent "$second_number" queue 300 >/dev/null || {
    full_ci_scenario_fail "the conflicting PR never lost its queue label" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$second_url\"}"
    exit 0
}
comment=$(full_ci_wait_comment "$second_number" 'conflicts with the base branch|reported a conflict' "$app_id" 120) || {
    full_ci_scenario_fail "no MergeSpan comment explained the conflict" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$second_url\"}"
    exit 0
}
pr=$(full_ci_pr_json "$second_number")
if printf '%s' "$pr" | jq -e '.merged == true' >/dev/null; then
    full_ci_scenario_fail "the conflicting PR merged" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$second_url\"}"
    exit 0
fi
# A conflict candidate must not leave a green gate behind. Only a confirmed 404
# proves the branch is gone; another API failure is reported separately.
rc=0
full_ci_get_ref_maybe "mergespan/queue/$second_number" >/dev/null 2>&1 || rc=$?
case "$rc" in
    0)
        full_ci_scenario_fail "the conflicting candidate branch was not cleaned up" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$second_url\"}"
        exit 0
        ;;
    3) ;;
    *)
        full_ci_scenario_not_configured "could not prove the conflicting candidate branch absent (rc=$rc); absence is unverified" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$second_url\"}"
        exit 0
        ;;
esac
trap - EXIT
full_ci_scenario_pass "the conflicting PR is unmerged, dequeued, cleaned up and explained" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --arg comment "$comment" --argjson first "$first_verify" \
        '. + {first_merge: $first, conflict_comment: $comment, merged: false}')" \
    "{\"pr\":\"$second_url\",\"comment\":\"$comment\"}"

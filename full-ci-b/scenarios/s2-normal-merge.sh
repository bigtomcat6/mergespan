#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S2 — a normal merge.
#
# The pass condition is not a green check or a new main commit. Before merging,
# the harness records the original base A, the candidate C and C's tree. After
# GitHub reports the PR merged it reads the merge commit and requires exactly
# one parent equal to A and a tree equal to C's tree.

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

full_ci_scenario_title() { printf 'S2 正常合并'; }
full_ci_scenario_expectation() {
    printf 'The actual squash commit has parent = the original base and tree = the tested candidate tree.'
}

full_ci_scenario_init S2
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

base_sha=$FULL_CI_BASE_SHA
# This scenario records the exact object it started from. Another scenario in
# the same run may have advanced main before it (S3 merges nothing, S2 runs
# first). If main moved since the suite baseline, use the fresh head so the
# parent/tree assertion still refers to this candidate's actual base.
fresh_base=$(full_ci_get_base_sha)
if [ "$fresh_base" != "$base_sha" ]; then
    full_ci_scenario_caveat "main advanced between the suite baseline and this scenario; the scenario uses the fresh head as A"
    base_sha=$fresh_base
fi
files=$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/s2-normal.txt": ("normal merge fixture " + $run + "\n"),
    ".sandbox-e2e/sleep": "0\n"
}')
created=$(full_ci_create_pr_with_files s2 normal "$files" "normal merge")
number=$(printf '%s' "$created" | jq -r '.number')
url=$(printf '%s' "$created" | jq -r '.url')
head_sha=$(printf '%s' "$created" | jq -r '.head_sha')
FULL_CI_SCENARIO_EVIDENCE=$(jq -cn --argjson number "$number" --arg url "$url" \
    --arg base "$base_sha" --arg head "$head_sha" \
    '{pr: $number, pr_url: $url, base_sha: $base, head_sha: $head}')

full_ci_add_labels "$number" '["queue"]'
candidate=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "no candidate branch appeared" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
candidate_sha=$(printf '%s' "$candidate" | jq -r '.candidate_sha')
candidate_tree=$(printf '%s' "$candidate" | jq -r '.candidate_tree_sha')
base_sha=$(printf '%s' "$candidate" | jq -r '.base_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg candidate "$candidate_sha" --arg tree "$candidate_tree" --arg base "$base_sha" \
    '. + {candidate_sha: $candidate, candidate_tree_sha: $tree, candidate_base_sha: $base}')

full_ci_wait_pr_merged "$number" 900 >/dev/null || {
    full_ci_scenario_timed_out "PR did not merge" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
verify=$(full_ci_verify_merge "$number" "$base_sha" "$candidate_tree") || {
    full_ci_scenario_fail "merge parent/tree do not match the recorded base and candidate" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson v "$(full_ci_json_object_or_empty "${verify:-}")" '. + {merge: $v}')" \
        "{\"pr\":\"$url\"}"
    exit 0
}
trap - EXIT
full_ci_scenario_pass "squash parent and tree match the recorded base and candidate" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson v "$(full_ci_json_object_or_empty "${verify:-}")" '. + {merge: $v}')" \
    "{\"pr\":\"$url\",\"merge\":\"$(printf '%s' "$verify" | jq -r '.merge_commit.sha')\"}"

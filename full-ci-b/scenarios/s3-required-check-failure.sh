#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S3 — a required check fails.
#
# The fixture reads .sandbox-e2e/fail from the candidate and exits non-zero, so
# the required check `sandbox-verify / fast` fails on C. The PR must not merge,
# must lose `queue`, and must receive a MergeSpan comment that names the failed
# required check.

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

full_ci_scenario_title() { printf 'S3 必需检查失败'; }
full_ci_scenario_expectation() {
    printf 'The PR stays unmerged, loses queue, and gets a comment naming the failed required check.'
}

full_ci_scenario_init S3
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

base_sha=$FULL_CI_BASE_SHA
app_id=${SANDBOX_E2E_APP_ID:?}
files=$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/fail": "forced failure\n",
    ".sandbox-e2e/sleep": "15\n",
    ".sandbox-e2e/s3-fail.txt": ("required check failure fixture " + $run + "\n")
}')
created=$(full_ci_create_pr_with_files s3 failure "$files" "required check failure")
number=$(printf '%s' "$created" | jq -r '.number')
url=$(printf '%s' "$created" | jq -r '.url')
FULL_CI_SCENARIO_EVIDENCE=$(jq -cn --argjson number "$number" --arg url "$url" --arg base "$base_sha" \
    '{pr: $number, pr_url: $url, base_sha: $base}')

full_ci_add_labels "$number" '["queue"]'
candidate=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "no candidate branch appeared" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
candidate_sha=$(printf '%s' "$candidate" | jq -r '.candidate_sha')
checks=$(full_ci_wait_check_completed "$candidate_sha" 'sandbox-verify / fast' 900) || {
    FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$candidate_sha" '. + {candidate_sha: $c}')
    full_ci_scenario_timed_out "the required Actions check never completed on the candidate" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
conclusion=$(full_ci_check_run_conclusion "$checks" 'sandbox-verify / fast')
source_app=$(full_ci_check_run_app_id "$checks" 'sandbox-verify / fast')
if [ "$conclusion" != failure ]; then
    full_ci_scenario_fail "the required check concluded '$conclusion', not failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$candidate_sha" --arg conclusion "$conclusion" '. + {candidate_sha: $c, required_check_conclusion: $conclusion}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
if [ "$source_app" != 15368 ]; then
    full_ci_scenario_fail "the required check did not come from GitHub Actions" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg app "$source_app" '. + {required_check_app: $app}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi

full_ci_wait_label_absent "$number" queue 300 >/dev/null || {
    full_ci_scenario_fail "queue label was not removed after the failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$candidate_sha" '. + {candidate_sha: $c}')" \
        "{\"pr\":\"$url\"}"
    exit 0
}
comment=$(full_ci_wait_comment "$number" 'required check failed' "$app_id" 120) || {
    full_ci_scenario_fail "no MergeSpan comment explained the required-check failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$candidate_sha" '. + {candidate_sha: $c}')" \
        "{\"pr\":\"$url\"}"
    exit 0
}
full_ci_wait_pr_unmerged_stable "$number" 30 >/dev/null || {
    full_ci_scenario_fail "the PR merged despite the required check failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$candidate_sha" '. + {candidate_sha: $c}')" \
        "{\"pr\":\"$url\"}"
    exit 0
}
pr=$(full_ci_pr_json "$number")
if printf '%s' "$pr" | jq -e '.merged == true' >/dev/null; then
    full_ci_scenario_fail "the PR merged despite the required check failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$candidate_sha" '. + {candidate_sha: $c}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
trap - EXIT
full_ci_scenario_pass "required check failed on C; the PR is unmerged, dequeued and explained" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --arg c "$candidate_sha" --arg comment "$comment" \
        '. + {candidate_sha: $c, required_check_conclusion: "failure", comment: $comment, merged: false}')" \
    "{\"pr\":\"$url\",\"comment\":\"$comment\"}"

#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S4 — a push while the candidate is running.
#
# The PR carries .sandbox-e2e/sleep so its candidate check is observably running.
# The harness waits for the candidate's check run to be in_progress on C, then
# pushes a new head B'. MergeSpan must dequeue, remove `queue`, cancel the old
# candidate run and comment that new commits arrived. The old green candidate
# must never authorize the new head:
#   - the old candidate check may finish after the cancellation started, but the
#     PR must not merge while it carries B';
#   - a later queue label would build a fresh candidate, which this scenario
#     does not need to prove.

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

full_ci_scenario_title() { printf 'S4 验证中推送新提交'; }
full_ci_scenario_expectation() {
    printf 'The PR dequeues with an explanation; the old candidate is cancelled and never merges the new head.'
}

full_ci_scenario_init S4
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

base_sha=$FULL_CI_BASE_SHA
app_id=${SANDBOX_E2E_APP_ID:?}
files=$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/sleep": "90\n",
    ".sandbox-e2e/s4-push.txt": ("push while verifying fixture " + $run + "\n")
}')
created=$(full_ci_create_pr_with_files s4 push "$files" "push while verifying")
number=$(printf '%s' "$created" | jq -r '.number')
url=$(printf '%s' "$created" | jq -r '.url')
old_head=$(printf '%s' "$created" | jq -r '.head_sha')
FULL_CI_SCENARIO_EVIDENCE=$(jq -cn --argjson number "$number" --arg url "$url" \
    --arg base "$base_sha" --arg head "$old_head" \
    '{pr: $number, pr_url: $url, base_sha: $base, old_head_sha: $head}')

full_ci_add_labels "$number" '["queue"]'
candidate=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "no candidate branch appeared" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
candidate_sha=$(printf '%s' "$candidate" | jq -r '.candidate_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg c "$candidate_sha" '. + {candidate_sha: $c}')

# Wait for the old candidate's check to actually be running. Pushing before it
# starts would not test cancellation of a live run.
full_ci_wait_check_status "$candidate_sha" 'sandbox-verify / fast' in_progress 300 >/dev/null || {
    full_ci_scenario_timed_out "the candidate check never entered in_progress" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}

# Capture the workflow run that actually entered in_progress. The later
# cancellation must be proven on this exact run id, not on any run for the SHA.
old_run=$(full_ci_wait_workflow_run_sha_status "$candidate_sha" in_progress 60) || {
    full_ci_scenario_timed_out "the candidate check was running but no in_progress workflow run was found" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
old_run_id=$(full_ci_workflow_run_field "$old_run" id)
case "$old_run_id" in
    '' | *[!0-9]*)
        full_ci_scenario_timed_out "the in_progress workflow run has no usable id" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
esac
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson id "$old_run_id" '. + {old_run_id: $id}')

new_head=$(full_ci_push_to_pr_branch "$number" '{".sandbox-e2e/s4-pushed.txt": "pushed while verifying\n"}')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg h "$new_head" '. + {new_head_sha: $h}')

full_ci_wait_label_absent "$number" queue 300 >/dev/null || {
    full_ci_scenario_fail "queue label was not removed after the external push" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
comment=$(full_ci_wait_comment "$number" 'new commits were pushed' "$app_id" 120) || {
    full_ci_scenario_fail "no MergeSpan comment explained the external push" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}

# The superseded candidate might briefly complete; it must not merge. Confirm
# the PR remains unmerged with the new head for a stable window, and that its
# head is still B' (nothing merged it behind the queue).
deadline=$(full_ci_deadline_after 60)
while [ "$(date -u '+%s')" -lt "$deadline" ]; do
    pr=$(full_ci_pr_json "$number")
    if printf '%s' "$pr" | jq -e '.merged == true' >/dev/null; then
        full_ci_scenario_fail "the old candidate merged the new head" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
    fi
    head_now=$(printf '%s' "$pr" | jq -r '.head.sha')
    if [ "$head_now" != "$new_head" ]; then
        full_ci_scenario_fail "the PR head moved unexpectedly during verification" \
            "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg h "$head_now" '. + {observed_head_sha: $h}')" \
            "{\"pr\":\"$url\"}"
        exit 0
    fi
    full_ci_sleep
done

# The candidate branch for the superseded generation must be cleaned up, and
# the old run must reach a completed state (cancel is reflected as a completed
# run with conclusion cancelled). Both are observable on GitHub.
candidate_gone_rc=0
full_ci_wait_candidate_gone "$number" 120 >/dev/null || candidate_gone_rc=$?
case "$candidate_gone_rc" in
    0) ;;
    2)
        full_ci_scenario_not_configured "could not prove the superseded candidate branch absent (API error); absence is unverified" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    *)
        full_ci_scenario_fail "the superseded candidate branch was not deleted" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
esac
run=$(full_ci_wait_workflow_run_id_terminal "$old_run_id" 300) || {
    full_ci_scenario_timed_out "the superseded candidate run did not reach a terminal state" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
run_head=$(full_ci_workflow_run_field "$run" head_sha)
if [ "$run_head" != "$candidate_sha" ]; then
    full_ci_scenario_fail "the terminal workflow run belongs to $run_head, not the captured candidate" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg h "$run_head" '. + {observed_run_head_sha: $h}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
run_conclusion=$(full_ci_run_conclusion "$run")
if ! full_ci_run_was_cancelled "$run"; then
    full_ci_scenario_fail "the superseded candidate run concluded '$run_conclusion', not cancelled" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg conclusion "$run_conclusion" --argjson id "$old_run_id" '. + {old_run: {id: $id, conclusion: $conclusion}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
trap - EXIT
full_ci_scenario_pass "external push dequeued the PR, cancelled the old run and did not merge the new head" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --arg conclusion "$run_conclusion" --argjson id "$old_run_id" --arg comment "$comment" \
        '. + {old_run: {id: $id, conclusion: $conclusion}, comment: $comment, merged: false}')" \
    "{\"pr\":\"$url\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$old_run_id\"}"

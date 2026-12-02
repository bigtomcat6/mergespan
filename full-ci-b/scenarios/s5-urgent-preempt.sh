#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S5 — urgent preemption.
#
# PR A is queued and its candidate check is observably in_progress. Only then is
# `urgent` added to PR B. Expected GitHub-observable behavior:
#   - A's running candidate is cancelled (its workflow run ends cancelled);
#   - A's mergespan check returns to a queued position (requeued);
#   - B is processed first and merges, with a correct merge parent/tree;
#   - A later builds a new candidate and merges, with a correct parent/tree.
#
# Adding urgent before A's check runs would not test cancellation.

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

full_ci_scenario_title() { printf 'S5 urgent 抢占'; }
full_ci_scenario_expectation() {
    printf 'The running candidate is cancelled, urgent merges first, and the interrupted PR is requeued and later merged.'
}

full_ci_scenario_init S5
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

base_sha=$FULL_CI_BASE_SHA
# The two PRs must not share a changed path: after the urgent PR merges, the
# interrupted PR has to rebuild on the new base without a conflict of its own.
files_a=$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/sleep": "150\n",
    ".sandbox-e2e/s5-preempted.txt": ("urgent preemption fixture " + $run + "\n")
}')
created_a=$(full_ci_create_pr_with_files s5 old "$files_a" "preempted by urgent")
number_a=$(printf '%s' "$created_a" | jq -r '.number')
url_a=$(printf '%s' "$created_a" | jq -r '.url')
head_a=$(printf '%s' "$created_a" | jq -r '.head_sha')

created_b=$(full_ci_create_pr_with_files s5 urgent "$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/s5-urgent.txt": ("urgent fixture " + $run + "\n")
}')" "urgent")
number_b=$(printf '%s' "$created_b" | jq -r '.number')
url_b=$(printf '%s' "$created_b" | jq -r '.url')

FULL_CI_SCENARIO_EVIDENCE=$(jq -cn \
    --argjson a "$number_a" --arg url_a "$url_a" --arg head_a "$head_a" \
    --argjson b "$number_b" --arg url_b "$url_b" --arg base "$base_sha" \
    '{old_pr: {number: $a, url: $url_a, head_sha: $head_a},
      urgent_pr: {number: $b, url: $url_b},
      base_sha: $base}')

full_ci_add_labels "$number_a" '["queue"]'
candidate_a=$(full_ci_wait_candidate "$number_a" 300) || {
    full_ci_scenario_timed_out "no candidate appeared for the preempted PR" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
old_candidate=$(printf '%s' "$candidate_a" | jq -r '.candidate_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg c "$old_candidate" '. + {old_candidate_sha: $c}')

full_ci_wait_check_status "$old_candidate" 'sandbox-verify / fast' in_progress 300 >/dev/null || {
    full_ci_scenario_timed_out "the old candidate check never entered in_progress" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}

# Capture the workflow run that actually entered in_progress. The later
# cancellation must be proven on this exact run id, not on any run for the SHA.
old_run=$(full_ci_wait_workflow_run_sha_status "$old_candidate" in_progress 60) || {
    full_ci_scenario_timed_out "the candidate check was running but no in_progress workflow run was found" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
run_id=$(full_ci_workflow_run_field "$old_run" id)
case "$run_id" in
    '' | *[!0-9]*)
        full_ci_scenario_timed_out "the in_progress workflow run has no usable id" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
        exit 0
        ;;
esac
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson id "$run_id" '. + {old_run_id: $id}')

# Confirm MergeSpan shows the old PR as validating, then add urgent.
checks_a=$(full_ci_list_check_runs "$head_a")
if ! full_ci_check_run_summary "$checks_a" mergespan | grep -q 'Required checks running'; then
    full_ci_scenario_fail "the mergespan check did not report the candidate as validating" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
fi
full_ci_add_labels "$number_b" '["queue","urgent"]'

# The old candidate's workflow run must end cancelled. An ordinary failure is a
# different observation and fails this scenario.
run=$(full_ci_wait_workflow_run_id_terminal "$run_id" 300) || {
    full_ci_scenario_timed_out "the old candidate run did not reach a terminal state" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
run_head=$(full_ci_workflow_run_field "$run" head_sha)
if [ "$run_head" != "$old_candidate" ]; then
    full_ci_scenario_fail "the terminal workflow run belongs to $run_head, not the captured candidate" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg h "$run_head" '. + {observed_run_head_sha: $h}')" \
        "{\"pr\":\"$url_a\"}"
    exit 0
fi
run_conclusion=$(full_ci_run_conclusion "$run")
if ! full_ci_run_was_cancelled "$run"; then
    full_ci_scenario_fail "the old candidate run concluded '$run_conclusion', not cancelled" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg conclusion "$run_conclusion" --argjson id "$run_id" '. + {old_run: {id: $id, conclusion: $conclusion}}')" \
        "{\"pr\":\"$url_a\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$run_id\"}"
    exit 0
fi

# Requeue evidence: the mergespan check on A usually returns to a queued
# position. The rebuilt candidate below is the authoritative proof if that
# short-lived summary is missed between polls.
requeue_summary=1
if ! full_ci_wait_check_summary "$head_a" mergespan 'Queued at position' 60 >/dev/null; then
    requeue_summary=0
    full_ci_scenario_caveat "queued-position summary was not observed within 60s; requeue is proven by the rebuilt candidate and final merge"
fi

# The urgent candidate is built against the still-current base while A is
# being cleaned up. Wait for the real candidate before it can merge.
urgent=$(full_ci_wait_candidate "$number_b" 300) || {
    full_ci_scenario_timed_out "the urgent PR never produced a candidate" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
}
urgent_candidate=$(printf '%s' "$urgent" | jq -r '.candidate_sha')
urgent_tree=$(printf '%s' "$urgent" | jq -r '.candidate_tree_sha')
urgent_base=$(printf '%s' "$urgent" | jq -r '.base_sha')

full_ci_wait_pr_merged "$number_b" 900 >/dev/null || {
    full_ci_scenario_timed_out "the urgent PR did not merge" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
}
b_pr=$(full_ci_pr_json "$number_b")
b_merged_at=$(printf '%s' "$b_pr" | jq -r '.merged_at // empty')
if ! urgent_verify=$(full_ci_verify_merge "$number_b" "$urgent_base" "$urgent_tree"); then
    full_ci_scenario_fail "the urgent merge parent/tree do not match" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
fi

a_pr_after_b=$(full_ci_pr_json "$number_a")
a_merged_at=$(printf '%s' "$a_pr_after_b" | jq -r '.merged_at // empty')
if [ -n "$a_merged_at" ] && [ -n "$b_merged_at" ] && [[ "$a_merged_at" < "$b_merged_at" ]]; then
    full_ci_scenario_fail "the interrupted PR merged before the urgent PR, so ordering was not proven" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg a "$a_merged_at" --arg b "$b_merged_at" '. + {a_merged_at: $a, b_merged_at: $b}')" \
        "{\"pr\":\"$url_a\"}"
    exit 0
fi

# The interrupted PR is rebuilt from the new base and merges.
rebuilt=$(full_ci_wait_candidate "$number_a" 300) || {
    full_ci_scenario_timed_out "the interrupted PR never got a rebuilt candidate" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "${new_candidate:-}" '. + {new_candidate_sha: $c}')" \
        "{\"pr\":\"$url_a\"}"
    exit 0
}
new_candidate=$(printf '%s' "$rebuilt" | jq -r '.candidate_sha')
new_tree=$(printf '%s' "$rebuilt" | jq -r '.candidate_tree_sha')
new_base=$(printf '%s' "$rebuilt" | jq -r '.base_sha')
if [ "$new_candidate" = "$old_candidate" ]; then
    full_ci_scenario_fail "the interrupted PR reused the cancelled candidate SHA" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
fi
full_ci_wait_pr_merged "$number_a" 900 >/dev/null || {
    full_ci_scenario_timed_out "the requeued PR did not merge" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg c "$new_candidate" '. + {new_candidate_sha: $c}')" \
        "{\"pr\":\"$url_a\"}"
    exit 0
}
# The rebuilt candidate's two parents are {new base, PR head}; the final squash
# must have exactly one parent equal to that new base and the candidate tree.
if ! full_ci_verify_merge "$number_a" "$new_base" "$new_tree" >/dev/null; then
    full_ci_scenario_fail "the requeued PR merged with the wrong parent/tree" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
fi
trap - EXIT
full_ci_scenario_pass "urgent preempted the running candidate, merged first, and the interrupted PR requeued and merged" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --argjson id "$run_id" --arg conclusion "$run_conclusion" \
        --arg new "$new_candidate" --arg urgent_candidate "$urgent_candidate" \
        --argjson urgent "$urgent_verify" \
        --argjson requeue_summary "$requeue_summary" \
        --arg a_merged_at "$a_merged_at" --arg b_merged_at "$b_merged_at" \
        '. + {old_run: {id: $id, conclusion: $conclusion},
              new_candidate_sha: $new, requeued: true,
              urgent_candidate_sha: $urgent_candidate,
              requeue_summary_observed: ($requeue_summary == 1),
              urgent_merged_at: $b_merged_at, interrupted_merged_at: $a_merged_at,
              urgent_merge: $urgent}')" \
    "{\"pr\":\"$url_a\",\"urgent_pr\":\"$url_b\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$run_id\"}"

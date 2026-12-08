#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S5 — urgent waits behind the active candidate.
#
# PR A is queued and its candidate check is observably in_progress. PR B and
# then PR C queue normally behind it, then `urgent` is added to C. Expected
# GitHub-observable behavior:
#   - A's original workflow run is neither cancelled nor replaced; the run
#     captured while in_progress concludes success on the same run id;
#   - A merges with its original candidate parent/tree;
#   - C (urgent) is built against the base A leaves and merges next;
#   - B is built against the base C leaves and merges last;
#   - while A runs, B's queued check reports position 2 because C took the
#     urgent front slot.
#
# Adding urgent before A's check runs would not prove that the active candidate
# survives a live urgent promotion.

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

full_ci_scenario_title() { printf 'S5 紧急插队不打断当前候选'; }
full_ci_scenario_expectation() {
    printf 'The active candidate finishes and merges first, urgent merges next, and the ordinary waiting PR merges last.'
}

full_ci_scenario_init S5
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

base_sha=$FULL_CI_BASE_SHA
# The three PRs must not share a changed path: each later candidate is built on
# the base its predecessor leaves without a conflict of its own. Only A carries
# the sleep control file, and its 180 seconds leaves margin for B and C to
# queue and for C's urgent label to be observed before A's run ends.
files_a=$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/sleep": "180\n",
    ".sandbox-e2e/s5-active.txt": ("urgent behind active fixture " + $run + "\n")
}')
created_a=$(full_ci_create_pr_with_files s5 active "$files_a" "active candidate before urgent")
number_a=$(printf '%s' "$created_a" | jq -r '.number')
url_a=$(printf '%s' "$created_a" | jq -r '.url')
head_a=$(printf '%s' "$created_a" | jq -r '.head_sha')

created_b=$(full_ci_create_pr_with_files s5 ordinary "$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/s5-ordinary.txt": ("ordinary waiting fixture " + $run + "\n")
}')" "ordinary waiting PR")
number_b=$(printf '%s' "$created_b" | jq -r '.number')
url_b=$(printf '%s' "$created_b" | jq -r '.url')
head_b=$(printf '%s' "$created_b" | jq -r '.head_sha')

created_c=$(full_ci_create_pr_with_files s5 urgent "$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/s5-urgent.txt": ("urgent fixture " + $run + "\n")
}')" "urgent waiting PR")
number_c=$(printf '%s' "$created_c" | jq -r '.number')
url_c=$(printf '%s' "$created_c" | jq -r '.url')
head_c=$(printf '%s' "$created_c" | jq -r '.head_sha')

FULL_CI_SCENARIO_EVIDENCE=$(jq -cn \
    --argjson a "$number_a" --arg url_a "$url_a" --arg head_a "$head_a" \
    --argjson b "$number_b" --arg url_b "$url_b" --arg head_b "$head_b" \
    --argjson c "$number_c" --arg url_c "$url_c" --arg head_c "$head_c" \
    --arg base "$base_sha" \
    '{active_pr: {number: $a, url: $url_a, head_sha: $head_a},
      ordinary_pr: {number: $b, url: $url_b, head_sha: $head_b},
      urgent_pr: {number: $c, url: $url_c, head_sha: $head_c},
      base_sha: $base}')

full_ci_add_labels "$number_a" '["queue"]'
candidate_a=$(full_ci_wait_candidate "$number_a" 300) || {
    full_ci_scenario_timed_out "no candidate appeared for the active PR" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
active_candidate=$(printf '%s' "$candidate_a" | jq -r '.candidate_sha')
active_base=$(printf '%s' "$candidate_a" | jq -r '.base_sha')
active_tree=$(printf '%s' "$candidate_a" | jq -r '.candidate_tree_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg c "$active_candidate" --arg b "$active_base" --arg t "$active_tree" \
    '. + {active_candidate_sha: $c, active_candidate_base_sha: $b, active_candidate_tree_sha: $t}')

full_ci_wait_check_status "$active_candidate" 'sandbox-verify / fast' in_progress 300 >/dev/null || {
    full_ci_scenario_timed_out "the active candidate check never entered in_progress" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}

# Capture the workflow run that actually entered in_progress. The no-interrupt
# proof must hold on this exact run id, not on any run for the SHA.
active_run=$(full_ci_wait_workflow_run_sha_status "$active_candidate" in_progress 60) || {
    full_ci_scenario_timed_out "the active candidate check was running but no in_progress workflow run was found" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
run_id=$(full_ci_workflow_run_field "$active_run" id)
case "$run_id" in
    '' | *[!0-9]*)
        full_ci_scenario_timed_out "the in_progress workflow run has no usable id" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
        exit 0
        ;;
esac
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson id "$run_id" '. + {active_run_id: $id}')

# B queues normally behind A; C also queues, then urgent moves C ahead of B
# while A keeps running.
full_ci_add_labels "$number_b" '["queue"]'
full_ci_wait_check_summary "$head_b" mergespan 'Queued at position' 120 >/dev/null || {
    full_ci_scenario_timed_out "the ordinary PR never showed a queued position" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
}
full_ci_add_labels "$number_c" '["queue"]'
full_ci_wait_check_summary "$head_c" mergespan 'Queued at position 2' 120 >/dev/null || {
    full_ci_scenario_timed_out "the urgent PR was not initially waiting behind the ordinary PR" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_c\"}"
    exit 0
}

checks_a=$(full_ci_list_check_runs "$head_a")
if ! full_ci_check_run_summary "$checks_a" mergespan | grep -q 'Required checks running'; then
    full_ci_scenario_fail "the mergespan check did not report the active candidate as validating" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
fi
full_ci_add_labels "$number_c" '["urgent"]'

# B moves to position 2 without A being interrupted. This is the waiting-order
# proof for urgent: C took the front of the waiting queue, not A's slot.
full_ci_wait_check_summary "$head_b" mergespan 'Queued at position 2' 120 >/dev/null || {
    full_ci_scenario_fail "the ordinary PR did not report position 2 after urgent moved ahead of it" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
}
b_queued_position=2

# C's promotion has now been observed, so the same original A run must still be
# in_progress. Requiring success here instead would also accept the old
# merging-stage behavior, where urgent arrived only after A's checks had
# already completed.
active_run_after=$(full_ci_get_workflow_run "$run_id") || {
    full_ci_scenario_timed_out "the original active run could not be re-read after urgent promotion" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
active_run_id_after=$(full_ci_workflow_run_field "$active_run_after" id)
active_run_status_after=$(full_ci_workflow_run_field "$active_run_after" status)
if [ "$active_run_id_after" != "$run_id" ] || [ "$active_run_status_after" != in_progress ]; then
    full_ci_scenario_fail "the original active run was $active_run_status_after (id $active_run_id_after) after urgent promotion, not in_progress on the captured run" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson id "$run_id" --arg observed "$active_run_id_after" --arg status "$active_run_status_after" '. + {active_run_after_urgent: {expected_id: $id, observed_id: $observed, status: $status}}')" \
        "{\"pr\":\"$url_a\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$run_id\"}"
    exit 0
fi

# The original run must finish successfully on the captured id. A cancellation
# is a regression: urgent used to interrupt this run.
run=$(full_ci_wait_workflow_run_id_terminal "$run_id" 600) || {
    full_ci_scenario_timed_out "the original active run did not reach a terminal state" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
run_head=$(full_ci_workflow_run_field "$run" head_sha)
if [ "$run_head" != "$active_candidate" ]; then
    full_ci_scenario_fail "the terminal workflow run belongs to $run_head, not the captured active candidate" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg h "$run_head" '. + {observed_run_head_sha: $h}')" \
        "{\"pr\":\"$url_a\"}"
    exit 0
fi
run_conclusion=$(full_ci_run_conclusion "$run")
if full_ci_run_was_cancelled "$run"; then
    full_ci_scenario_fail "the original active run was cancelled; urgent must not interrupt it" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson id "$run_id" '. + {active_run: {id: $id, conclusion: "cancelled"}}')" \
        "{\"pr\":\"$url_a\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$run_id\"}"
    exit 0
fi
if [ "$run_conclusion" != success ]; then
    full_ci_scenario_fail "the original active run concluded '$run_conclusion', not success" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg conclusion "$run_conclusion" --argjson id "$run_id" '. + {active_run: {id: $id, conclusion: $conclusion}}')" \
        "{\"pr\":\"$url_a\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$run_id\"}"
    exit 0
fi

# A merges with its original candidate parent/tree.
full_ci_wait_pr_merged "$number_a" 600 >/dev/null || {
    full_ci_scenario_timed_out "the active PR did not merge normally" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
}
a_pr=$(full_ci_pr_json "$number_a")
a_merge_sha=$(printf '%s' "$a_pr" | jq -r '.merge_commit_sha // empty')
if ! active_merge=$(full_ci_verify_merge "$number_a" "$active_base" "$active_tree"); then
    full_ci_scenario_fail "the active merge parent/tree do not match its original candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_a\"}"
    exit 0
fi

# C is built on the base A leaves, proving the urgent PR starts only after the
# active merge.
urgent=$(full_ci_wait_candidate "$number_c" 300) || {
    full_ci_scenario_timed_out "the urgent PR never produced a candidate" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_c\"}"
    exit 0
}
urgent_candidate=$(printf '%s' "$urgent" | jq -r '.candidate_sha')
urgent_base=$(printf '%s' "$urgent" | jq -r '.base_sha')
urgent_tree=$(printf '%s' "$urgent" | jq -r '.candidate_tree_sha')
if [ "$urgent_base" != "$a_merge_sha" ]; then
    full_ci_scenario_fail "the urgent candidate was built on $urgent_base, not the active merge $a_merge_sha" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg base "$urgent_base" --arg a "$a_merge_sha" '. + {urgent_candidate_base_sha: $base, active_merge_sha: $a}')" \
        "{\"pr\":\"$url_c\"}"
    exit 0
fi
full_ci_wait_pr_merged "$number_c" 600 >/dev/null || {
    full_ci_scenario_timed_out "the urgent PR did not merge second" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_c\"}"
    exit 0
}
c_pr=$(full_ci_pr_json "$number_c")
c_merge_sha=$(printf '%s' "$c_pr" | jq -r '.merge_commit_sha // empty')
if ! urgent_merge=$(full_ci_verify_merge "$number_c" "$urgent_base" "$urgent_tree"); then
    full_ci_scenario_fail "the urgent merge parent/tree do not match its candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_c\"}"
    exit 0
fi

# B is built on the base C leaves, proving the ordinary waiting PR merges last.
ordinary=$(full_ci_wait_candidate "$number_b" 300) || {
    full_ci_scenario_timed_out "the ordinary waiting PR never produced a candidate" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
}
ordinary_candidate=$(printf '%s' "$ordinary" | jq -r '.candidate_sha')
ordinary_base=$(printf '%s' "$ordinary" | jq -r '.base_sha')
ordinary_tree=$(printf '%s' "$ordinary" | jq -r '.candidate_tree_sha')
if [ "$ordinary_base" != "$c_merge_sha" ]; then
    full_ci_scenario_fail "the ordinary candidate was built on $ordinary_base, not the urgent merge $c_merge_sha" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg base "$ordinary_base" --arg c "$c_merge_sha" '. + {ordinary_candidate_base_sha: $base, urgent_merge_sha: $c}')" \
        "{\"pr\":\"$url_b\"}"
    exit 0
fi
full_ci_wait_pr_merged "$number_b" 600 >/dev/null || {
    full_ci_scenario_timed_out "the ordinary waiting PR did not merge last" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
}
if ! ordinary_merge=$(full_ci_verify_merge "$number_b" "$ordinary_base" "$ordinary_tree"); then
    full_ci_scenario_fail "the ordinary merge parent/tree do not match its candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url_b\"}"
    exit 0
fi

trap - EXIT
full_ci_scenario_pass "the active candidate finished normally, urgent merged second, and the ordinary waiting PR merged last" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --argjson id "$run_id" --arg conclusion "$run_conclusion" \
        --arg a_merge "$a_merge_sha" --arg c_merge "$c_merge_sha" \
        --arg active "$active_candidate" --arg urgent "$urgent_candidate" --arg ordinary "$ordinary_candidate" \
        --argjson b_position "$b_queued_position" \
        --argjson active_merge "$active_merge" \
        --argjson urgent_merge "$urgent_merge" \
        --argjson ordinary_merge "$ordinary_merge" \
        '. + {merge_order: ["active", "urgent", "ordinary"],
              active_run: {id: $id, conclusion: $conclusion, cancelled: false},
              active_merge_sha: $a_merge,
              urgent_merge_sha: $c_merge,
              ordinary_waiting_position_after_urgent: $b_position,
              candidates: {active: $active, urgent: $urgent, ordinary: $ordinary},
              merges: {active: $active_merge, urgent: $urgent_merge, ordinary: $ordinary_merge}}')" \
    "{\"pr\":\"$url_a\",\"urgent_pr\":\"$url_c\",\"ordinary_pr\":\"$url_b\",\"run\":\"https://github.com/$FULL_CI_REPO/actions/runs/$run_id\"}"

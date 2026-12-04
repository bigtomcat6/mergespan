#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario S8 — the single mutable App status comment.
#
# The fixture fails the required check without advancing the head. The scenario
# observes, in order:
#   1. the initial `mergespan` check as queued and then validating;
#   2. the failure on the candidate, the gate check failure and the first
#      App-authored v1 status comment;
#   3. a same-head re-add: a fresh queued/in_progress gate, no stale failure,
#      the same status-comment id and the same failure again;
#   4. a real fix on a new head: a fresh candidate, merge, and the same comment
#      id updated to `merged` with the merge SHA.
#
# The status comment's hidden v1 marker is parsed by
# lib/evidence.sh::full_ci_status_comments. The visible body and the gate check
# output must carry the actual failed check name and job URL so a reader can
# reach the failing run without the console. This scenario deliberately does
# not replace S3 (first-failure evidence) and does not rely on the optional S5
# queued-summary window; instead it requires the fresh same-head gate itself.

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

full_ci_scenario_title() { printf 'S8 状态评论生命周期'; }
full_ci_scenario_expectation() {
    printf 'One App status comment follows failure, same-head requeue, fixed-head merge, and names the failed check and job URL.'
}

full_ci_scenario_init S8
FULL_CI_SCENARIO_EVIDENCE='{}'
trap full_ci_scenario_on_exit EXIT

full_ci_scenario_suite primary nightly
full_ci_scenario_use_role primary || exit 0

# The queued and validating gate summaries are short-lived. A one-second poll
# makes the initial observation reliable without changing any workflow or
# browser-facing timing.
FULL_CI_POLL_SECONDS=1
export FULL_CI_POLL_SECONDS

base_sha=$FULL_CI_BASE_SHA
app_id=${SANDBOX_E2E_APP_ID:?}
check_name=$(full_ci_fixture_check_name | tr -d '\n')

# The old candidate branch must be gone before the same-head requeue; a
# surviving two-parent ref would otherwise satisfy the candidate waiter with
# the failed attempt's SHA and hide a missing rebuild.
s8_require_candidate_gone() {
    local when=$1 rc=0
    full_ci_wait_candidate_gone "$number" 120 >/dev/null || rc=$?
    case "$rc" in
        0) ;;
        2)
            full_ci_scenario_not_configured \
                "could not prove the $when candidate branch absent; cleanup is unverified" \
                "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
            exit 0
            ;;
        *)
            full_ci_scenario_fail "the $when candidate branch was not cleaned up before requeue" \
                "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
            exit 0
            ;;
    esac
}
files=$(jq -cn --arg run "$(full_ci_run_id)" '{
    ".sandbox-e2e/fail": "forced failure\n",
    ".sandbox-e2e/sleep": "25\n",
    ".sandbox-e2e/s8-status.txt": ("status comment lifecycle " + $run + "\n")
}')
created=$(full_ci_create_pr_with_files s8 status "$files" "status comment lifecycle")
number=$(printf '%s' "$created" | jq -r '.number')
url=$(printf '%s' "$created" | jq -r '.url')
head_sha=$(printf '%s' "$created" | jq -r '.head_sha')
# S5/S6 may already have advanced main in this suite; the candidate base, not
# the suite baseline, is the authoritative A for this PR.
base_sha=$(printf '%s' "$created" | jq -r '.base_sha')
FULL_CI_SCENARIO_EVIDENCE=$(jq -cn \
    --argjson number "$number" --arg url "$url" --arg base "$base_sha" --arg head "$head_sha" \
    '{pr: $number, pr_url: $url, base_sha: $base, head_sha: $head}')

full_ci_add_labels "$number" '["queue"]'

# 1. An idle queue can advance directly to Validating. If observed waiting,
# the fresh App check on the PR head must report its position.
checks=$(full_ci_wait_check_status_any "$head_sha" mergespan '^(queued|in_progress)$' 180) || {
    full_ci_scenario_timed_out "the mergespan check never reported queued or validating" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
queued_status=$(full_ci_check_run_status "$checks" mergespan)
queued_summary=$(full_ci_check_run_summary "$checks" mergespan)
queued_app=$(full_ci_check_run_app_id "$checks" mergespan)
if [ "$queued_app" != "$app_id" ] ||
    { [ "$queued_status" = queued ] && ! printf '%s' "$queued_summary" | grep -q 'Queued at position'; } ||
    { [ "$queued_status" = in_progress ] && ! printf '%s' "$queued_summary" | grep -Eqi 'validat|required checks running'; }; then
    full_ci_scenario_fail "the initial App gate reported neither a queued position nor validation" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg status "$queued_status" --arg app "$queued_app" --arg summary "$queued_summary" \
            '. + {initial_gate: {status: $status, app: $app, summary: $summary}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg status "$queued_status" --arg summary "$queued_summary" \
    '. + {initial_gate: {status: $status, summary: $summary}}')

candidate=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "no two-parent candidate appeared" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
candidate_sha=$(printf '%s' "$candidate" | jq -r '.candidate_sha')
candidate_tree=$(printf '%s' "$candidate" | jq -r '.candidate_tree_sha')
candidate_base=$(printf '%s' "$candidate" | jq -r '.base_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg c "$candidate_sha" --arg t "$candidate_tree" --arg b "$candidate_base" \
    '. + {first_candidate_sha: $c, first_candidate_tree_sha: $t, first_candidate_base_sha: $b}')

checks=$(full_ci_wait_check_status "$head_sha" mergespan in_progress 300) || {
    full_ci_scenario_timed_out "the mergespan check never became validating" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
validating_summary=$(full_ci_check_run_summary "$checks" mergespan)
validating_app=$(full_ci_check_run_app_id "$checks" mergespan)
if [ "$validating_app" != "$app_id" ] ||
    ! printf '%s' "$validating_summary" | grep -Eqi 'validat|required checks running'; then
    full_ci_scenario_fail "the gate did not report a validating App check" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg app "$validating_app" --arg summary "$validating_summary" \
            '. + {validating: {app: $app, summary: $summary}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg summary "$validating_summary" '. + {validating_summary: $summary}')

# If the implementation already publishes the status comment while queued or
# validating, it must be one App-authored comment with no failure residue. A
# missing comment here is allowed: the first failure below is the baseline.
comments=$(full_ci_list_comments "$number")
malformed=$(full_ci_malformed_status_comments "$comments" "$app_id")
if [ "$malformed" -gt 0 ]; then
    full_ci_scenario_fail "an App comment carried a missing or malformed v1 status marker" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
fi
statuses=$(full_ci_status_comments "$comments" "$app_id")
status_count=$(printf '%s' "$statuses" | jq 'length')
if [ "$status_count" -gt 1 ]; then
    full_ci_scenario_fail "more than one App status comment exists before the first failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --argjson count "$status_count" '. + {status_comment_count: $count}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
initial_status_id=''
if [ "$status_count" -eq 1 ]; then
    initial=$(printf '%s' "$statuses" | jq -c '.[0]')
    initial_state=$(printf '%s' "$initial" | jq -r '.state')
    initial_head=$(printf '%s' "$initial" | jq -r '.head')
    initial_candidate=$(printf '%s' "$initial" | jq -r '.candidate')
    initial_failed=$(printf '%s' "$initial" | jq '.failures | length')
    initial_updated=$(printf '%s' "$initial" | jq -r '.updated_at')
    if ! printf '%s' "$initial_state" | grep -Eq '^(queued|validating)$' ||
        [ "$initial_head" != "$head_sha" ] ||
        { [ -n "$initial_candidate" ] && [ "$initial_candidate" != "$candidate_sha" ]; } ||
        [ "$initial_failed" -ne 0 ] ||
        [ "$(full_ci_status_updated_at_verdict "$initial_updated")" != ok ]; then
        full_ci_scenario_fail "the pre-failure status comment does not match the current candidate" \
            "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson comment "$initial" \
                '. + {pre_failure_comment: $comment}')" \
            "{\"pr\":\"$url\"}"
        exit 0
    fi
    initial_status_id=$(printf '%s' "$initial" | jq -r '.id')
    FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --argjson id "$initial_status_id" --arg state "$initial_state" \
        '. + {initial_status_comment_id: $id, initial_status_state: $state}')
fi

# 2. The required check must actually fail on C and the gate must name it.
checks=$(full_ci_wait_check_completed "$candidate_sha" "$check_name" 900) || {
    full_ci_scenario_timed_out "the required Actions check never completed on the candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
required_conclusion=$(full_ci_check_run_conclusion "$checks" "$check_name")
required_app=$(full_ci_check_run_app_id "$checks" "$check_name")
job_url=$(full_ci_check_run_details_url "$checks" "$check_name")
if [ "$required_conclusion" != failure ] || [ "$required_app" != 15368 ] || [ -z "$job_url" ]; then
    full_ci_scenario_fail "the required check did not fail as trusted Actions check with a job URL" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg conclusion "$required_conclusion" --arg app "$required_app" --arg url "$job_url" \
            '. + {required_check: {conclusion: $conclusion, app: $app, details_url: $url}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg url "$job_url" '. + {first_job_url: $url}')

checks=$(full_ci_wait_check_completed "$head_sha" mergespan 300) || {
    full_ci_scenario_timed_out "the mergespan gate never completed after the required check failed" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
gate_conclusion=$(full_ci_check_run_conclusion "$checks" mergespan)
gate_app=$(full_ci_check_run_app_id "$checks" mergespan)
gate_title=$(full_ci_check_run_title "$checks" mergespan)
gate_summary=$(full_ci_check_run_summary "$checks" mergespan)
gate_details=$(full_ci_check_run_details_url "$checks" mergespan)
if [ "$gate_conclusion" != failure ] || [ "$gate_app" != "$app_id" ]; then
    full_ci_scenario_fail "the gate did not complete as a failed App check" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg conclusion "$gate_conclusion" --arg app "$gate_app" \
            '. + {gate: {conclusion: $conclusion, app: $app}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
# The output must identify the actual failed check and reachable job URL. The
# title and summary are one surface: either may carry the check name, but the
# summary must carry the URL so the failure is diagnosable without the console.
if ! printf '%s %s' "$gate_title" "$gate_summary" | grep -Fq "$check_name" ||
    ! printf '%s %s' "$gate_title" "$gate_summary" | grep -Eqi 'fail' ||
    ! printf '%s' "$gate_summary" | grep -Fq "$job_url" ||
    [ "$gate_details" != "$job_url" ]; then
    full_ci_scenario_fail "the failed gate output does not name the check, reason and job URL" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg title "$gate_title" --arg summary "$gate_summary" --arg details "$gate_details" \
            '. + {gate_output: {title: $title, summary: $summary, details_url: $details}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg title "$gate_title" --arg summary "$gate_summary" --arg details "$gate_details" \
    '. + {first_gate: {title: $title, summary: $summary, details_url: $details}}')

full_ci_wait_label_absent "$number" queue 300 >/dev/null || {
    full_ci_scenario_fail "queue label was not removed after the first failure" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
s8_require_candidate_gone "first-attempt"

# The first failure creates the one status comment (or updates the pre-failure
# one). Exactly one App-authored v1 marker is required.
status_rc=0
status_json=$(full_ci_wait_status_comment "$number" "$app_id" '^removed$' 180 "$candidate_sha") || status_rc=$?
case "$status_rc" in
    0) ;;
    2)
        full_ci_scenario_fail "the first failure produced more than one status comment" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    3)
        full_ci_scenario_fail "the first failure status marker is missing or malformed" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    *)
        full_ci_scenario_timed_out "no removed status comment appeared" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
esac
first_status_id=$(printf '%s' "$status_json" | jq -r '.id')
first_status_head=$(printf '%s' "$status_json" | jq -r '.head')
first_status_candidate=$(printf '%s' "$status_json" | jq -r '.candidate')
first_status_reason=$(printf '%s' "$status_json" | jq -r '.reason')
first_status_updated=$(printf '%s' "$status_json" | jq -r '.updated_at')
first_status_body=$(printf '%s' "$status_json" | jq -r '.body')
first_failed_count=$(printf '%s' "$status_json" | jq '.failures | length')
if [ -n "$initial_status_id" ] && [ "$first_status_id" != "$initial_status_id" ]; then
    full_ci_scenario_fail "the first failure replaced the status comment instead of updating it" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg before "$initial_status_id" --arg after "$first_status_id" \
            '. + {status_comment_ids: {before_failure: $before, after_failure: $after}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
if [ "$first_status_head" != "$head_sha" ] || [ "$first_status_candidate" != "$candidate_sha" ] ||
    [ "$first_status_reason" != "check_failed" ] || [ "$first_failed_count" -lt 1 ] ||
    [ "$(full_ci_status_marker_keys_verdict "$status_json")" != ok ] ||
    [ "$(full_ci_status_updated_at_verdict "$first_status_updated")" != ok ]; then
    full_ci_scenario_fail "the removed status marker does not carry the current head, candidate, reason and update time" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson comment "$status_json" \
            '. + {first_failure_comment: $comment}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
if ! printf '%s' "$status_json" | jq -e --arg name "$check_name" --arg url "$job_url" \
    '[.failures[] | select(.name == $name and .details_url == $url)] | length >= 1' >/dev/null ||
    ! printf '%s' "$first_status_body" | grep -Fq "$check_name" ||
    ! printf '%s' "$first_status_body" | grep -Fq "$job_url"; then
    full_ci_scenario_fail "the removed status comment does not name the actual check and job URL" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson comment "$status_json" \
            '. + {first_failure_comment: $comment}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --argjson id "$first_status_id" --arg updated "$first_status_updated" --argjson comment "$status_json" \
    '. + {first_status_comment_id: $id, first_status_updated_at: $updated, first_failure_comment: $comment}')

# 3. Re-add the queue without advancing the head. The gate must start a fresh
# cycle on the same head and must not retain the prior completed failure.
pr=$(full_ci_pr_json "$number")
head_before=$(printf '%s' "$pr" | jq -r '.head.sha')
if [ "$head_before" != "$head_sha" ]; then
    full_ci_scenario_fail "the PR head moved before the same-head requeue" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg head "$head_before" '. + {observed_head_sha: $head}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
full_ci_add_labels "$number" '["queue"]'

fresh_rc=0
checks=$(full_ci_wait_check_status_any "$head_sha" mergespan '^(queued|in_progress)$' 300) || fresh_rc=$?
if [ "$fresh_rc" -ne 0 ]; then
    full_ci_scenario_timed_out "the same-head requeue never produced a fresh queued or in_progress gate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
fi
fresh_status=$(full_ci_check_run_status "$checks" mergespan)
fresh_conclusion=$(full_ci_check_run_conclusion "$checks" mergespan)
fresh_summary=$(full_ci_check_run_summary "$checks" mergespan)
fresh_app=$(full_ci_check_run_app_id "$checks" mergespan)
if [ -n "$fresh_conclusion" ] || [ "$fresh_app" != "$app_id" ] ||
    printf '%s' "$fresh_summary" | grep -Eqi 'failed|removed from the queue'; then
    full_ci_scenario_fail "the same-head requeue retained a stale failure" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg status "$fresh_status" --arg conclusion "$fresh_conclusion" \
            --arg summary "$fresh_summary" --arg app "$fresh_app" \
            '. + {fresh_gate: {status: $status, conclusion: $conclusion, summary: $summary, app: $app}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg status "$fresh_status" --arg summary "$fresh_summary" \
    '. + {fresh_gate: {status: $status, summary: $summary}}')

candidate2=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "the same-head requeue did not rebuild a candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
candidate2_sha=$(printf '%s' "$candidate2" | jq -r '.candidate_sha')
candidate2_tree=$(printf '%s' "$candidate2" | jq -r '.candidate_tree_sha')
candidate2_base=$(printf '%s' "$candidate2" | jq -r '.base_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg c "$candidate2_sha" --arg t "$candidate2_tree" --arg b "$candidate2_base" \
    '. + {second_candidate_sha: $c, second_candidate_tree_sha: $t, second_candidate_base_sha: $b}')

# The rebuilt candidate must actually run the required check again. Waiting for
# an in_progress run prevents an old completed failure on the same SHA from
# being mistaken for a fresh attempt.
full_ci_wait_check_status "$candidate2_sha" "$check_name" in_progress 300 >/dev/null || {
    full_ci_scenario_timed_out "the rebuilt candidate's required check never entered in_progress" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}

status_rc=0
status_json=$(full_ci_wait_status_comment "$number" "$app_id" '^(queued|validating)$' 180 "$candidate2_sha" "" 1) || status_rc=$?
case "$status_rc" in
    0) ;;
    2)
        full_ci_scenario_fail "the same-head requeue created a second status comment" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    3)
        full_ci_scenario_fail "the same-head requeue produced a malformed status marker" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    *)
        full_ci_scenario_timed_out "the same-head requeue status comment never returned to queued/validating" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
esac
requeue_id=$(printf '%s' "$status_json" | jq -r '.id')
requeue_head=$(printf '%s' "$status_json" | jq -r '.head')
requeue_candidate=$(printf '%s' "$status_json" | jq -r '.candidate')
requeue_reason=$(printf '%s' "$status_json" | jq -r '.reason')
requeue_failed=$(printf '%s' "$status_json" | jq '.failures | length')
requeue_updated=$(printf '%s' "$status_json" | jq -r '.updated_at')
if [ "$requeue_id" != "$first_status_id" ] || [ "$requeue_head" != "$head_sha" ] ||
    [ "$requeue_candidate" != "$candidate2_sha" ] || [ "$requeue_failed" -ne 0 ] ||
    [ "$requeue_reason" = "check_failed" ] ||
    [ "$(full_ci_status_marker_keys_verdict "$status_json")" != ok ] ||
    [ "$(full_ci_status_updated_at_verdict "$requeue_updated")" != ok ]; then
    full_ci_scenario_fail "the same-head requeue did not clear the stale failure on the same comment" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson comment "$status_json" \
            '. + {requeue_comment: $comment}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --argjson id "$requeue_id" --arg updated "$requeue_updated" --argjson comment "$status_json" \
    '. + {requeue_status_comment_id: $id, requeue_status_updated_at: $updated, requeue_comment: $comment}')

# The same fixture fails the rebuilt candidate again. The same status comment
# must explain the new run, not the old one.
checks=$(full_ci_wait_check_completed "$candidate2_sha" "$check_name" 900) || {
    full_ci_scenario_timed_out "the rebuilt candidate check never completed" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
second_conclusion=$(full_ci_check_run_conclusion "$checks" "$check_name")
second_app=$(full_ci_check_run_app_id "$checks" "$check_name")
job_url2=$(full_ci_check_run_details_url "$checks" "$check_name")
if [ "$second_conclusion" != failure ] || [ "$second_app" != 15368 ] || [ -z "$job_url2" ]; then
    full_ci_scenario_fail "the rebuilt candidate did not fail again as an Actions check with a job URL" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg conclusion "$second_conclusion" --arg app "$second_app" --arg url "$job_url2" \
            '. + {second_required_check: {conclusion: $conclusion, app: $app, details_url: $url}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
checks=$(full_ci_wait_check_completed "$head_sha" mergespan 300) || {
    full_ci_scenario_timed_out "the gate never completed after the rebuilt candidate failed" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
second_gate_conclusion=$(full_ci_check_run_conclusion "$checks" mergespan)
second_gate_summary=$(full_ci_check_run_summary "$checks" mergespan)
second_gate_details=$(full_ci_check_run_details_url "$checks" mergespan)
if [ "$second_gate_conclusion" != failure ] ||
    ! printf '%s' "$second_gate_summary" | grep -Fq "$check_name" ||
    ! printf '%s' "$second_gate_summary" | grep -Fq "$job_url2" ||
    [ "$second_gate_details" != "$job_url2" ]; then
    full_ci_scenario_fail "the second gate failure does not name the new check run" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg summary "$second_gate_summary" --arg details "$second_gate_details" \
            '. + {second_gate: {summary: $summary, details_url: $details}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
full_ci_wait_label_absent "$number" queue 300 >/dev/null || {
    full_ci_scenario_fail "queue label was not removed after the second failure" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
s8_require_candidate_gone "second-attempt"
status_rc=0
status_json=$(full_ci_wait_status_comment "$number" "$app_id" '^removed$' 180 "$candidate2_sha") || status_rc=$?
case "$status_rc" in
    0) ;;
    2)
        full_ci_scenario_fail "the second failure created a second status comment" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    3)
        full_ci_scenario_fail "the second failure status marker is missing or malformed" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    *)
        full_ci_scenario_timed_out "the second failure did not update the status comment" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
esac
second_id=$(printf '%s' "$status_json" | jq -r '.id')
second_head=$(printf '%s' "$status_json" | jq -r '.head')
second_candidate=$(printf '%s' "$status_json" | jq -r '.candidate')
second_reason=$(printf '%s' "$status_json" | jq -r '.reason')
second_updated=$(printf '%s' "$status_json" | jq -r '.updated_at')
second_body=$(printf '%s' "$status_json" | jq -r '.body')
if [ "$second_id" != "$first_status_id" ] || [ "$second_head" != "$head_sha" ] ||
    [ "$second_candidate" != "$candidate2_sha" ] || [ "$second_reason" != "check_failed" ] ||
    [ "$second_updated" = "$first_status_updated" ] ||
    ! printf '%s' "$status_json" | jq -e --arg name "$check_name" --arg url "$job_url2" \
        '[.failures[] | select(.name == $name and .details_url == $url)] | length >= 1' >/dev/null ||
    ! printf '%s' "$second_body" | grep -Fq "$job_url2" ||
    printf '%s' "$second_body" | grep -Fq "$job_url" ||
    [ "$(full_ci_status_updated_at_verdict "$second_updated")" != ok ]; then
    full_ci_scenario_fail "the second failure did not update the same comment to the new run" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson comment "$status_json" \
            '. + {second_failure_comment: $comment}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg url "$job_url2" --arg updated "$second_updated" --argjson comment "$status_json" \
    '. + {second_job_url: $url, second_status_updated_at: $updated, second_failure_comment: $comment}')

# 4. Fix the actual failure with a new head, then requeue. Deleting the fail
# control is the fix; it exercises the deletion tree entry, not a workaround.
new_head=$(full_ci_push_to_pr_branch "$number" \
    "$(jq -cn --arg run "$(full_ci_run_id)" '{
        ".sandbox-e2e/fail": null,
        ".sandbox-e2e/sleep": "0\n",
        ".sandbox-e2e/s8-fixed.txt": ("status comment fixed " + $run + "\n")
    }')") || {
    full_ci_scenario_fail "the fix commit could not be pushed" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
if [ "$new_head" = "$head_sha" ]; then
    full_ci_scenario_fail "the fix did not advance the pull request head" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg head "$new_head" '. + {fixed_head_sha: $head}')

full_ci_add_labels "$number" '["queue"]'
candidate3=$(full_ci_wait_candidate "$number" 300) || {
    full_ci_scenario_timed_out "the fixed head did not produce a candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
candidate3_sha=$(printf '%s' "$candidate3" | jq -r '.candidate_sha')
candidate3_tree=$(printf '%s' "$candidate3" | jq -r '.candidate_tree_sha')
candidate3_base=$(printf '%s' "$candidate3" | jq -r '.base_sha')
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg c "$candidate3_sha" --arg t "$candidate3_tree" --arg b "$candidate3_base" \
    '. + {final_candidate_sha: $c, final_candidate_tree_sha: $t, final_candidate_base_sha: $b}')

checks=$(full_ci_wait_check_completed "$candidate3_sha" "$check_name" 900) || {
    full_ci_scenario_timed_out "the fixed candidate check never completed" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
fixed_conclusion=$(full_ci_check_run_conclusion "$checks" "$check_name")
if [ "$fixed_conclusion" != success ]; then
    full_ci_scenario_fail "the fixed candidate check concluded '$fixed_conclusion', not success" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --arg conclusion "$fixed_conclusion" \
            '. + {fixed_required_conclusion: $conclusion}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi

full_ci_wait_pr_merged "$number" 900 >/dev/null || {
    full_ci_scenario_timed_out "the fixed PR did not merge" "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
pr=$(full_ci_pr_json "$number")
merge_sha=$(printf '%s' "$pr" | jq -r '.merge_commit_sha // empty')
if ! merge_evidence=$(full_ci_verify_merge "$number" "$candidate3_base" "$candidate3_tree"); then
    full_ci_scenario_fail "the fixed merge parent/tree do not match the final candidate" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
fi
if [ -z "$merge_sha" ]; then
    full_ci_scenario_fail "the merged PR has no merge commit SHA" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
fi

# A completed/success gate is not terminal evidence: the same attempt can say
# "Validation passed; merge pending" before the squash. Only after the PR read
# back a merge SHA do we require a completed success summary naming that SHA.
checks=$(full_ci_wait_check_completed_summary "$new_head" mergespan "$merge_sha" 300) || {
    full_ci_scenario_timed_out "the gate never reported the confirmed merge SHA on the fixed head" \
        "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
    exit 0
}
merged_gate_conclusion=$(full_ci_check_run_conclusion "$checks" mergespan)
merged_gate_summary=$(full_ci_check_run_summary "$checks" mergespan)
merged_gate_app=$(full_ci_check_run_app_id "$checks" mergespan)
if [ "$merged_gate_conclusion" != success ] || [ "$merged_gate_app" != "$app_id" ] ||
    ! printf '%s' "$merged_gate_summary" | grep -Fq "$merge_sha"; then
    full_ci_scenario_fail "the success gate summary does not name the merge SHA" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --arg conclusion "$merged_gate_conclusion" --arg summary "$merged_gate_summary" \
            --arg app "$merged_gate_app" \
            '. + {merged_gate: {conclusion: $conclusion, summary: $summary, app: $app}}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --arg summary "$merged_gate_summary" '. + {merged_gate_summary: $summary}')

status_rc=0
status_json=$(full_ci_wait_status_comment "$number" "$app_id" '^merged$' 180 "$candidate3_sha" "" 1) || status_rc=$?
case "$status_rc" in
    0) ;;
    2)
        full_ci_scenario_fail "the merge created a second status comment" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    3)
        full_ci_scenario_fail "the merged status marker is missing or malformed" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
    *)
        full_ci_scenario_timed_out "the status comment never reached merged" \
            "$FULL_CI_SCENARIO_EVIDENCE" "{\"pr\":\"$url\"}"
        exit 0
        ;;
esac
merged_id=$(printf '%s' "$status_json" | jq -r '.id')
merged_head=$(printf '%s' "$status_json" | jq -r '.head')
merged_candidate=$(printf '%s' "$status_json" | jq -r '.candidate')
merged_reason=$(printf '%s' "$status_json" | jq -r '.reason')
merged_updated=$(printf '%s' "$status_json" | jq -r '.updated_at')
merged_body=$(printf '%s' "$status_json" | jq -r '.body')
merged_failed=$(printf '%s' "$status_json" | jq '.failures | length')
if [ "$merged_id" != "$first_status_id" ] || [ "$merged_head" != "$new_head" ] ||
    [ "$merged_candidate" != "$candidate3_sha" ] || [ "$merged_reason" != "merged" ] ||
    [ "$merged_failed" -ne 0 ] || [ "$merged_updated" = "$first_status_updated" ] ||
    ! printf '%s' "$merged_body" | grep -Fq "$merge_sha" ||
    [ "$(full_ci_status_marker_keys_verdict "$status_json")" != ok ] ||
    [ "$(full_ci_status_updated_at_verdict "$merged_updated")" != ok ]; then
    full_ci_scenario_fail "the merged status comment does not carry the same id, head, candidate, reason and merge SHA" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c --argjson comment "$status_json" \
            '. + {merged_comment: $comment}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi
FULL_CI_SCENARIO_EVIDENCE=$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
    --argjson id "$merged_id" --arg updated "$merged_updated" --argjson comment "$status_json" \
    '. + {merged_status_comment_id: $id, final_status_updated_at: $updated, merged_comment: $comment}')

# Re-read comments once more: a later update must not have duplicated the
# status comment between the merge observation and this point.
comments=$(full_ci_list_comments "$number")
malformed=$(full_ci_malformed_status_comments "$comments" "$app_id")
statuses=$(full_ci_status_comments "$comments" "$app_id")
status_count=$(printf '%s' "$statuses" | jq 'length')
if [ "$malformed" -ne 0 ] || [ "$status_count" -ne 1 ] ||
    [ "$(printf '%s' "$statuses" | jq -r '.[0].id')" != "$first_status_id" ] ||
    [ "$(printf '%s' "$statuses" | jq -r '.[0].state')" != "merged" ]; then
    full_ci_scenario_fail "the final PR does not have exactly one merged status comment" \
        "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
            --argjson count "$status_count" --argjson malformed "$malformed" \
            '. + {final_status_comment_count: $count, final_malformed_markers: $malformed}')" \
        "{\"pr\":\"$url\"}"
    exit 0
fi

trap - EXIT
full_ci_scenario_pass "one status comment followed failure, same-head requeue, second failure, fix and merge" \
    "$(printf '%s' "$FULL_CI_SCENARIO_EVIDENCE" | jq -c \
        --argjson merge "$(full_ci_json_object_or_empty "${merge_evidence:-}")" \
        '. + {merge: $merge, merged: true}')" \
    "{\"pr\":\"$url\",\"comment\":\"https://github.com/$FULL_CI_REPO/pull/$number#issuecomment-$first_status_id\"}"

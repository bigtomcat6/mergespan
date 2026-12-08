#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Offline tests for the Full CI B harness. No network, no GitHub, no token and
# no repository write: the API wrapper is exercised with a stub gh binary, and
# every evidence check runs on checked-in JSON fixtures.
#
# Run:
#   bash full-ci-b/tests/offline.test.sh
# For coverage of shellcheck/actionlint, see full-ci-b/README.md.

set -euo pipefail

suite_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
fixtures="$suite_dir/tests/fixtures"
repo_root=$(cd "$suite_dir/.." && pwd)

tmp=$(mktemp -d "${TMPDIR:-/tmp}/full-ci-b-offline.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

export FULL_CI_B_ROOT=$suite_dir
export TMPDIR=$tmp
# shellcheck source=../lib/common.sh
source "$suite_dir/lib/common.sh"
# shellcheck source=../lib/api.sh
source "$suite_dir/lib/api.sh"
# shellcheck source=../lib/github.sh
source "$suite_dir/lib/github.sh"
# shellcheck source=../lib/evidence.sh
source "$suite_dir/lib/evidence.sh"
# shellcheck source=../lib/baseline.sh
source "$suite_dir/lib/baseline.sh"
# shellcheck source=../lib/cleanup.sh
source "$suite_dir/lib/cleanup.sh"
# shellcheck source=../lib/scenario.sh
source "$suite_dir/lib/scenario.sh"
# shellcheck source=../lib/result.sh
source "$suite_dir/lib/result.sh"
# shellcheck source=../lib/suite.sh
source "$suite_dir/lib/suite.sh"

pass=0
failed=0

ok() {
    pass=$((pass + 1))
    printf 'ok: %s\n' "$1"
}

fail() {
    failed=$((failed + 1))
    printf 'FAIL: %s\n' "$1" >&2
}

expect_eq() {
    local name=$1 expected=$2 actual=$3
    if [ "$expected" = "$actual" ]; then
        ok "$name"
    else
        fail "$name: expected '$expected', got '$actual'"
    fi
}

expect_refused() {
    local name=$1 method=$2 path=$3 body=${4:-}
    if full_ci_check_write "$method" "$path" "$body"; then
        fail "$name: write was allowed"
    else
        ok "$name"
    fi
}

expect_allowed() {
    local name=$1 method=$2 path=$3 body=${4:-}
    if full_ci_check_write "$method" "$path" "$body"; then
        ok "$name"
    else
        fail "$name: write was refused: $FULL_CI_WRITE_REJECT"
    fi
}

# ---------------------------------------------------------------------------
# Allowlist
# ---------------------------------------------------------------------------

export FULL_CI_B_RUN_ID=unit-test-run

FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-primary
expect_eq "allowlist finds the primary sandbox" primary "$(full_ci_allowlist_repo "$FULL_CI_REPO")"
expect_eq "allowlist maps a role back to its repository" \
    bigtomcat6/mergespan-sandbox-e2e-primary "$(full_ci_repo_for_role primary)"

for not_allowed in \
    bigtomcat6/mergespan \
    bigtomcat6/mergespan-sandbox \
    bigtomcat6/mergespan-sandbox-e2e-primary-extra \
    BigTomcat6/mergespan-sandbox-e2e-primary \
    https://github.com/bigtomcat6/mergespan-sandbox-e2e-primary \
    'bigtomcat6/mergespan-sandbox-e2e-primary/../mergespan' \
    ''; do
    if full_ci_allowlist_repo "$not_allowed" >/dev/null; then
        fail "allowlist rejected '$not_allowed'"
    else
        ok "allowlist rejects '$not_allowed'"
    fi
done

# A modified environment cannot smuggle in a repository outside the file.
FULL_CI_REPO=bigtomcat6/mergespan
if full_ci_check_write POST "/repos/bigtomcat6/mergespan/issues/1/labels" '{"labels":["queue"]}'; then
    fail "write to a non-sandbox repository was allowed"
else
    ok "write to a non-sandbox repository is refused"
fi
FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-primary

# ---------------------------------------------------------------------------
# Run namespace
# ---------------------------------------------------------------------------

expect_eq "sanitizes unsafe characters" "a-b-c" "$(full_ci_sanitize_run_id 'a b/c')"
expect_eq "trims leading separators" "run" "$(full_ci_sanitize_run_id '---run')"
expect_eq "bounds the run id" 48 "$(printf '%s' "$(full_ci_sanitize_run_id "$(printf 'a%.0s' {1..80})")" | wc -c | tr -d ' ')"
expect_eq "empty run id falls back to a timestamp" "local" \
    "$(full_ci_sanitize_run_id '' | cut -c1-5)"
expect_eq "namespace prefix shape" "full-ci-b/unit-test-run/" "$(full_ci_namespace_prefix)"
expect_eq "scenario branch shape" "full-ci-b/unit-test-run/s2/normal" \
    "$(full_ci_branch_for s2 normal)"
expect_eq "candidate branch is read-only evidence" "mergespan/queue/12" \
    "$(full_ci_candidate_branch 12)"

# ---------------------------------------------------------------------------
# Write boundary
# ---------------------------------------------------------------------------

prefix="/repos/$FULL_CI_REPO"
run="full-ci-b/unit-test-run"

expect_allowed "create a blob" POST "$prefix/git/blobs" '{"content":"hi","encoding":"utf-8"}'
expect_allowed "create a tree" POST "$prefix/git/trees" '{"tree":[]}'
expect_allowed "create a commit" POST "$prefix/git/commits" '{"message":"x","tree":"abc","parents":[]}'
expect_allowed "create a namespaced ref" POST "$prefix/git/refs" \
    "{\"ref\":\"refs/heads/$run/s2/normal-1\",\"sha\":\"$(printf 'a%.0s' {1..40})\"}"
expect_allowed "update a namespaced ref without force" PATCH "$prefix/git/refs/heads/$run/s2/normal-1" \
    "{\"sha\":\"$(printf 'b%.0s' {1..40})\",\"force\":false}"
expect_allowed "delete a namespaced ref" DELETE "$prefix/git/refs/heads/$run/s2/normal-1"
expect_allowed "open a PR from the namespace" POST "$prefix/pulls" \
    "{\"head\":\"$run/s2/normal-1\",\"base\":\"main\",\"title\":\"t\"}"
expect_allowed "dispatch the hosted runner smoke on main" POST "$prefix/actions/workflows/hosted-runner-smoke.yml/dispatches" '{"ref":"main"}'
expect_refused "dispatch the smoke on another ref" POST "$prefix/actions/workflows/hosted-runner-smoke.yml/dispatches" '{"ref":"release"}'
expect_refused "dispatch another workflow" POST "$prefix/actions/workflows/ci.yml/dispatches" '{"ref":"main"}'


expect_refused "a non-sandbox path" POST "/repos/bigtomcat6/mergespan/issues/1/labels" '{"labels":["queue"]}'
expect_refused "main" PATCH "$prefix/git/refs/heads/main" "{\"sha\":\"$(printf 'c%.0s' {1..40})\",\"force\":false}"
expect_refused "MergeSpan candidate ref" DELETE "$prefix/git/refs/heads/mergespan/queue/12"
expect_refused "a ref outside the run namespace" POST "$prefix/git/refs" \
    "{\"ref\":\"refs/heads/full-ci-b/other-run/s2/x\",\"sha\":\"$(printf 'a%.0s' {1..40})\"}"
expect_refused "a force update" PATCH "$prefix/git/refs/heads/$run/s2/normal-1" \
    "{\"sha\":\"$(printf 'b%.0s' {1..40})\",\"force\":true}"
expect_refused "a PR to a non-main base" POST "$prefix/pulls" \
    "{\"head\":\"$run/s2/normal-1\",\"base\":\"release\",\"title\":\"t\"}"
expect_refused "a PR from outside the namespace" POST "$prefix/pulls" \
    '{"head":"topic","base":"main","title":"t"}'
expect_refused "a non-queue label" POST "$prefix/issues/12/labels" '{"labels":["bug"]}'
expect_refused "a mixed label add" POST "$prefix/issues/12/labels" '{"labels":["queue","bug"]}'
expect_refused "a settings write" PATCH "$prefix" '{"allow_squash_merge":false}'
expect_refused "a ruleset write" POST "$prefix/rulesets" '{"name":"x"}'
expect_refused "a workflow write" PATCH "$prefix/actions/workflows/1" '{}'
expect_refused "a secret write" PUT "$prefix/actions/secrets/TOKEN" '{}'
expect_refused "a secret write via PATCH" PATCH "$prefix/actions/secrets/TOKEN" '{}'
expect_refused "a merge API write" PUT "$prefix/pulls/12/merge" '{}'
expect_refused "a PR edit other than close" PATCH "$prefix/pulls/12" '{"title":"new"}'
expect_refused "an issue edit" PATCH "$prefix/issues/12" '{"state":"closed"}'
expect_refused "a ref outside this repository path" DELETE "/repos/other/repo/git/refs/heads/$run/x"
expect_refused "an absolute URL path" POST "https://api.github.com/repos/$FULL_CI_REPO/issues/1/labels" '{"labels":["queue"]}'
expect_refused "an unknown method" PUT "$prefix/issues/12/labels" '{"labels":["queue"]}'

# full_ci_api must never call gh for a refused write. Use a recording stub.
# PR #1 is recorded as created by this run; PR #12 is not.
export FULL_CI_STATE_DIR="$tmp/write-state"
mkdir -p "$FULL_CI_STATE_DIR"
printf '%s\t1\t%s/s2/normal-1\n' "$FULL_CI_REPO" "$run" >"$FULL_CI_STATE_DIR/created-prs.tsv"
mkdir -p "$tmp/bin"
cat >"$tmp/bin/gh-recording" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${GH_STUB_LOG:?}"
printf '{"stub":true}\n'
STUB
chmod +x "$tmp/bin/gh-recording"
export GH_STUB_LOG="$tmp/gh-calls.log"
: >"$GH_STUB_LOG"
FULL_CI_GH_BIN="$tmp/bin/gh-recording"
FULL_CI_GH_BIN="$FULL_CI_GH_BIN"; export FULL_CI_GH_BIN FULL_CI_REPO
if (full_ci_api POST "/repos/$FULL_CI_REPO/rulesets" '{"name":"x"}' 2>/dev/null); then
    fail "full_ci_api sent a refused write"
else
    ok "full_ci_api refuses before invoking gh"
fi
expect_eq "gh was never invoked for a refused write" 0 "$(wc -l <"$GH_STUB_LOG" | tr -d ' ')"
full_ci_api GET "/repos/$FULL_CI_REPO" >/dev/null
expect_eq "an allowed read reaches gh" 1 "$(wc -l <"$GH_STUB_LOG" | tr -d ' ')"
full_ci_api POST "/repos/$FULL_CI_REPO/issues/1/labels" '{"labels":["queue"]}' >/dev/null
expect_eq "an allowed write reaches gh" 2 "$(wc -l <"$GH_STUB_LOG" | tr -d ' ')"
if (full_ci_api GET "/repos/other/repo" >/dev/null 2>&1); then
    fail "full_ci_api allowed a read outside the active repository"
else
    ok "full_ci_api restricts reads to the active repository"
fi
if (full_ci_api GET "/repos/$FULL_CI_REPO/actions/secrets" >/dev/null 2>&1); then
    fail "full_ci_api allowed a secrets metadata read"
else
    ok "full_ci_api refuses secrets metadata reads"
fi
unset FULL_CI_GH_BIN

# A created PR can be labelled and closed; a guessed PR number cannot.
printf '%s\t8\t%s/s2/normal-1\n' "$FULL_CI_REPO" "$run" >>"$FULL_CI_STATE_DIR/created-prs.tsv"
expect_allowed "add queue to a PR this run created" POST "$prefix/issues/8/labels" '{"labels":["queue"]}'
expect_allowed "add urgent to a PR this run created" POST "$prefix/issues/8/labels" '{"labels":["urgent"]}'
expect_allowed "remove queue from a PR this run created" DELETE "$prefix/issues/8/labels/queue"
expect_allowed "remove urgent from a PR this run created" DELETE "$prefix/issues/8/labels/urgent"
expect_allowed "close a PR this run created" PATCH "$prefix/pulls/8" '{"state":"closed"}'
expect_refused "label a PR number not recorded by this run" POST "$prefix/issues/9/labels" '{"labels":["queue"]}'
expect_refused "a malformed ref" POST "$prefix/git/refs" \
    "{\"ref\":\"refs/heads/$run/../main\",\"sha\":\"$(printf 'a%.0s' {1..40})\"}"
expect_refused "a ref with a double slash" POST "$prefix/git/refs" \
    "{\"ref\":\"refs/heads/$run//x\",\"sha\":\"$(printf 'a%.0s' {1..40})\"}"
unset FULL_CI_STATE_DIR

# ---------------------------------------------------------------------------
# Evidence fixtures
# ---------------------------------------------------------------------------

merge_ok=$(cat "$fixtures/merge-correct.json")
expect_eq "merge evidence matches base and tree" ok \
    "$(full_ci_merge_matches "$merge_ok" base-parent candidate-tree)"

merge_wrong_parent=$(cat "$fixtures/merge-wrong-parent.json")
expect_eq "merge with a different parent is rejected" \
    "merge parent other-base != original base base-parent" \
    "$(full_ci_merge_matches "$merge_wrong_parent" base-parent candidate-tree)"

merge_wrong_tree=$(cat "$fixtures/merge-wrong-tree.json")
expect_eq "merge with a different tree is rejected" \
    "merge tree other-tree != candidate tree candidate-tree" \
    "$(full_ci_merge_matches "$merge_wrong_tree" base-parent candidate-tree)"

merge_two_parents=$(cat "$fixtures/merge-two-parents.json")
expect_eq "a two-parent merge is rejected" \
    "merge commit does not have exactly one parent" \
    "$(full_ci_merge_matches "$merge_two_parents" base-parent candidate-tree)"

expect_eq "a one-parent merge with a matching tree passes" ok \
    "$(full_ci_merge_matches "$merge_ok" base-parent candidate-tree)"

# The engine's candidate check (queue_api.rs::verified_candidate): exactly two
# parents whose set is {base, head}. The real creation push A is single-parent.
base40=1111111111111111111111111111111111111111
head40=2222222222222222222222222222222222222222
expect_eq "a real two-parent candidate built on {base,head} passes" ok \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-correct.json")" "$base40" "$head40")"
expect_eq "parent order is not relied on" ok \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-correct.json")" "$head40" "$base40")"
expect_eq "the single-parent creation push is not a candidate" \
    "candidate does not have exactly two parents" \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-creation-push.json")" "$base40" "$head40")"
expect_eq "a candidate with an unrelated second parent is rejected" \
    "candidate parents 2222222222222222222222222222222222222222,9999999999999999999999999999999999999999 != base,head" \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-wrong-parent.json")" "$base40" "$head40")"
expect_eq "a three-parent candidate is rejected" \
    "candidate does not have exactly two parents" \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-three-parents.json")" "$base40" "$head40")"
expect_eq "duplicate parents are rejected" \
    "candidate parents are not distinct" \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-duplicate-parents.json")" "$base40" "$head40")"
expect_eq "an identical base and head is rejected" \
    "candidate base and head are the same commit" \
    "$(full_ci_candidate_verdict "$(cat "$fixtures/candidate-correct.json")" "$base40" "$base40")"

# Save the run that actually entered in_progress, and never accept a failure as
# a cancellation.
runs=$(cat "$fixtures/workflow-runs-cancellation.json")
candidate_head=cccccccccccccccccccccccccccccccccccccccc
live_run=$(full_ci_workflow_run_for_sha_status "$runs" "$candidate_head" in_progress)
expect_eq "the in_progress run is selected by exact head SHA" 11 \
    "$(printf '%s' "$live_run" | jq -r '.id')"
expect_eq "the selected run id is the one later checked" 11 \
    "$(full_ci_workflow_run_field "$live_run" id)"
expect_eq "a different SHA's in_progress run is not selected" "" \
    "$(full_ci_workflow_run_for_sha_status "$runs" "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee" in_progress)"
completed_cancelled=$(full_ci_workflow_run_for_sha_status "$runs" "$candidate_head" completed)
if full_ci_run_was_cancelled "$completed_cancelled"; then
    ok "a completed cancelled run satisfies cancellation"
else
    fail "a completed cancelled run satisfies cancellation"
fi
if full_ci_run_was_cancelled '{"status":"completed","conclusion":"failure"}'; then
    fail "an ordinary failure is not accepted as cancelled"
else
    ok "an ordinary failure is not accepted as cancelled"
fi
if full_ci_run_was_cancelled '{"status":"in_progress","conclusion":null}'; then
    fail "a non-terminal run is not accepted as cancelled"
else
    ok "a non-terminal run is not accepted as cancelled"
fi

inferable=$(cat "$fixtures/rulesets-inferable.json")
expect_eq "usable Actions check is inferable" infer "$(full_ci_inference_decision "$inferable")"
no_rules=$(cat "$fixtures/rulesets-none.json")
expect_eq "no required-status rule refuses inference" \
    "refuse:no required_status_checks rule applies to the base branch" \
    "$(full_ci_inference_decision "$no_rules")"
only_mergespan=$(cat "$fixtures/rulesets-mergespan-only.json")
expect_eq "only the MergeSpan gate refuses inference" \
    "refuse:the required checks contain no check other than MergeSpan's own gate check" \
    "$(full_ci_inference_decision "$only_mergespan")"
foreign=$(cat "$fixtures/rulesets-foreign-app.json")
expect_eq "a foreign App binding refuses instead of being dropped" \
    "refuse:required check \`ci\` is bound to integration 1234, not GitHub Actions" \
    "$(full_ci_inference_decision "$foreign")"
invalid_zero=$(cat "$fixtures/rulesets-invalid-zero.json")
expect_eq "integration_id 0 is invalid" \
    "refuse:required check \`ci\` has an invalid integration_id" \
    "$(full_ci_inference_decision "$invalid_zero")"
unbound=$(cat "$fixtures/rulesets-unbound.json")
expect_eq "an explicitly unbound context is an Actions check" infer \
    "$(full_ci_inference_decision "$unbound")"

fingerprint_a=$(full_ci_rulesets_fingerprint "$inferable")
fingerprint_b=$(full_ci_rulesets_fingerprint "$inferable")
expect_eq "ruleset fingerprint is stable" "$fingerprint_a" "$fingerprint_b"
changed=$(printf '%s' "$inferable" | jq -c '.[0].name = "renamed"')
if [ "$fingerprint_a" = "$(full_ci_rulesets_fingerprint "$changed")" ]; then
    fail "a changed ruleset is detected as drift"
else
    ok "a changed ruleset is detected as drift"
fi

expect_eq "queue and urgent are recognized" "true" \
    "$(full_ci_labels_json "$(cat "$fixtures/issue-labels.json")" | jq -r 'index("queue") != null')"
if full_ci_has_label '["queue"]' urgent; then
    fail "a missing label is not reported as present"
else
    ok "a missing label is not reported as present"
fi

comments=$(cat "$fixtures/comments.json")
expect_eq "comment match finds the App comment" \
    "https://github.example/comment/2" \
    "$(full_ci_comment_matches "$comments" 'removed this pull request' 5961926)"
expect_eq "comment match ignores another author's text" "" \
    "$(full_ci_comment_matches "$comments" 'removed this pull request' 1234)"
expect_eq "comment match ignores unrelated text" "" \
    "$(full_ci_comment_matches "$comments" 'squash was refused' 5961926)"

checks=$(cat "$fixtures/check-runs.json")
expect_eq "the App check is identified by name" 5961926 \
    "$(full_ci_check_run_app_id "$checks" mergespan)"
expect_eq "the Actions check is identified by name" 15368 \
    "$(full_ci_check_run_app_id "$checks" 'sandbox-verify / fast')"
expect_eq "check conclusion is read" success \
    "$(full_ci_check_run_conclusion "$checks" 'sandbox-verify / fast')"
if full_ci_check_app_matches "$checks" mergespan 15368; then
    fail "the MergeSpan check is not attributed to Actions"
else
    ok "the MergeSpan check is not attributed to Actions"
fi
expect_eq "the gate output title is read" Success \
    "$(full_ci_check_run_title "$checks" mergespan)"
expect_eq "the gate summary is read" "Merged as merge-sha" \
    "$(full_ci_check_run_summary "$checks" mergespan)"
expect_eq "the gate details URL is read" "https://github.example/actions/job/1" \
    "$(full_ci_check_run_details_url "$checks" mergespan)"
expect_eq "the required check job URL is read" "https://github.example/actions/job/2" \
    "$(full_ci_check_run_details_url "$checks" 'sandbox-verify / fast')"

# Status comment v1 marker parsing. The core trusts the App bot user id; a
# human quoting the same marker must never be mistaken for the status comment.
status_comments=$(cat "$fixtures/status-comments.json")
statuses=$(full_ci_status_comments "$status_comments" 5961926)
expect_eq "one App status comment is selected" 1 "$(printf '%s' "$statuses" | jq 'length')"
expect_eq "the status comment id is exposed" 3 \
    "$(printf '%s' "$statuses" | jq -r '.[0].id')"
expect_eq "the status state is the removed enum" removed \
    "$(printf '%s' "$statuses" | jq -r '.[0].state')"
expect_eq "the status reason is the core check_failed enum" check_failed \
    "$(printf '%s' "$statuses" | jq -r '.[0].reason')"
expect_eq "the status head_sha is parsed" \
    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb \
    "$(printf '%s' "$statuses" | jq -r '.[0].head')"
expect_eq "the status candidate_sha is parsed" \
    cccccccccccccccccccccccccccccccccccccccc \
    "$(printf '%s' "$statuses" | jq -r '.[0].candidate')"
expect_eq "the failures name and URL are parsed" \
    "sandbox-verify / fast|https://github.example/actions/job/222" \
    "$(printf '%s' "$statuses" | jq -r '.[0].failures[0] | "\(.name)|\(.details_url)"')"
expect_eq "the merged SHA is not a marker field" "" \
    "$(printf '%s' "$statuses" | jq -r '.[0].merge_sha')"
expect_eq "the six-key marker contract is enforced" ok \
    "$(full_ci_status_marker_keys_verdict "$(printf '%s' "$statuses" | jq -c '.[0]')")"
expect_eq "the millisecond updated_at is accepted" ok \
    "$(full_ci_status_updated_at_verdict "$(printf '%s' "$statuses" | jq -r '.[0].updated_at')")"
expect_eq "a human marker is not a status comment" 0 \
    "$(full_ci_malformed_status_comments "$status_comments" 5961926)"
user_only_comment=$(jq -c '[.[] | select(.id == 3) | .performed_via_github_app = null]' <<<"$status_comments")
expect_eq "a matching bot user id without the App field is not App authorship" 0 \
    "$(full_ci_status_comments "$user_only_comment" 5961926 | jq 'length')"

active_status=$(cat "$fixtures/status-comment-active.json")
expect_eq "the space-v1 marker is accepted" validating \
    "$(full_ci_status_comments "$active_status" 5961926 | jq -r '.[0].state')"
expect_eq "a validating status has an empty failures list" 0 \
    "$(full_ci_status_comments "$active_status" 5961926 | jq '.[0].failures | length')"
expect_eq "the active marker keeps the six-key contract" ok \
    "$(full_ci_status_marker_keys_verdict "$(full_ci_status_comments "$active_status" 5961926 | jq -c '.[0]')")"
merged_status=$(cat "$fixtures/status-comment-merged.json")
expect_eq "a merged status is the merged enum" merged \
    "$(full_ci_status_comments "$merged_status" 5961926 | jq -r '.[0].state')"
expect_eq "a merged status carries no merge_sha marker field" "" \
    "$(full_ci_status_comments "$merged_status" 5961926 | jq -r '.[0].merge_sha')"
expect_eq "a merged status body carries the merge SHA" "true" \
    "$(full_ci_status_comments "$merged_status" 5961926 | jq -r '.[0].body | contains("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")')"
expect_eq "the merged updated_at is milliseconds" ok \
    "$(full_ci_status_updated_at_verdict "$(full_ci_status_comments "$merged_status" 5961926 | jq -r '.[0].updated_at')")"
duplicate_status=$(cat "$fixtures/status-comments-duplicate.json")
expect_eq "duplicate status comments are visible to the waiter" 2 \
    "$(full_ci_status_comments "$duplicate_status" 5961926 | jq 'length')"
malformed_status=$(cat "$fixtures/status-comments-malformed.json")
expect_eq "a non-v1 or unparseable App marker is malformed" 2 \
    "$(full_ci_malformed_status_comments "$malformed_status" 5961926)"
expect_eq "a malformed marker is not reported as a valid status" 0 \
    "$(full_ci_status_comments "$malformed_status" 5961926 | jq 'length')"
expect_eq "an impossible updated_at is rejected" invalid \
    "$(full_ci_status_updated_at_verdict "not-a-time")"
expect_eq "a seconds value is not accepted as milliseconds" invalid \
    "$(full_ci_status_updated_at_verdict 1796400000)"
expect_eq "an unexpected marker key is rejected" \
    "unexpected keys: candidate_sha,failures,head_sha,reason,state,updated_at,version" \
    "$(full_ci_status_marker_keys_verdict '{"marker_keys":["state","reason","head_sha","candidate_sha","failures","updated_at","version"]}')"

# The waiter must distinguish duplicates and malformed markers from a match,
# and must filter on the candidate instead of returning a stale comment.
wait_rc=0
wait_out=$(
    full_ci_list_comments() { printf '%s\n' "$duplicate_status"; }
    full_ci_sleep() { :; }
    full_ci_wait_status_comment 7 5961926 '.*' 1
) || wait_rc=$?
expect_eq "the status waiter reports duplicate comments" 2 "$wait_rc"
wait_rc=0
(
    full_ci_list_comments() { printf '%s\n' "$malformed_status"; }
    full_ci_sleep() { :; }
    full_ci_wait_status_comment 7 5961926 '.*' 1
) >/dev/null 2>&1 || wait_rc=$?
expect_eq "the status waiter reports malformed markers" 3 "$wait_rc"
wait_rc=0
wait_out=$(
    full_ci_list_comments() { printf '%s\n' "$active_status"; }
    full_ci_sleep() { :; }
    full_ci_wait_status_comment 7 5961926 '^(queued|validating)$' 1 \
        dddddddddddddddddddddddddddddddddddddddd "" 1
) || wait_rc=$?
expect_eq "the status waiter matches an active candidate" 0 "$wait_rc"
expect_eq "the status waiter returns the matching marker" validating \
    "$(printf '%s' "$wait_out" | jq -r '.state')"
wait_rc=0
(
    full_ci_list_comments() { printf '%s\n' "$active_status"; }
    full_ci_sleep() { :; }
    full_ci_wait_status_comment 7 5961926 '^(queued|validating)$' 1 \
        ffffffffffffffffffffffffffffffffffffffff ""
) >/dev/null 2>&1 || wait_rc=$?
expect_eq "the status waiter rejects a stale candidate" 1 "$wait_rc"

# A transient completed/success "Validation passed; merge pending" must not be
# accepted as the final merged gate; only the summary naming the read-back
# merge SHA may terminate the wait.
merge_sha=mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm
merge_gate_counter="$tmp/merged-gate-counter"
printf '0\n' >"$merge_gate_counter"
wait_rc=0
wait_out=$(
    full_ci_list_check_runs() {
        local n summary="Validation passed; merge pending"
        n=$(cat "$merge_gate_counter")
        n=$((n + 1))
        printf '%s\n' "$n" >"$merge_gate_counter"
        if [ "$n" -gt 1 ]; then
            summary="Merged as $merge_sha"
        fi
        printf '{"check_runs":[{"id":%s,"name":"mergespan","status":"completed","conclusion":"success","output":{"title":"Success","summary":"%s"}}]}\n' \
            "$n" "$summary"
    }
    full_ci_sleep() { :; }
    full_ci_wait_check_completed_summary head mergespan "$merge_sha" 5
) || wait_rc=$?
expect_eq "the merged gate waiter skips the transient merge-pending success" 0 "$wait_rc"
expect_eq "the merged gate waiter returns the confirmed summary" "true" \
    "$(printf '%s' "$wait_out" | jq -r '[.check_runs[].output.summary | contains("Merged as")] | any')"
wait_rc=0
(
    full_ci_list_check_runs() {
        printf '{"check_runs":[{"id":1,"name":"mergespan","status":"completed","conclusion":"success","output":{"title":"Success","summary":"Validation passed; merge pending"}}]}\n'
    }
    full_ci_sleep() { :; }
    full_ci_wait_check_completed_summary head mergespan "$merge_sha" 2
) >/dev/null 2>&1 || wait_rc=$?
expect_eq "the merged gate waiter times out on a merge-pending success" 1 "$wait_rc"

# The fix commit deletes the fail control through a normal tree entry; a JSON
# null must become `sha: null` and must not create a blob.
tree_body="$tmp/tree-body.json"
set +e
tree_out=$(
    FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-primary
    full_ci_create_blob() { printf '%s\n' dddddddddddddddddddddddddddddddddddddddd; }
    full_ci_api() {
        local method=$1 path=$2 body=${3:-}
        [ "$method" = POST ] && [ "$path" = "/repos/$FULL_CI_REPO/git/trees" ] || return 1
        printf '%s' "$body" >"$tree_body"
        printf '{"sha":"%s"}\n' aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
    }
    full_ci_create_tree_from_files base-tree \
        '{"keep.txt":"new content","gone.txt":null}'
)
tree_rc=$?
set -e
expect_eq "a tree with a deletion is accepted" 0 "$tree_rc"
expect_eq "the tree response SHA is returned" aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa "$tree_out"
if jq -e --arg blob dddddddddddddddddddddddddddddddddddddddd '
    (.base_tree == "base-tree")
    and (.tree | length == 2)
    and ([.tree[] | select(.path == "keep.txt" and .sha == $blob)] | length == 1)
    and ([.tree[] | select(.path == "gone.txt" and .sha == null)] | length == 1)
  ' "$tree_body" >/dev/null; then
    ok "the null file produces a tree deletion entry"
else
    fail "the null file produces a tree deletion entry"
fi

# The fixture accepts the trusted FAIL/SLEEP environment as well as the
# candidate files. The environment is the only control a workflow can set
# without trusting candidate content.
fixture_check="$suite_dir/fixtures/github/.sandbox-e2e/check.sh"
fixture_cwd="$tmp/fixture-check"
mkdir -p "$fixture_cwd"
if ( cd "$fixture_cwd" && FAIL=1 SLEEP=0 GITHUB_STEP_SUMMARY=/dev/null bash "$fixture_check" ) >/dev/null 2>&1; then
    fail "trusted FAIL=1 fails the fixture"
else
    ok "trusted FAIL=1 fails the fixture"
fi
if ( cd "$fixture_cwd" && FAIL=0 SLEEP=0 GITHUB_STEP_SUMMARY=/dev/null bash "$fixture_check" ) >/dev/null 2>&1; then
    ok "trusted FAIL=0 leaves the fixture green"
else
    fail "trusted FAIL=0 leaves the fixture green"
fi
if ( cd "$fixture_cwd" && FAIL=2 SLEEP=0 GITHUB_STEP_SUMMARY=/dev/null bash "$fixture_check" ) >/dev/null 2>&1; then
    fail "an invalid trusted FAIL is rejected"
else
    ok "an invalid trusted FAIL is rejected"
fi

jobs=$(cat "$fixtures/jobs-hosted.json")
if full_ci_runner_name_is_hosted "$jobs"; then
    ok "a GitHub-hosted runner is recognized"
else
    fail "a GitHub-hosted runner is recognized"
fi
custom=$(cat "$fixtures/jobs-custom-runner.json")
if full_ci_runner_name_is_hosted "$custom"; then
    fail "a custom runner is not reported as hosted"
else
    ok "a custom runner is not reported as hosted"
fi

# ---------------------------------------------------------------------------
# Baseline with a read-only fake gh (no network, no writes)
# ---------------------------------------------------------------------------

fake_dir="$tmp/fake-gh"
mkdir -p "$fake_dir"
cat >"$fake_dir/gh" <<'STUB'
#!/usr/bin/env bash
method=GET
path=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --method) method=$2; shift ;;
        --header | --input) shift ;;
        -*) ;;
        *) path=$1 ;;
    esac
    shift
done
[ "$method" = GET ] || { printf 'unexpected write in baseline test\n' >&2; exit 9; }
role=${FAKE_ROLE:?}
marker_role=$role
case "$role" in
    noinfer) visibility=private ;;
    *) visibility=public ;;
esac
case "$role" in
    noinfer)
        rules='[{"type":"pull_request","parameters":{"allowed_merge_methods":["squash"]}},{"type":"required_status_checks","parameters":{"strict_required_status_checks_policy":false,"required_status_checks":[{"context":"mergespan","integration_id":9999}]}}]'
        ;;
    *)
        rules='[{"type":"pull_request","parameters":{"allowed_merge_methods":["squash"]}},{"type":"required_status_checks","parameters":{"strict_required_status_checks_policy":false,"required_status_checks":[{"context":"mergespan","integration_id":9999},{"context":"sandbox-verify / fast","integration_id":15368}]}}]'
        ;;
esac
queue='{"id":12,"name":"sandbox-e2e queue branches","target":"branch","enforcement":"active","conditions":{"ref_name":{"include":["refs/heads/mergespan/queue/**"],"exclude":[]}},"rules":[{"type":"deletion"},{"type":"non_fast_forward"},{"type":"creation"},{"type":"update"}],"bypass_actors":[{"actor_id":9999,"actor_type":"Integration","bypass_mode":"always"}]}'
main=$(jq -cn --argjson rules "$rules" '{id:11,name:"sandbox-e2e main",target:"branch",enforcement:"active",conditions:{ref_name:{include:["refs/heads/main"],exclude:[]}},rules:$rules,bypass_actors:[]}')
case "$path" in
    /repos/*/contents/.sandbox-e2e/config.json*)
        content=$(printf '{"role":"%s"}' "$marker_role" | base64 | tr -d '\n')
        printf '{"content":"%s"}\n' "$content" ;;
    /repos/*/contents/.github/mergespan.toml*)
        if [ "$role" = infer ] || [ "$role" = noinfer ]; then
            if [ "${FAKE_TOML:-0}" != 1 ]; then
                printf 'gh: Not Found (HTTP 404)\n' >&2
                exit 1
            fi
        elif [ "$role" != primary ] && [ "$role" != coldstart ]; then
            printf 'gh: Not Found (HTTP 404)\n' >&2
            exit 1
        fi
        content=$(printf 'base = "main"\nrequired_checks = ["sandbox-verify / fast"]\nsame_repo_only = true\n' | base64 | tr -d '\n')
        printf '{"content":"%s"}\n' "$content" ;;
    /repos/*/contents/*)
        printf '{"content":"eA=="}\n' ;;
    /repos/*/git/ref/heads/main)
        printf '{"object":{"sha":"%s"}}\n' "$(printf 'a%.0s' {1..40})" ;;
    /repos/*/rules/branches/main)
        printf '%s\n' "$rules" ;;
    /repos/*/rulesets/11)
        printf '%s\n' "$main" ;;
    /repos/*/rulesets/12)
        printf '%s\n' "$queue" ;;
    /repos/*/rulesets*)
        printf '[{"id":11},{"id":12}]\n' ;;
    /repos/*)
        printf '{"full_name":"%s","default_branch":"main","archived":false,"visibility":"%s"}\n' "$(printf '%s' "$path" | sed 's#^/repos/##')" "$visibility" ;;
    *)
        printf 'gh: Not Found (HTTP 404)\n' >&2
        exit 1 ;;
esac
STUB
chmod +x "$fake_dir/gh"
export FULL_CI_GH_BIN="$fake_dir/gh"
export SANDBOX_E2E_APP_ID=9999

FAKE_ROLE=primary
export FAKE_ROLE
out=$(full_ci_baseline_role primary) && ok "baseline accepts a dedicated primary sandbox" || fail "baseline accepts a dedicated primary sandbox"
expect_eq "primary baseline is explicit" explicit "$(printf '%s' "$out" | jq -r '.config')"
expect_eq "primary baseline is inferable" infer "$(printf '%s' "$out" | jq -r '.inference')"

FAKE_ROLE=infer
out=$(full_ci_baseline_role infer) && ok "baseline accepts the infer sandbox" || fail "baseline accepts the infer sandbox"
expect_eq "infer baseline is fileless" absent "$(printf '%s' "$out" | jq -r '.config')"
expect_eq "infer baseline is inferable" infer "$(printf '%s' "$out" | jq -r '.inference')"

FAKE_ROLE=noinfer
out=$(full_ci_baseline_role noinfer) && ok "baseline accepts the noinfer sandbox" || fail "baseline accepts the noinfer sandbox"
case "$(printf '%s' "$out" | jq -r '.inference')" in
    refuse:*) ok "noinfer baseline records the refusal reason" ;;
    *) fail "noinfer baseline records the refusal reason" ;;
esac

FAKE_ROLE=primary
export FAKE_ROLE
if SANDBOX_E2E_APP_ID=5961926 full_ci_baseline_role primary >/dev/null 2>&1; then
    fail "baseline refuses the development App id"
else
    ok "baseline refuses the development App id"
fi
export SANDBOX_E2E_APP_ID=9999

FAKE_ROLE=infer
export FAKE_ROLE
if FAKE_TOML=1 full_ci_baseline_role infer >/dev/null 2>&1; then
    fail "baseline refuses a TOML in the infer sandbox"
else
    ok "baseline refuses a TOML in the infer sandbox"
fi
unset FULL_CI_GH_BIN

# ---------------------------------------------------------------------------
# Baseline fixtures (pure functions only; the API-touching gate is not run)
# ---------------------------------------------------------------------------

# ---------------------------------------------------------------------------
# Result aggregation
# ---------------------------------------------------------------------------

export FULL_CI_RESULTS_JSONL="$tmp/results.jsonl"
export FULL_CI_RESULTS_JSON="$tmp/results.json"
export FULL_CI_SUMMARY_MD="$tmp/summary.md"
full_ci_result_init
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
start=$(full_ci_now_ms)
full_ci_record S1 "Cold start" passed "$start" "merged" "cold start merges" '{"pr":1}' '{}'
expect_eq "green run is passed" passed "$(full_ci_overall)"
full_ci_record S7 "No config" not_configured "$start" "missing marker" "refusal" '{}' '{}'
expect_eq "an unconfigured sandbox is not green" not_configured "$(full_ci_overall)"
expect_eq "an unconfigured suite fails the job" 1 "$(full_ci_exit_code trial)"
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S2 "Normal merge" passed "$start" "merged" "" '{}' '{}'
full_ci_record S3 "CI failure" skipped "$start" "no fixture" "" '{}' '{}'
expect_eq "a skipped one-time scenario stays visible" passed_with_skips "$(full_ci_overall)"
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S2 "Normal merge" passed "$start" "merged" "" '{}' '{}'
full_ci_record S5 "Urgent" passed "$start" "merged second" "" '{}' '{}' '["C1 not verified"]'
expect_eq "a caveat is not silent" passed_with_caveats "$(full_ci_overall)"
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S2 "Normal merge" failed "$start" "parent mismatch" "" '{}' '{}'
expect_eq "a failed result is never green in trial mode" 1 "$(full_ci_exit_code trial)"
expect_eq "a failed result is never green in strict mode" 1 "$(full_ci_exit_code strict)"
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S2 "Normal merge" cancelled "$start" "workflow cancelled" "" '{}' '{}'
expect_eq "a cancelled run is not green" cancelled "$(full_ci_overall)"
expect_eq "a cancelled run is a harness failure even in trial" 2 "$(full_ci_exit_code trial)"
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_HARNESS_ERROR=""
export FULL_CI_HARNESS_ERROR
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record_harness_error "jq is missing"
expect_eq "a harness error is a hard failure even in trial" 2 "$(full_ci_exit_code trial)"
FULL_CI_HARNESS_ERROR=""
export FULL_CI_HARNESS_ERROR
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S7 "No config" expected_refusal "$start" "inference refused" "" '{}' '{}'
expect_eq "an expected refusal is a pass" passed "$(full_ci_overall)"
: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S2 "Normal merge" passed "$start" "merged" "" '{}' '{}'
full_ci_record S1 "Cold start" skipped "$start" "one-time" "" '{}' '{}'
expect_eq "a skip stays visible instead of claiming full coverage" passed_with_skips "$(full_ci_overall)"
expect_eq "a skipped one-time scenario stays visible but is not a failure" 0 "$(full_ci_exit_code strict)"

: >"$FULL_CI_RESULTS_JSONL"
FULL_CI_STARTED_AT=$(full_ci_now_iso)
export FULL_CI_STARTED_AT
full_ci_record S7 "No config" expected_refusal "$start" "inference refused" "" '{}' '{}'
full_ci_finalize trial all
jq -e '.schema == 1 and .overall == "passed" and (.scenarios | length) == 1' \
    "$FULL_CI_RESULTS_JSON" >/dev/null ||
    fail "final JSON has the documented shape"
grep -q 'GREEN' "$FULL_CI_SUMMARY_MD" || fail "summary states green only when green"
unset FULL_CI_RESULTS_JSONL FULL_CI_RESULTS_JSON FULL_CI_SUMMARY_MD

if full_ci_valid_status not_a_status; then
    fail "unknown statuses are rejected"
else
    ok "unknown statuses are rejected"
fi

# ---------------------------------------------------------------------------
# Cleanup scoping (dry run only)
# ---------------------------------------------------------------------------

FULL_CI_STATE_DIR="$tmp/state"
mkdir -p "$FULL_CI_STATE_DIR"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\t7\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-prs.tsv"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-refs.tsv"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\tmergespan/queue/7\t%s\n' \
    "$(printf 'b%.0s' {1..40})" >>"$FULL_CI_STATE_DIR/created-refs.tsv"
cleanup_out=$(full_ci_cleanup_dry_run)
printf '%s\n' "$cleanup_out" | grep -q 'would close bigtomcat6/mergespan-sandbox-e2e-primary#7' ||
    fail "cleanup would close the recorded PR"
printf '%s\n' "$cleanup_out" | grep -q 'would delete bigtomcat6/mergespan-sandbox-e2e-primary:full-ci-b/unit-test-run/s2/a' ||
    fail "cleanup would delete the namespaced ref"
printf '%s\n' "$cleanup_out" | grep -q 'would refuse non-namespaced ref mergespan/queue/7' ||
    fail "cleanup refuses a MergeSpan candidate ref"

# PR identity: cleanup may only act on the exact PR object this run created.
pr_identity=$(jq -cn --arg repo bigtomcat6/mergespan-sandbox-e2e-primary \
    '{number: 7, state: "open", merged: false,
      head: {ref: "full-ci-b/unit-test-run/s2/a", sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
             repo: {full_name: $repo}},
      base: {ref: "main", repo: {full_name: $repo}},
      body: "<!-- sandbox-e2e run=unit-test-run scenario=s2 -->"}' )
expect_eq "cleanup accepts a PR whose marker, repo and SHA match" ok \
    "$(full_ci_pr_identity_verdict "$pr_identity" bigtomcat6/mergespan-sandbox-e2e-primary unit-test-run full-ci-b/unit-test-run/s2/a aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)"
expect_eq "cleanup rejects a PR from another run" \
    "PR body does not carry this run marker" \
    "$(full_ci_pr_identity_verdict "$pr_identity" bigtomcat6/mergespan-sandbox-e2e-primary other-run full-ci-b/unit-test-run/s2/a aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)"
expect_eq "cleanup rejects a changed head SHA" \
    "PR head SHA aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa != recorded bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" \
    "$(full_ci_pr_identity_verdict "$pr_identity" bigtomcat6/mergespan-sandbox-e2e-primary unit-test-run full-ci-b/unit-test-run/s2/a bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb)"
expect_eq "cleanup rejects a PR whose head repository differs" \
    "PR head repository other/repo != bigtomcat6/mergespan-sandbox-e2e-primary" \
    "$(full_ci_pr_identity_verdict "$(printf '%s' "$pr_identity" | jq -c '.head.repo.full_name="other/repo"')" bigtomcat6/mergespan-sandbox-e2e-primary unit-test-run full-ci-b/unit-test-run/s2/a aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)"
ref_identity=$(jq -cn '{ref: "refs/heads/full-ci-b/unit-test-run/s2/a", object: {type: "commit", sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}')
expect_eq "cleanup accepts a ref that still points at the recorded SHA" ok \
    "$(full_ci_ref_identity_verdict "$ref_identity" full-ci-b/unit-test-run/s2/a aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa)"
expect_eq "cleanup rejects a ref that moved" \
    "ref SHA aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa != recorded bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" \
    "$(full_ci_ref_identity_verdict "$ref_identity" full-ci-b/unit-test-run/s2/a bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb)"

# Exercise the real write chain in a command substitution, with canned API
# responses. Even a failed write with a success-shaped body is not proof.
scenario_state="$tmp/scenario-write"
scenario_log="$tmp/scenario.log"
run_scenario_write() (
    FULL_CI_STATE_DIR=$scenario_state
    FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-primary
    local failure=$1 branch=full-ci-b/unit-test-run/s2/a
    local old=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa new=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
    local ref_response pr_response result rc=0
    ref_response=$(jq -c --arg url "https://api.github.com/repos/$FULL_CI_REPO/git/refs/heads/$branch" \
        --arg sha "$new" '. + {url: $url} | .object.sha = $sha' <<<"$ref_identity")
    pr_response=$(jq -c --arg sha "$new" '.head.sha = $sha | .html_url = "https://example.invalid/pr/7"' <<<"$pr_identity")
    if [ "$failure" = marker ]; then
        pr_response=$(jq -c '.body = "foreign marker"' <<<"$pr_response")
    elif [ "$failure" = foreign-ref ]; then
        ref_response=$(jq -c '.url |= sub("-primary"; "-infer")' <<<"$ref_response")
    fi
    full_ci_api() {
        local method=$1 path=${2#"/repos/$FULL_CI_REPO/"}
        printf '%s %s\n' "$method" "$path" >>"$scenario_log"
        case "$method $path" in
            'GET git/commits/'*) printf '{"tree":{"sha":"%s"}}\n' "$old" ;;
            'POST git/blobs') printf '{"sha":"%s"}\n' "$old"; [ "$failure" != blob ] ;;
            'POST git/trees') printf '{"sha":"%s"}\n' "$old"; [ "$failure" != tree ] ;;
            'POST git/commits') printf '{"sha":"%s"}\n' "$new"; [ "$failure" != commit ] ;;
            'POST git/refs') printf '%s\n' "$ref_response"; [ "$failure" != create-ref ] ;;
            'POST pulls') printf '%s\n' "$pr_response"; [ "$failure" != open-pr ] ;;
            'GET pulls/7')
                if [ "$failure" = update-success ] && grep -q '^PATCH git/refs/heads/' "$scenario_log"; then
                    printf '%s\n' "$pr_response"
                else
                    printf '%s\n' "$pr_identity"
                fi
                ;;
            'GET git/ref/heads/'*) printf '%s\n' "$ref_identity" ;;
            'PATCH git/refs/heads/'*) printf '%s\n' "$ref_response"; [ "$failure" != update ] ;;
            *) return 1 ;;
        esac
    }
    if [[ $failure == update* ]]; then
        full_ci_record_created_ref "$branch" "$old"
        full_ci_record_created_pr 7 "$branch" "$old"
        result=$(full_ci_push_to_pr_branch 7 '{"fixture":"new"}') || rc=$?
        if [ "$rc" -ne 0 ]; then
            full_ci_cleanup_run >/dev/null || true
        fi
    else
        result=$(full_ci_create_pr_with_files s2 a '{"fixture":"new"}' test "$old") || rc=$?
    fi
    printf '%s' "$result"
    return "$rc"
)
for failure in blob tree commit create-ref foreign-ref open-pr marker update update-stale success update-success; do
    rm -rf "$scenario_state"
    mkdir -p "$scenario_state"
    : >"$scenario_log"
    scenario_rc=0
    scenario_out=$(run_scenario_write "$failure" 2>"$tmp/scenario.err") || scenario_rc=$?
    if [[ $failure == *success ]]; then
        if [ "$scenario_rc" -eq 0 ] && grep -q 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' "$scenario_state/created-refs.tsv" &&
            grep -q 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' "$scenario_state/created-prs.all.tsv"; then
            ok "$failure: proven remote identities are registered"
        else
            cat "$tmp/scenario.err" >&2
            fail "$failure: proven remote identities are registered"
        fi
        continue
    fi
    if [ "$scenario_rc" -ne 0 ] && [ -z "$scenario_out" ]; then
        ok "$failure aborts the scenario write chain"
    else
        fail "$failure aborts the scenario write chain"
    fi
    if ! grep -qs 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' "$scenario_state"/created-*.tsv; then
        ok "$failure does not register an unverified head"
    else
        fail "$failure does not register an unverified head"
    fi
    case "$failure" in
        blob | tree | commit | create-ref | foreign-ref | update*)
            if grep -q '^POST pulls$' "$scenario_log"; then
                fail "$failure must not open a PR"
            else
                ok "$failure must not open a PR"
            fi
            ;;
    esac
    if [[ $failure == update* ]]; then
        if grep -q '^PATCH git/refs/heads/' "$scenario_log" &&
            ! grep -qE '^(PATCH pulls/|DELETE git/refs/)' "$scenario_log"; then
            ok "$failure: unverified update leaves the previous PR and ref untouched"
        else
            cat "$tmp/scenario.err" >&2
            fail "$failure: unverified update leaves the previous PR and ref untouched"
        fi
    fi
done

# S7 worker evidence: only a dedicated redacted delivery record is accepted.
s7_record="$tmp/s7-delivery.json"
jq -cn '{repo: "bigtomcat6/mergespan-sandbox-e2e-noinfer", number: 9,
    delivery_id: "d-1", head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    action: "labeled", outcome: "refused", reason: "no inferable required check"}' >"$s7_record"
expect_eq "a redacted Worker refusal record is accepted" "no inferable required check" \
    "$(full_ci_worker_refusal_evidence "$s7_record" bigtomcat6/mergespan-sandbox-e2e-noinfer 9 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa | jq -r '.reason')"
if full_ci_worker_refusal_evidence "$s7_record" bigtomcat6/mergespan-sandbox-e2e-noinfer 10 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa >/dev/null; then
    fail "a record for another PR is rejected"
else
    ok "a record for another PR is rejected"
fi
if full_ci_worker_refusal_evidence "$s7_record" bigtomcat6/mergespan-sandbox-e2e-noinfer 9 bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb >/dev/null; then
    fail "a record for another head is rejected"
else
    ok "a record for another head is rejected"
fi
jq -c '. + {token: "x"}' "$s7_record" >"$tmp/s7-secret.json"
if full_ci_worker_refusal_evidence "$tmp/s7-secret.json" bigtomcat6/mergespan-sandbox-e2e-noinfer 9 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa >/dev/null; then
    fail "a record carrying a token is rejected"
else
    ok "a record carrying a token is rejected"
fi
if full_ci_worker_refusal_evidence "$tmp/absent-s7.json" bigtomcat6/mergespan-sandbox-e2e-noinfer 9 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa >/dev/null; then
    fail "missing Worker evidence is not accepted"
else
    ok "missing Worker evidence is not accepted"
fi

# Cleanup execution boundary: with a stub `gh`, a matching recorded PR/ref is
# closed/deleted, a mismatched one is not touched, and a failed read is not
# treated as absence.
cleanup_dir="$tmp/cleanup-bin"
mkdir -p "$cleanup_dir"
cat >"$cleanup_dir/gh" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${CLEANUP_GH_LOG:?}"
method=GET
path=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --method) method=$2; shift ;;
        api) ;;
        --header | --input) shift ;;
        -*) ;;
        *) path=$1 ;;
    esac
    shift
done
repo=bigtomcat6/mergespan-sandbox-e2e-primary
case "$method $path" in
    "GET /repos/$repo/pulls/7")
        case "${CLEANUP_PR_MODE:-match}" in
            match)
                printf '{"number":7,"state":"open","merged":false,
                    "head":{"ref":"full-ci-b/unit-test-run/s2/a","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"%s"}},
                    "base":{"ref":"main","repo":{"full_name":"%s"}},
                    "body":"<!-- sandbox-e2e run=unit-test-run scenario=s2 -->"}\n' "$repo" "$repo"
                ;;
            moved)
                printf '{"number":7,"state":"open","merged":false,
                    "head":{"ref":"full-ci-b/unit-test-run/s2/a","sha":"cccccccccccccccccccccccccccccccccccccccc","repo":{"full_name":"%s"}},
                    "base":{"ref":"main","repo":{"full_name":"%s"}},
                    "body":"<!-- sandbox-e2e run=unit-test-run scenario=s2 -->"}\n' "$repo" "$repo"
                ;;
        esac
        ;;
    "PATCH /repos/$repo/pulls/7")
        printf '{}\n' ;;
    "GET /repos/$repo/git/ref/heads/full-ci-b/unit-test-run/s2/a")
        if [ "${CLEANUP_REF_MODE:-match}" = error ]; then
            printf 'gh: Server Error (HTTP 502)\n' >&2
            exit 1
        fi
        printf '{"ref":"refs/heads/full-ci-b/unit-test-run/s2/a","object":{"type":"commit","sha":"%s"}}\n' \
            "$([ "${CLEANUP_REF_MODE:-match}" = moved ] && printf 'c%.0s' {1..40} || printf 'a%.0s' {1..40})"
        ;;
    "DELETE /repos/$repo/git/refs/heads/full-ci-b/unit-test-run/s2/a")
        printf '{}\n' ;;
    *)
        printf 'unexpected cleanup call: %s %s\n' "$method" "$path" >&2
        exit 9
        ;;
esac
STUB
chmod +x "$cleanup_dir/gh"
export CLEANUP_GH_LOG="$tmp/cleanup-gh.log"
FULL_CI_STATE_DIR="$tmp/cleanup-state"
mkdir -p "$FULL_CI_STATE_DIR"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\t7\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-prs.tsv"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\t7\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-prs.all.tsv"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-refs.tsv"
: >"$CLEANUP_GH_LOG"
FULL_CI_GH_BIN="$cleanup_dir/gh" CLEANUP_PR_MODE=match CLEANUP_REF_MODE=match \
    full_ci_cleanup_run || true
grep -q 'method PATCH' "$CLEANUP_GH_LOG" &&
    grep -q '/pulls/7$' "$CLEANUP_GH_LOG" ||
    fail "cleanup closes a matching PR"
grep -q 'method DELETE' "$CLEANUP_GH_LOG" &&
    grep -q '/git/refs/heads/full-ci-b/unit-test-run/s2/a$' "$CLEANUP_GH_LOG" ||
    fail "cleanup deletes a matching ref"
: >"$CLEANUP_GH_LOG"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\t7\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-prs.tsv"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\t7\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-prs.all.tsv"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-refs.tsv"
FULL_CI_GH_BIN="$cleanup_dir/gh" CLEANUP_PR_MODE=moved CLEANUP_REF_MODE=moved \
    full_ci_cleanup_run || true
if grep -qE '^PATCH |^DELETE ' "$CLEANUP_GH_LOG"; then
    fail "cleanup does not touch an object whose identity changed"
else
    ok "cleanup does not touch an object whose identity changed"
fi
: >"$CLEANUP_GH_LOG"
printf 'bigtomcat6/mergespan-sandbox-e2e-primary\tfull-ci-b/unit-test-run/s2/a\t%s\n' \
    "$(printf 'a%.0s' {1..40})" >"$FULL_CI_STATE_DIR/created-refs.tsv"
FULL_CI_GH_BIN="$cleanup_dir/gh" CLEANUP_REF_MODE=error \
    full_ci_cleanup_run || true
if grep -qE '^DELETE ' "$CLEANUP_GH_LOG"; then
    fail "cleanup does not delete when ref absence was not proven"
else
    ok "cleanup does not delete when ref absence was not proven"
fi
rm -rf "$FULL_CI_STATE_DIR" "$cleanup_dir"

# --- cold-start registration (exact repo/run/PR/branch identity) ------------

register_dir="$tmp/register-bin"
mkdir -p "$register_dir"
cat >"$register_dir/gh" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${REGISTER_GH_LOG:?}"
method=GET
path=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --method) method=$2; shift ;;
        api) ;;
        --header | --input) shift ;;
        -*) ;;
        *) path=$1 ;;
    esac
    shift
done
repo=bigtomcat6/mergespan-sandbox-e2e-coldstart
branch=full-ci-b/register-run/s1/coldstart
head=$(printf 'a%.0s' {1..40})
case "$method $path" in
    "GET /repos/$repo/pulls/41")
        head_ref=${REGISTER_HEAD_REF:-$branch}
        head_repo=${REGISTER_HEAD_REPO:-$repo}
        body=${REGISTER_BODY:-"<!-- sandbox-e2e run=register-run scenario=s1 -->"}
        printf '{"number":41,"state":"open","merged":false,
            "head":{"ref":"%s","sha":"%s","repo":{"full_name":"%s"}},
            "base":{"ref":"main","repo":{"full_name":"%s"}},
            "body":"%s"}\n' "$head_ref" "$head" "$head_repo" "$repo" "$body"
        ;;
    "GET /repos/$repo/git/ref/heads/$branch")
        if [ "${REGISTER_REF_ERROR:-0}" = 1 ]; then
            printf 'gh: Server Error (HTTP 502)\n' >&2
            exit 1
        fi
        printf '{"ref":"refs/heads/%s","object":{"type":"commit","sha":"%s"}}\n' "$branch" "$head"
        ;;
    *)
        printf 'unexpected registration call: %s %s\n' "$method" "$path" >&2
        exit 9
        ;;
esac
STUB
chmod +x "$register_dir/gh"
export REGISTER_GH_LOG="$tmp/register-gh.log"
FULL_CI_STATE_DIR="$tmp/register-state"
mkdir -p "$FULL_CI_STATE_DIR"
register_state="$FULL_CI_STATE_DIR/s1-prepared.json"
jq -cn --arg repo bigtomcat6/mergespan-sandbox-e2e-coldstart \
    '{repo: $repo, number: 41, branch: "full-ci-b/register-run/s1/coldstart",
      head_sha: ("a" * 40), base_sha: ("b" * 40), run_id: "register-run",
      url: "https://github.example/pr/41"}' >"$register_state"
: >"$REGISTER_GH_LOG"
if register_out=$(FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-coldstart FULL_CI_B_RUN_ID=register-run \
    FULL_CI_GH_BIN="$register_dir/gh" \
    full_ci_register_prepared_coldstart "$register_state" 2>&1); then
    ok "cold-start registration accepts a proven object"
else
    fail "cold-start registration accepts a proven object: $register_out"
fi
grep -q 'full-ci-b/register-run/s1/coldstart' "$FULL_CI_STATE_DIR/created-prs.tsv" 2>/dev/null &&
    grep -q 'full-ci-b/register-run/s1/coldstart' "$FULL_CI_STATE_DIR/created-refs.tsv" ||
    fail "cold-start registration records both objects"
FULL_CI_STATE_DIR="$tmp/register-state-other"
mkdir -p "$FULL_CI_STATE_DIR"
jq -cn --arg repo bigtomcat6/mergespan-sandbox-e2e-primary \
    '{repo: $repo, number: 41, branch: "full-ci-b/register-run/s1/coldstart",
      head_sha: ("a" * 40), base_sha: ("b" * 40), run_id: "register-run"}' >"$register_state"
if FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-coldstart FULL_CI_B_RUN_ID=register-run \
    FULL_CI_GH_BIN="$register_dir/gh" \
    full_ci_register_prepared_coldstart "$register_state" >/dev/null 2>&1; then
    fail "cold-start registration rejects another repository"
else
    ok "cold-start registration rejects another repository"
fi
if [ -s "$FULL_CI_STATE_DIR/created-prs.tsv" ] || [ -s "$FULL_CI_STATE_DIR/created-refs.tsv" ]; then
    fail "cold-start registration records nothing when identity is rejected"
else
    ok "cold-start registration records nothing when identity is rejected"
fi
jq -cn --arg repo bigtomcat6/mergespan-sandbox-e2e-coldstart \
    '{repo: $repo, number: 41, branch: "full-ci-b/register-run/s1/coldstart",
      head_sha: ("a" * 40), base_sha: ("b" * 40), run_id: "other-run"}' >"$register_state"
if FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-coldstart FULL_CI_B_RUN_ID=register-run \
    FULL_CI_GH_BIN="$register_dir/gh" \
    full_ci_register_prepared_coldstart "$register_state" >/dev/null 2>&1; then
    fail "cold-start registration rejects another run id"
else
    ok "cold-start registration rejects another run id"
fi
jq -cn --arg repo bigtomcat6/mergespan-sandbox-e2e-coldstart \
    '{repo: $repo, number: 41, branch: "full-ci-b/register-run/s1/coldstart",
      head_sha: ("a" * 40), base_sha: ("b" * 40), run_id: "register-run"}' >"$register_state"
if FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-coldstart FULL_CI_B_RUN_ID=register-run \
    REGISTER_HEAD_REPO=other/repo FULL_CI_GH_BIN="$register_dir/gh" \
    full_ci_register_prepared_coldstart "$register_state" >/dev/null 2>&1; then
    fail "cold-start registration rejects a PR whose head repository differs"
else
    ok "cold-start registration rejects a PR whose head repository differs"
fi
if FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-coldstart FULL_CI_B_RUN_ID=register-run \
    REGISTER_BODY='no marker here' FULL_CI_GH_BIN="$register_dir/gh" \
    full_ci_register_prepared_coldstart "$register_state" >/dev/null 2>&1; then
    fail "cold-start registration rejects a PR without the run marker"
else
    ok "cold-start registration rejects a PR without the run marker"
fi
if FULL_CI_REPO=bigtomcat6/mergespan-sandbox-e2e-coldstart FULL_CI_B_RUN_ID=register-run \
    REGISTER_REF_ERROR=1 FULL_CI_GH_BIN="$register_dir/gh" \
    full_ci_register_prepared_coldstart "$register_state" >/dev/null 2>&1; then
    fail "cold-start registration does not record when the branch read fails"
else
    ok "cold-start registration does not record when the branch read fails"
fi
rm -rf "$register_dir" "$tmp/register-state" "$tmp/register-state-other"

rm -rf "$FULL_CI_STATE_DIR"

# ---------------------------------------------------------------------------
# run-suite integration with a read-only unconfigured fake GitHub
# ---------------------------------------------------------------------------

run_dir="$tmp/run-suite-bin"
mkdir -p "$run_dir"
cat >"$run_dir/gh" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"${RUNSUITE_GH_LOG:?}"
printf 'gh: Not Found (HTTP 404)\n' >&2
exit 1
STUB
chmod +x "$run_dir/gh"
export RUNSUITE_GH_LOG="$tmp/run-suite-gh.log"
: >"$RUNSUITE_GH_LOG"
run_state="$tmp/run-suite-state"
set +e
PATH="$run_dir:$PATH" GH_TOKEN=dummy SANDBOX_E2E_APP_ID=9999 \
    FULL_CI_B_RUN_ID=unit-run FULL_CI_STATE_DIR="$run_state" \
    FULL_CI_SUITE_STARTED_EPOCH="$(date -u '+%s')" \
    bash "$suite_dir/bin/run-suite.sh" smoke >/dev/null 2>"$tmp/run-suite.err"
run_rc=$?
set -e
expect_eq "an unconfigured suite exits non-green" 1 "$run_rc"
expect_eq "the suite result records not_configured" not_configured "$(jq -r '.overall' "$run_state/results.json")"
expect_eq "the suite result uses the stable schema" 1 "$(jq -r '.schema' "$run_state/results.json")"
expect_eq "the suite result names the selected scenario" S0 "$(jq -r '.scenarios[0].scenario' "$run_state/results.json")"
grep -q 'NOT GREEN' "$run_state/summary.md" || fail "an unconfigured summary is not green"
if grep -qE '^POST |^PUT |^PATCH |^DELETE ' "$RUNSUITE_GH_LOG"; then
    fail "the unconfigured suite performed a write"
else
    ok "the unconfigured suite performs no write"
fi

# ---------------------------------------------------------------------------
# Workflow policy (static)
# ---------------------------------------------------------------------------

workflow="$repo_root/.github/workflows/sandbox-e2e.yml"
[ -f "$workflow" ] || fail "sandbox-e2e workflow exists"

grep -q 'schedule:' "$workflow" || fail "nightly schedule is declared"
grep -q 'workflow_dispatch:' "$workflow" || fail "manual dispatch is declared"
if grep -qE '^  pull_request:|^  push:' "$workflow"; then
    fail "the sandbox workflow runs only on schedule/manual"
else
    ok "the sandbox workflow runs only on schedule/manual"
fi
grep -q 'issues: write' "$workflow" && fail "issues: write must not be granted"
grep -q 'contents: write' "$workflow" && fail "contents: write must not be granted"
grep -q 'contents: read' "$workflow" || fail "contents: read is the job permission"
grep -q 'runs-on: ubuntu-24.04' "$workflow" || fail "the secrets job must use a clean hosted runner"
grep -q 'cancel-in-progress: false' "$workflow" || fail "runs are serial, not cancelled"
grep -q 'timeout-minutes: 90' "$workflow" || fail "a total job timeout is set"
if grep -q 'refs/heads/main' "$workflow"; then
    fail "the workflow does not hard-code a branch ref"
else
    ok "the workflow does not hard-code a branch ref"
fi
# The credential guard must compare the complete default-branch ref, not the
# short name (a tag can share the short name).
grep -q "github.ref == format('refs/heads/{0}', github.event.repository.default_branch)" "$workflow" ||
    fail "the workflow guards on the full default-branch ref"
grep -q 'github.ref_name == github.event.repository.default_branch' "$workflow" &&
    fail "the workflow must not authorize on the short ref name"
grep -q 'environment: full-ci-sandbox-e2e' "$workflow" ||
    fail "the job is attached to a protectable environment"
grep -q 'deployment branch' "$workflow" ||
    fail "the workflow documents that the environment branch policy is user-configured"
grep -q 'FULL_CI_STATE_DIR' "$workflow" ||
    fail "the workflow exports one shared state directory"
grep -q '\$GITHUB_ENV' "$workflow" ||
    fail "the shared state directory is exported through GITHUB_ENV"
if grep -q 'DIAGNOSTICS' "$workflow"; then
    fail "the workflow does not pass console diagnostics/cookies"
else
    ok "the workflow has no diagnostics cookie or URL"
fi
grep -q 'bin/register-coldstart.sh' "$workflow" ||
    fail "cold-start state is verified and registered before the suite"
grep -q 'COLDSTART_STATE' "$workflow" || fail "the cold-start state is passed explicitly"
preflight_line=$(grep -n 'run: bash full-ci-b/bin/preflight.sh' "$workflow" | cut -d: -f1)
register_line=$(grep -n 'run: bash full-ci-b/bin/register-coldstart.sh' "$workflow" | cut -d: -f1)
if [ -n "$preflight_line" ] && [ -n "$register_line" ] && [ "$preflight_line" -lt "$register_line" ]; then
    ok "the credential preflight runs before cold-start registration"
else
    fail "the credential preflight runs before cold-start registration"
fi
grep -q 'coldstart_state' "$workflow" || fail "the dispatch input is documented"

# The preflight must not probe outside the dedicated allowlist.
if grep -qE "gh api[^#]* /user|SANDBOX_E2E_CANARY|x-oauth-scopes|command -v curl|curl --" "$suite_dir/bin/preflight.sh"; then
    fail "preflight probes outside the dedicated allowlist"
else
    ok "preflight is limited to the dedicated allowlist"
fi

# Scenario fixtures use the real hidden fixture directory, only S5's active PR
# carries the sleep control file, and S6 uses a per-round conflict path.
if grep -R '"sandbox-e2e/' -n "$suite_dir/scenarios" >/dev/null 2>&1; then
    fail "a scenario writes outside the .sandbox-e2e fixture directory"
else
    ok "scenario fixture paths use .sandbox-e2e"
fi
[ "$(grep -c '\.sandbox-e2e/sleep' "$suite_dir/scenarios/s5-urgent-behind-active.sh")" -eq 1 ] ||
    fail "only S5's active PR should carry the sleep control file"
grep -q '\.sandbox-e2e/conflicts/$(full_ci_run_id).txt' "$suite_dir/scenarios/s6-merge-conflict.sh" ||
    fail "S6 uses a per-round unique conflict path"
grep -q 'full_ci_wait_workflow_run_sha_status' "$suite_dir/scenarios/s4-push-while-running.sh" &&
    grep -q 'full_ci_run_was_cancelled' "$suite_dir/scenarios/s4-push-while-running.sh" ||
    fail "S4 saves the in_progress run and requires a real cancellation"
grep -q 'full_ci_wait_workflow_run_sha_status' "$suite_dir/scenarios/s5-urgent-behind-active.sh" &&
    grep -q 'full_ci_run_was_cancelled' "$suite_dir/scenarios/s5-urgent-behind-active.sh" &&
    grep -q 'run_conclusion" != success' "$suite_dir/scenarios/s5-urgent-behind-active.sh" &&
    grep -q '!= in_progress' "$suite_dir/scenarios/s5-urgent-behind-active.sh" ||
    fail "S5 saves the in_progress run, keeps it in_progress through urgent promotion, rejects cancellation, and requires success"
grep -q 'run_one S8 ' "$suite_dir/bin/run-suite.sh" ||
    fail "S8 is registered in the suite runner"
grep -q 'full_ci_wait_status_comment' "$suite_dir/scenarios/s8-status-comment-lifecycle.sh" &&
    grep -q 'full_ci_status_comments' "$suite_dir/scenarios/s8-status-comment-lifecycle.sh" &&
    grep -q 'full_ci_wait_check_status_any' "$suite_dir/scenarios/s8-status-comment-lifecycle.sh" ||
    fail "S8 requires the same mutable status comment and a fresh same-head gate"
grep -q '".sandbox-e2e/fail": null' "$suite_dir/scenarios/s8-status-comment-lifecycle.sh" ||
    fail "S8 fixes the failure with a new head instead of reusing the failed candidate"
grep -q 'SANDBOX_E2E_ENABLED' "$workflow" || fail "the nightly schedule is opt-in"
grep -q 'secrets.SANDBOX_E2E_GH_TOKEN' "$workflow" || fail "the dedicated sandbox token is referenced"
grep -q 'secrets.GITHUB_TOKEN' "$workflow" && fail "GITHUB_TOKEN must not be used for sandbox writes"
grep -q 'secrets.5961926' "$workflow" && fail "the development App id is not a secret"


# ---------------------------------------------------------------------------
# Setup script safety (fake gh, no network, no writes)
# ---------------------------------------------------------------------------

setup_dir="$tmp/setup-bin"
mkdir -p "$setup_dir"
cat >"$setup_dir/gh" <<'STUB'
#!/usr/bin/env bash
# Log the method/path and return canned read responses. Never performs a write.
printf '%s\n' "$*" >>"${SETUP_GH_LOG:?}"
method=GET
path=
include=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --method) method=$2; shift ;;
        api) ;;
        --header | --input) shift ;;
        --include) include=1 ;;
        -*) ;;
        *) path=$1 ;;
    esac
    shift
done
repo=$(printf '%s' "$path" | sed -n 's#^/repos/\([^/]*/[^/]*\).*#\1#p')
role=${repo##*-e2e-}
case "$SETUP_ROLE_OVERRIDE" in
    '') ;;
    *) role=$SETUP_ROLE_OVERRIDE ;;
esac
marker=$(printf '{"role":"%s","harness":"full-ci-b","schema":1}' "$role" | base64 | tr -d '\n')
fixture_response() {
    if [ "$include" = 1 ]; then
        printf 'HTTP/2 %s\r\nx-github-request-id: offline\r\n\r\n' "$1"
    fi
    printf '%s\n' "$2"
    if [ "$1" != 200 ]; then
        printf 'gh: error (HTTP %s)\n' "$1" >&2
        return 1
    fi
}
case "$method $path" in
    "GET /repos/"*"/contents/.sandbox-e2e/config.json"*)
        if [ "${SETUP_MISSING_REPO:-0}" = 1 ] || [ "${SETUP_NO_MARKER:-0}" = 1 ]; then
            printf 'gh: Not Found (HTTP 404)\n' >&2
            exit 1
        fi
        fixture_response 200 "$(printf '{"path":".sandbox-e2e/config.json","type":"file","sha":"%s","content":"%s"}' \
            "$(printf 'a%.0s' {1..40})" "$marker")"
        ;;
    "GET /repos/"*"/contents/"*)
        mode=404
        if [ "${SETUP_ERROR_ROLE:-$role}" = "$role" ]; then
            mode=${SETUP_READ_MODE:-404}
        fi
        case "$mode" in
            404) fixture_response 404 '{"message":"Not Found"}' ;;
            malformed) fixture_response 200 '{"message":"not a fixture file"}' ;;
            malformed-404) fixture_response 404 'not JSON' ;;
            *) fixture_response "$mode" '{"message":"Not Found (HTTP 404)"}' ;;
        esac
        ;;
    "GET /repos/"*"/git/ref/heads/main")
        printf '{"object":{"sha":"%s"}}\n' "$(printf 'a%.0s' {1..40})"
        ;;
    "GET /repos/"*"/git/commits/"*) printf '{"tree":{"sha":"%s"}}\n' "$(printf 'a%.0s' {1..40})" ;;
    "GET /repos/"*"/labels/"*) printf '{}\n' ;;
    "POST /repos/"*"/git/"* | "PATCH /repos/"*"/git/refs/heads/main")
        payload=$(cat)
        if [ "${SETUP_ALLOW_WRITE_STUB:-0}" != 1 ]; then
            exit 9
        fi
        printf 'payload %s\n' "$payload" >>"$SETUP_GH_LOG"
        printf '{"sha":"%s"}\n' "$(printf 'b%.0s' {1..40})"
        ;;
    "GET /repos/"*)
        if [ "${SETUP_MISSING_REPO:-0}" = 1 ]; then
            printf 'gh: Not Found (HTTP 404)\n' >&2
            exit 1
        fi
        visibility=public
        [ "$role" = noinfer ] && visibility=${SETUP_NOINFER_VISIBILITY:-private}
        default_branch=main
        [ "${SETUP_WRONG_BRANCH:-0}" = 1 ] && default_branch=master
        printf '{"full_name":"%s","default_branch":"%s","archived":false,"visibility":"%s","size":10}\n' \
            "$repo" "$default_branch" "$visibility"
        ;;
    *)
        # Preview never writes. An allowed write in a test is a failure.
        printf 'unexpected write in setup test: %s %s\n' "$method" "$path" >&2
        exit 9
        ;;
esac
STUB
chmod +x "$setup_dir/gh"
export SETUP_GH_LOG="$tmp/setup-gh.log"
: >"$SETUP_GH_LOG"
run_setup() {
    PATH="$setup_dir:$PATH" GH_TOKEN=dummy bash "$suite_dir/bin/setup-sandbox.sh" "$@"
}

if run_setup --stage fixtures >/dev/null 2>&1; then
    ok "setup preview exits cleanly against a dedicated repository"
else
    fail "setup preview exits cleanly against a dedicated repository"
fi
if grep -qE -- '--method (POST|PUT|PATCH|DELETE)' "$SETUP_GH_LOG"; then
    fail "setup preview performed a write"
else
    ok "setup preview performs no write"
fi
if run_setup --stage repos >/dev/null 2>&1; then
    fail "setup still offers a repository-creation stage"
else
    ok "setup refuses the removed repository-creation stage"
fi
if SETUP_MISSING_REPO=1 run_setup --stage fixtures --apply >/dev/null 2>&1; then
    fail "setup created or seeded a missing repository"
else
    ok "setup refuses to create a missing repository"
fi
if SETUP_NO_MARKER=1 run_setup --stage fixtures --apply >/dev/null 2>&1; then
    fail "setup wrote to a repository without the dedicated marker"
else
    ok "setup refuses a repository without the dedicated marker"
fi
if SETUP_WRONG_BRANCH=1 run_setup --stage fixtures --apply >/dev/null 2>&1; then
    fail "setup wrote to a repository whose default branch is not main"
else
    ok "setup refuses a non-main default branch"
fi
if SETUP_NOINFER_VISIBILITY=public run_setup --stage fixtures --apply >/dev/null 2>&1; then
    fail "setup wrote to a repository with the wrong visibility"
else
    ok "setup refuses a mismatched visibility"
fi
if grep -qE -- '--method (POST|PUT|PATCH|DELETE)' "$SETUP_GH_LOG"; then
    fail "a refused setup stage performed a write"
else
    ok "refused setup stages perform no write"
fi
: >"$SETUP_GH_LOG"
if SETUP_ALLOW_WRITE_STUB=1 run_setup --stage fixtures --role primary --apply >/dev/null 2>&1 &&
    grep -q -- '--method PATCH .*git/refs/heads/main' "$SETUP_GH_LOG" && grep -q '"force":false' "$SETUP_GH_LOG"; then
    ok "confirmed fixture 404 permits a fast-forward install"
else
    fail "confirmed fixture 404 permits a fast-forward install"
fi
if grep -q '/contents/.*?ref=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa$' "$SETUP_GH_LOG" &&
    ! (grep '/contents/' "$SETUP_GH_LOG" | grep -v '?ref=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa$' >/dev/null); then
    ok "all fixture reads use the captured base SHA"
else
    fail "all fixture reads use the captured base SHA"
fi
for read_error in 403 429 503 malformed malformed-404; do
    : >"$SETUP_GH_LOG"
    if SETUP_ALLOW_WRITE_STUB=1 SETUP_READ_MODE=$read_error SETUP_ERROR_ROLE=noinfer \
        run_setup --stage fixtures --role primary,noinfer --apply >/dev/null 2>&1 ||
        grep -qE -- '--method (POST|PUT|PATCH|DELETE)' "$SETUP_GH_LOG"; then
        fail "fixture read error $read_error stops setup before any writes"
    else
        ok "fixture read error $read_error stops setup before any writes"
    fi
done
rm -rf "$setup_dir"

printf '\n%d passed, %d failed\n' "$pass" "$failed"
[ "$failed" -eq 0 ]

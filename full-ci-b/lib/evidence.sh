#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Pure evidence checks. These functions take GitHub JSON and print a verdict;
# they never call the API. Offline tests exercise every decision without a
# network or a repository.

set -euo pipefail

full_ci_is_commit_sha() {
    local value=${1:-}
    case "$value" in
        *[!0-9a-fA-F]* | '') return 1 ;;
    esac
    [ "${#value}" -eq 40 ] || [ "${#value}" -eq 64 ]
}

# full_ci_candidate_verdict COMMIT_JSON BASE_SHA HEAD_SHA
# Mirrors crates/engine/src/queue_api.rs::verified_candidate: the candidate must
# be a commit with exactly two distinct parents whose set is {base, head}, a
# different base and head, and a commit-shaped tree SHA. The creation push A is
# a single-parent commit and is therefore excluded even when main has moved.
full_ci_candidate_verdict() {
    local commit_json=$1 base=$2 head=$3
    printf '%s' "$commit_json" | jq -r --arg base "$base" --arg head "$head" '
        def is_sha: type == "string" and (length == 40 or length == 64) and test("^[0-9a-fA-F]+$");
        (.sha // "") as $sha
        | (.tree.sha // "") as $tree
        | ([.parents[]?.sha] // []) as $parents
        | if $sha == "" then "candidate commit has no SHA"
          elif $base == $head then "candidate base and head are the same commit"
          elif ($parents | length) != 2 then "candidate does not have exactly two parents"
          elif ($parents | unique | length) != 2 then "candidate parents are not distinct"
          elif (($parents | sort) != ([$base, $head] | sort)) then
              "candidate parents \($parents | sort | join(",")) != base,head"
          elif ($tree | is_sha | not) then "candidate tree is not a commit SHA"
          else "ok" end'
}

# Prints "ok" or a stable mismatch reason for the final squash commit.
full_ci_merge_matches() {
    local merge_json=$1 base_sha=$2 candidate_tree_sha=$3
    printf '%s' "$merge_json" | jq -r --arg base "$base_sha" --arg tree "$candidate_tree_sha" '
        if (.sha // "") == "" then "missing merge commit"
        elif ((.parents // []) | length) != 1 then "merge commit does not have exactly one parent"
        elif .parents[0].sha != $base then "merge parent \(.parents[0].sha) != original base \($base)"
        elif (.tree.sha // "") != $tree then "merge tree \(.tree.sha // "") != candidate tree \($tree)"
        else "ok" end'
}

# full_ci_pr_identity_verdict PR_JSON REPO RUN_ID BRANCH HEAD_SHA
# Cleanup and S1 registration only act on an object they can still prove belongs
# to this run: same repository on both sides, the recorded head branch and SHA,
# base main, and this run's body marker.
full_ci_pr_identity_verdict() {
    local pr_json=$1 repo=$2 run=$3 branch=$4 head_sha=$5
    printf '%s' "$pr_json" | jq -r \
        --arg repo "$repo" --arg marker "<!-- sandbox-e2e run=$run " \
        --arg branch "$branch" --arg head "$head_sha" '
        if ((.number // 0) | type) != "number" or (.number // 0) <= 0 then "PR has no number"
        elif (.head.repo.full_name // "") != $repo then "PR head repository \(.head.repo.full_name // "missing") != \($repo)"
        elif (.base.repo.full_name // "") != $repo then "PR base repository \(.base.repo.full_name // "missing") != \($repo)"
        elif (.head.ref // "") != $branch then "PR head ref \(.head.ref // "missing") != \($branch)"
        elif (.base.ref // "") != "main" then "PR base ref \(.base.ref // "missing") != main"
        elif ((.body // "") | contains($marker) | not) then "PR body does not carry this run marker"
        elif $head != "" and (.head.sha // "") != $head then
            "PR head SHA \(.head.sha // "missing") != recorded \($head)"
        else "ok" end'
}

# full_ci_ref_identity_verdict REF_JSON BRANCH SHA
# A recorded branch may be deleted only while it still points at the exact
# commit this run recorded. A moved ref is reported, never deleted.
full_ci_ref_identity_verdict() {
    local ref_json=$1 branch=$2 sha=$3
    printf '%s' "$ref_json" | jq -r --arg ref "refs/heads/$branch" --arg sha "$sha" '
        if (.ref // "") != $ref then "ref \(.ref // "missing") != \($ref)"
        elif (.object.type // "") != "commit" then "ref does not point at a commit"
        elif (.object.sha // "") != $sha then "ref SHA \(.object.sha // "missing") != recorded \($sha)"
        else "ok" end'
}

# Newest push run for an exact head SHA with the requested status. Selecting
# the live run before a cancellation is what ties the later conclusion to the
# run that actually entered in_progress.
full_ci_workflow_run_for_sha_status() {
    local runs_json=$1 sha=$2 status=$3
    printf '%s' "$runs_json" | jq -r --arg sha "$sha" --arg status "$status" '
        [ .workflow_runs[]?
          | select(.head_sha == $sha and .event == "push" and .status == $status) ]
        | sort_by(.id) | last // empty'
}

full_ci_run_conclusion() {
    local run_json=$1
    printf '%s' "$run_json" | jq -r '.conclusion // ""'
}

# full_ci_worker_refusal_evidence FILE REPO NUMBER HEAD_SHA
# A dedicated-environment, redacted record that the Worker received this
# delivery and refused it. It is the only accepted proof of the S7 refusal
# reason. Prints the redacted correlation fields; unknown or secret-bearing
# records fail closed.
full_ci_worker_refusal_evidence() {
    local file=$1 repo=$2 number=$3 head_sha=$4
    [ -s "$file" ] || return 1
    jq -e --arg repo "$repo" --arg head "$head_sha" --argjson number "$number" '
        type == "object"
        and .repo == $repo
        and .number == $number
        and .head_sha == $head
        and .action == "labeled"
        and .outcome == "refused"
        and ((.reason // "") | type == "string" and length > 0)
        and ((.delivery_id // "") | type == "string" and length > 0)
        and ((keys - ["repo", "number", "delivery_id", "head_sha", "action", "outcome", "reason"]) | length == 0)
    ' "$file" >/dev/null 2>&1 || return 1
    jq -c '{repo, number, delivery_id, head_sha, action, outcome, reason}' "$file"
}

# True only for a completed, genuinely cancelled run. A failure is a different
# observation and must never satisfy a cancellation expectation.
full_ci_run_was_cancelled() {
    local run_json=$1
    printf '%s' "$run_json" | jq -e '
        .status == "completed" and .conclusion == "cancelled"' >/dev/null
}

full_ci_check_app_matches() {
    local checks_json=$1 name=$2 app_id=$3
    local actual
    actual=$(full_ci_check_run_app_id "$checks_json" "$name")
    [ -n "$actual" ] && [ "$actual" = "$app_id" ]
}

# Accepts either effective branch rules (rule objects) or full rulesets
# (objects with a `rules` array) and returns required check contexts.
full_ci_required_contexts() {
    local rules_json=$1
    printf '%s' "$rules_json" | jq -c '
        [ .[]? | if has("rules") then .rules[]? else . end
          | select(.type == "required_status_checks")
          | .parameters.required_status_checks[]? ]
        | unique_by([.context, (.integration_id // 0)])'
}

# full_ci_inference_decision RULESETS_JSON
# Prints "infer" or "refuse:<reason>". Mirrors crates/github/src/checks.rs:
# - no required_status_checks rule -> refuse;
# - `mergespan` is excluded before integration validation;
# - a context with no integration_id/null is an unbound Actions check;
# - integration_id 0 is invalid;
# - any other integration id must be GitHub Actions (15368), otherwise the
#   whole inference fails closed instead of dropping the foreign requirement.
full_ci_inference_decision() {
    local rulesets_json=$1
    printf '%s' "$rulesets_json" | jq -r '
        [ .[]? | if has("rules") then .rules[]? else . end
          | select(.type == "required_status_checks") ] as $rules
        | if ($rules | length) == 0 then "refuse:no required_status_checks rule applies to the base branch"
          else
            [ $rules[] | .parameters.required_status_checks[]? | select(.context != "mergespan") ] as $checks
            | ( [ $checks[] | select(.integration_id == 0) ][0] ) as $invalid
            | ( [ $checks[]
                  | select(.integration_id != null and .integration_id != 0 and .integration_id != 15368) ][0] ) as $foreign
            | if $invalid != null then "refuse:required check `\($invalid.context)` has an invalid integration_id"
              elif $foreign != null then "refuse:required check `\($foreign.context)` is bound to integration \($foreign.integration_id), not GitHub Actions"
              elif ($checks | length) == 0 then "refuse:the required checks contain no check other than MergeSpan'"'"'s own gate check"
              else "infer"
              end
          end'
}

# full_ci_ruleset_fingerprint RULESET_JSON
# Canonical JSON used to prove a nightly run did not edit rulesets.
full_ci_ruleset_fingerprint() {
    local ruleset_json=$1
    printf '%s' "$ruleset_json" | jq -Sc '.'
}

full_ci_rulesets_fingerprint() {
    local rulesets_json=$1
    printf '%s' "$rulesets_json" | jq -Sc 'sort_by(.id) | map({id, name, target, enforcement, conditions, rules, bypass_actors})'
}

full_ci_fixture_check_name() {
    printf 'sandbox-verify / fast\n'
}

full_ci_runner_name_is_hosted() {
    local jobs_json=$1
    printf '%s' "$jobs_json" | jq -e '
        [ .jobs[]? | .runner_name // "" | select(startswith("GitHub Actions")) ]
        | length > 0' >/dev/null
}

# full_ci_status_comments COMMENTS_JSON APP_ID
# Parses the App's single mutable pull-request status comment. The canonical
# marker is one single-line HTML comment rendered by
# crates/core/src/status.rs::StatusSnapshot::marker_comment:
#
#   <!-- mergespan:status v1 {"state":"removed","reason":"check_failed",
#   "head_sha":"<B>","candidate_sha":"<C>",
#   "failures":[{"name":"sandbox-verify / fast","url":"<job-url>"}],
#   "updated_at":<milliseconds>} -->
#
# The six marker fields are the contract: state, reason, head_sha,
# candidate_sha, failures and updated_at. `state` is one of queued, validating,
# merged or removed. Only comments whose `performed_via_github_app.id` equals
# the configured App are considered, so a human quoting the marker is never
# mistaken for the status comment; the scenario separately enforces the exact
# six-key payload. Tolerated aliases are normalized here, not treated as the
# acceptance contract.
full_ci_status_comments() {
    local comments_json=$1 app_id=$2
    printf '%s' "$comments_json" | jq -c --arg app "$app_id" '
        def norm_check:
            if type == "string" then {name: ., details_url: "", conclusion: ""}
            elif type == "object" then
                {name: ((.name // .check // .check_name // .context // "") | tostring),
                 details_url: ((.details_url // .detailsUrl // .url // .job_url // "") | tostring),
                 conclusion: ((.conclusion // "") | tostring)}
            else {name: "", details_url: "", conclusion: ""} end;
        def optional_text:
            if . == null then "" else tostring end;
        [ .[]
          | select(((.performed_via_github_app.id? // 0) | tostring) == $app)
          | . as $comment
          | [ (($comment.body // "")
               | match("<!--\\s*mergespan:status(:v1|\\s+v1)?\\s+(\\{[\\s\\S]*?\\})\\s*-->"; "g")) ]
          | .[]
          | .captures as $captures
          | ($captures[1].string // "") as $payload
          | (try ($payload | fromjson) catch null) as $data
          | select($data != null)
          | select((($captures[0].string // "") != "")
                   or ((($data.version // $data.v // 0) | tostring) == "1"))
          | {id: $comment.id,
             url: ($comment.html_url // ""),
             body: ($comment.body // ""),
             state: (((($data.state // $data.status // "") | tostring)) | ascii_downcase),
             reason: ((($data.reason // "") | tostring)),
             head: (((($data.head_sha // $data.head // $data.headSha // "")) | tostring)),
             candidate: (((($data.candidate_sha // $data.candidate // $data.candidateSha // null)) | optional_text)),
             failures: ([($data.failures // $data.failed_checks // $data.failed_check_list // $data.failedChecks // [])[]? | norm_check]),
             merge_sha: (((($data.merge_sha // $data.merge // $data.mergeSha // null)) | optional_text)),
             updated_at: (((($data.updated_at // $data.updatedAt // "")) | tostring)),
             marker_keys: ($data | keys)}
        ]'
}

# full_ci_status_marker_keys_verdict NORMALIZED_COMMENT_JSON
# The core marker is `deny_unknown_fields`; the six keys are part of the v1
# contract. Aliases are tolerated by the parser for older experiments, but an
# acceptance run requires the exact six-key payload so a silent schema drift is
# visible.
full_ci_status_marker_keys_verdict() {
    local comment_json=$1
    printf '%s' "$comment_json" | jq -r '
        if (.marker_keys | sort) ==
           ["candidate_sha", "failures", "head_sha", "reason", "state", "updated_at"]
        then "ok"
        else "unexpected keys: \((.marker_keys // []) | sort | join(","))"
        end'
}

# full_ci_malformed_status_comments COMMENTS_JSON APP_ID
# Counts App comments that look like a status comment but carry no parseable v1
# marker. Duplicate or malformed status comments must fail the scenario rather
# than be silently ignored.
full_ci_malformed_status_comments() {
    local comments_json=$1 app_id=$2
    printf '%s' "$comments_json" | jq -r --arg app "$app_id" '
        def valid_markers:
            [ (.body // "")
              | match("<!--\\s*mergespan:status(:v1|\\s+v1)?\\s+(\\{[\\s\\S]*?\\})\\s*-->"; "g") ]
            | map(.captures as $captures
                  | ($captures[1].string // "") as $payload
                  | (try ($payload | fromjson) catch null) as $data
                  | select($data != null)
                  | select((($captures[0].string // "") != "")
                           or ((($data.version // $data.v // 0) | tostring) == "1")))
            | length;
        [ .[]
          | select(((.performed_via_github_app.id? // 0) | tostring) == $app)
          | select(((.body // "") | test("mergespan:status")))
          | select((valid_markers) != 1)
        ] | length'
}

# full_ci_status_updated_at_verdict VALUE
# The core marker's `updated_at` is an integer millisecond clock. Accept only a
# plausible epoch-millisecond value (13+ digits); seconds, ISO strings and junk
# are rejected so the field cannot silently change units.
full_ci_status_updated_at_verdict() {
    local value=${1:-}
    printf '%s' "$value" | jq -Rr '
        if test("^[0-9]+$") and (tonumber >= 1000000000000) then "ok" else "invalid" end'
}

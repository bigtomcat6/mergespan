#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scenario mechanics: create namespaced commits and pull requests, poll GitHub
# observable objects, and verify merge evidence. Nothing here decides a
# scenario's verdict; it only returns the object or times out.

set -euo pipefail

FULL_CI_POLL_SECONDS=${FULL_CI_POLL_SECONDS:-5}
FULL_CI_CANDIDATE_TIMEOUT=${FULL_CI_CANDIDATE_TIMEOUT:-300}
FULL_CI_MERGE_TIMEOUT=${FULL_CI_MERGE_TIMEOUT:-600}
FULL_CI_DEQUEUE_TIMEOUT=${FULL_CI_DEQUEUE_TIMEOUT:-240}
FULL_CI_RUN_TIMEOUT=${FULL_CI_RUN_TIMEOUT:-600}
FULL_CI_REFUSAL_TIMEOUT=${FULL_CI_REFUSAL_TIMEOUT:-120}

full_ci_sleep() {
    sleep "$FULL_CI_POLL_SECONDS"
}

full_ci_deadline_after() {
    printf '%s\n' $(( $(date -u '+%s') + $1 ))
}

# Identity records. Cleanup refuses an object whose current head/branch/SHA does
# not match one of the identities this run created.
full_ci_record_created_ref() {
    local branch=$1 sha=$2
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-refs.tsv" \
        "$(printf '%s\t%s\t%s' "$FULL_CI_REPO" "$branch" "$sha")"
}

full_ci_record_created_pr() {
    local number=$1 branch=$2 head_sha=$3 row
    row=$(printf '%s\t%s\t%s\t%s' "$FULL_CI_REPO" "$number" "$branch" "$head_sha")
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-prs.tsv" "$row" || return 1
    # Cleanup empties the queue file as it processes; keep an append-only view
    # so the write boundary can still prove a PR belongs to this run.
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-prs.all.tsv" "$row"
}

# full_ci_append_unique FILE LINE
full_ci_append_unique() {
    local file=$1 line=$2
    grep -Fqx "$line" "$file" 2>/dev/null || printf '%s\n' "$line" >>"$file"
}

full_ci_pr_json() {
    local number=$1
    full_ci_get_pull "$number"
}

full_ci_verify_written_ref() {
    local ref=$1 branch=$2 sha=$3 url
    url="https://api.github.com/repos/$FULL_CI_REPO/git/refs/heads/$branch"
    jq -es --arg url "$url" 'length == 1 and .[0].url == $url' <<<"$ref" >/dev/null &&
        [ "$(full_ci_ref_identity_verdict "$ref" "$branch" "$sha")" = ok ]
}

full_ci_begin_branch_write() {
    local hold=$1
    mkdir -p "${hold%/*}" && (set -o noclobber; : >"$hold")
}

full_ci_report_unverified_write() {
    local operation=$1 branch=$2 sha=$3
    printf 'Unverified %s in %s: %s, intended head %s. Automatic cleanup will leave this branch and its PR untouched.\n' \
        "$operation" "$FULL_CI_REPO" "$branch" "$sha" >&2
    printf 'Operator: inspect the exact sandbox ref and any PR with that head branch. Only close an open, unmerged PR after verifying both repositories, base main, the exact head SHA and the run marker (run=%s). Delete only the verified namespaced ref at that SHA, after checking no other PR uses it; otherwise leave both untouched. Do not retry or force-update blindly.\n' \
        "$(full_ci_run_id)" >&2
    return 1
}

# full_ci_create_pr_with_files SCENARIO SLUG FILES_JSON TITLE_SUFFIX [BASE_SHA]
# FILES_JSON is an object of path -> text. Only verified writes are recorded.
full_ci_create_pr_with_files() {
    local scenario=$1 slug=$2 files_json=$3 title_suffix=$4
    local base_sha=${5:-}
    local branch commit marker body ref pr number url hold

    if [ -z "$base_sha" ]; then
        base_sha=$(full_ci_get_base_sha) || return 1
    fi
    branch=$(full_ci_branch_for "$scenario" "$slug") || return 1
    full_ci_is_namespaced_branch "$branch" || return 1
    marker=$(full_ci_pr_marker "$scenario") || return 1
    body=$(printf '%s\n\nFull CI B sandbox scenario. Run: `%s`.' "$marker" "$(full_ci_run_id)") || return 1
    if ! commit=$(full_ci_create_commit "$base_sha" "sandbox-e2e: $branch" "$files_json"); then
        printf 'Could not confirm commit creation for %s; no branch or PR write attempted.\n' "$branch" >&2
        return 1
    fi
    hold=$(full_ci_cleanup_hold_path "$FULL_CI_REPO" "$branch") || return 1
    full_ci_begin_branch_write "$hold" || return 1
    if ! ref=$(full_ci_create_ref "$branch" "$commit") || ! full_ci_verify_written_ref "$ref" "$branch" "$commit"; then
        full_ci_report_unverified_write 'ref creation' "$branch" "$commit"
        return 1
    fi

    if ! pr=$(full_ci_create_pull "$branch" "[sandbox-e2e $scenario] $title_suffix" "$body") ||
        [ "$(full_ci_pr_identity_verdict "$pr" "$FULL_CI_REPO" "$(full_ci_run_id)" "$branch" "$commit")" != ok ] ||
        ! jq -es --arg marker "$marker" 'length == 1 and (.[0].body | contains($marker))' <<<"$pr" >/dev/null ||
        ! number=$(jq -er '.number | select(. == floor)' <<<"$pr") ||
        ! url=$(jq -er '.html_url | strings | select(length > 0)' <<<"$pr"); then
        full_ci_report_unverified_write 'PR creation' "$branch" "$commit"
        return 1
    fi
    if ! full_ci_record_created_ref "$branch" "$commit" || ! full_ci_record_created_pr "$number" "$branch" "$commit" || ! rm -f "$hold"; then
        full_ci_report_unverified_write 'registration after PR creation' "$branch" "$commit"
        return 1
    fi
    jq -cn \
        --arg repo "$FULL_CI_REPO" \
        --arg base_sha "$base_sha" \
        --arg head_sha "$commit" \
        --arg branch "$branch" \
        --argjson number "$number" \
        --arg url "$url" \
        --argjson pr "$pr" \
        '{repo: $repo, base_sha: $base_sha, head_sha: $head_sha, branch: $branch, number: $number, url: $url, pr: $pr}'
}

# full_ci_push_to_pr_branch NUMBER FILES_JSON
# Adds one fast-forward commit to the pull request head. The wrapper forbids
# force updates. The new head is recorded as another identity of the same PR.
full_ci_push_to_pr_branch() {
    local number=$1 files_json=$2 pr branch head commit body hold ref row run
    full_ci_is_created_pr "$number" || return 1
    run=$(full_ci_run_id) || return 1
    pr=$(full_ci_pr_json "$number") || return 1
    branch=$(jq -er '.head.ref | strings' <<<"$pr") || return 1
    head=$(full_ci_json_sha '.head.sha' <<<"$pr") || return 1
    full_ci_is_namespaced_branch "$branch" || return 1
    [ "$(full_ci_pr_identity_verdict "$pr" "$FULL_CI_REPO" "$run" "$branch" "$head")" = ok ] || return 1
    row=$(printf '%s\t%s\t%s\t%s' "$FULL_CI_REPO" "$number" "$branch" "$head")
    grep -Fqx "$row" "$FULL_CI_STATE_DIR/created-prs.all.tsv" || return 1
    if ! commit=$(full_ci_create_commit "$head" "sandbox-e2e: push to PR #$number ($branch)" "$files_json"); then
        printf 'Could not confirm commit creation for %s; no branch update attempted.\n' "$branch" >&2
        return 1
    fi
    body=$(jq -cn --arg sha "$commit" '{sha: $sha, force: false}') || return 1
    hold=$(full_ci_cleanup_hold_path "$FULL_CI_REPO" "$branch") || return 1
    full_ci_begin_branch_write "$hold" || return 1
    if ! ref=$(full_ci_api PATCH "$(full_ci_repo_api "/git/refs/heads/$branch")" "$body") ||
        ! full_ci_verify_written_ref "$ref" "$branch" "$commit" ||
        ! pr=$(full_ci_pr_json "$number") ||
        [ "$(full_ci_pr_identity_verdict "$pr" "$FULL_CI_REPO" "$run" "$branch" "$commit")" != ok ] ||
        [ "$(jq -er '.number' <<<"$pr")" != "$number" ]; then
        full_ci_report_unverified_write "ref update for PR #$number" "$branch" "$commit"
        return 1
    fi
    if ! full_ci_record_created_ref "$branch" "$commit" || ! full_ci_record_created_pr_head "$number" "$branch" "$commit" || ! rm -f "$hold"; then
        full_ci_report_unverified_write "registration after ref update for PR #$number" "$branch" "$commit"
        return 1
    fi
    printf '%s\n' "$commit"
}

full_ci_record_created_pr_head() {
    local number=$1 branch=$2 head_sha=$3
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-prs.all.tsv" \
        "$(printf '%s\t%s\t%s\t%s' "$FULL_CI_REPO" "$number" "$branch" "$head_sha")"
}

# full_ci_register_prepared_coldstart STATE_FILE
# Verifies a decoded prepare-coldstart.sh state against the allowlist, this run
# id, the PR head repository/ref/SHA and body marker, and the branch SHA, then
# records both objects for cleanup. Prints a reason and returns 1 when any
# identity cannot be proven; callers must then not touch the repository.
full_ci_register_prepared_coldstart() {
    local state_file=$1 repo recorded_run number branch head_sha pr verdict ref ref_verdict state merged
    jq -e 'type == "object" and (.number | type) == "number" and .number > 0' "$state_file" >/dev/null 2>&1 || {
        printf 'prepared state is not a prepared S1 object\n' >&2
        return 1
    }
    repo=$(jq -r '.repo // empty' "$state_file")
    recorded_run=$(jq -r '.run_id // empty' "$state_file")
    number=$(jq -r '.number' "$state_file")
    branch=$(jq -r '.branch // empty' "$state_file")
    head_sha=$(jq -r '.head_sha // empty' "$state_file")
    [ "$repo" = "$FULL_CI_REPO" ] || {
        printf "prepared state targets '%s', not the allowlist coldstart repository '%s'\n" "$repo" "$FULL_CI_REPO" >&2
        return 1
    }
    [ "$recorded_run" = "$(full_ci_run_id)" ] || {
        printf "prepared state belongs to run '%s', not '%s'\n" "$recorded_run" "$(full_ci_run_id)" >&2
        return 1
    }
    full_ci_is_namespaced_branch "$branch" || {
        printf "prepared branch '%s' is not in this run's namespace\n" "$branch" >&2
        return 1
    }
    full_ci_is_commit_sha "$head_sha" || {
        printf 'prepared head sha is not a commit SHA\n' >&2
        return 1
    }
    pr=$(full_ci_get_pull "$number") || {
        printf 'prepared PR #%s could not be read\n' "$number" >&2
        return 1
    }
    verdict=$(full_ci_pr_identity_verdict "$pr" "$repo" "$recorded_run" "$branch" "$head_sha")
    [ "$verdict" = ok ] || {
        printf 'prepared PR #%s identity does not match: %s\n' "$number" "$verdict" >&2
        return 1
    }
    state=$(printf '%s' "$pr" | jq -r '.state')
    merged=$(printf '%s' "$pr" | jq -r '.merged')
    [ "$state" = open ] && [ "$merged" = false ] || {
        printf 'prepared PR #%s is not open and unmerged (state=%s merged=%s)\n' "$number" "$state" "$merged" >&2
        return 1
    }
    ref=$(full_ci_get_ref_maybe "$branch") || {
        printf 'prepared branch %s could not be read\n' "$branch" >&2
        return 1
    }
    ref_verdict=$(full_ci_ref_identity_verdict "$ref" "$branch" "$head_sha")
    [ "$ref_verdict" = ok ] || {
        printf 'prepared branch identity does not match: %s\n' "$ref_verdict" >&2
        return 1
    }
    # Idempotent: the workflow verifies before the suite and the scenario
    # re-proves immediately before its first mutation. Do not duplicate rows.
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-prs.tsv" \
        "$(printf '%s\t%s\t%s\t%s' "$repo" "$number" "$branch" "$head_sha")"
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-prs.all.tsv" \
        "$(printf '%s\t%s\t%s\t%s' "$repo" "$number" "$branch" "$head_sha")"
    full_ci_append_unique "$FULL_CI_STATE_DIR/created-refs.tsv" \
        "$(printf '%s\t%s\t%s' "$repo" "$branch" "$head_sha")"
    return 0
}

# full_ci_wait_candidate PR [TIMEOUT]
# Waits for MergeSpan's candidate ref and returns it only when it matches the
# engine's exact shape: exactly two parents whose set is the current main base
# and the pull request head. The branch-creation push A has one parent and is
# excluded even if main moved since the PR was opened. The current base is read
# on every poll, so a rebuilt candidate is matched against its real base.
full_ci_wait_candidate() {
    local pr=$1 timeout=${2:-$FULL_CI_CANDIDATE_TIMEOUT}
    local deadline branch current_base sha commit pr_json head_sha verdict
    deadline=$(full_ci_deadline_after "$timeout")
    branch="mergespan/queue/$pr"
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        if sha=$(full_ci_get_ref_sha_maybe "$branch" 2>/dev/null) &&
            current_base=$(full_ci_get_base_sha 2>/dev/null) &&
            pr_json=$(full_ci_pr_json "$pr" 2>/dev/null) &&
            [ -n "$sha" ] && [ "$sha" != "$current_base" ]; then
            head_sha=$(printf '%s' "$pr_json" | jq -r '.head.sha // empty')
            commit=$(full_ci_get_commit "$sha" 2>/dev/null) || true
            if [ -n "$commit" ]; then
                verdict=$(full_ci_candidate_verdict "$commit" "$current_base" "$head_sha")
                if [ "$verdict" = ok ]; then
                    jq -cn \
                        --arg sha "$sha" \
                        --arg tree "$(printf '%s' "$commit" | jq -r '.tree.sha')" \
                        --arg branch "$branch" \
                        --arg base "$current_base" \
                        --arg head "$head_sha" \
                        '{candidate_sha: $sha, candidate_tree_sha: $tree, branch: $branch, base_sha: $base, head_sha: $head}'
                    return 0
                fi
            fi
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for a two-parent candidate for PR #%s\n' "$pr" >&2
    return 1
}

# A confirmed-absent candidate ref (proven 404). Timeout returns 1; any other
# API failure returns 2 so the caller can report an unproven absence separately.
full_ci_wait_candidate_gone() {
    local pr=$1 timeout=${2:-$FULL_CI_DEQUEUE_TIMEOUT}
    local deadline branch rc
    deadline=$(full_ci_deadline_after "$timeout")
    branch="mergespan/queue/$pr"
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        rc=0
        full_ci_get_ref_maybe "$branch" >/dev/null 2>&1 || rc=$?
        if [ "$rc" -eq 3 ]; then
            printf '%s\n' "$branch"
            return 0
        fi
        if [ "$rc" -ne 0 ]; then
            printf 'could not prove candidate branch %s absent (rc=%s)\n' "$branch" "$rc" >&2
            return 2
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for candidate branch %s to be deleted\n' "$branch" >&2
    return 1
}

full_ci_wait_pr_merged() {
    local number=$1 timeout=${2:-$FULL_CI_MERGE_TIMEOUT}
    local deadline pr
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        pr=$(full_ci_pr_json "$number")
        if printf '%s' "$pr" | jq -e '.merged == true' >/dev/null; then
            printf '%s\n' "$pr"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for PR #%s to merge\n' "$number" >&2
    return 1
}

full_ci_wait_pr_unmerged_stable() {
    local number=$1 timeout=${2:-30}
    local deadline pr
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        pr=$(full_ci_pr_json "$number")
        printf '%s' "$pr" | jq -e '.merged != true' >/dev/null || {
            printf 'PR #%s merged unexpectedly\n' "$number" >&2
            return 1
        }
        full_ci_sleep
    done
    full_ci_pr_json "$number"
}

full_ci_wait_label_absent() {
    local number=$1 label=$2 timeout=${3:-$FULL_CI_DEQUEUE_TIMEOUT}
    local deadline issue labels
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        issue=$(full_ci_get_issue "$number")
        labels=$(full_ci_labels_json "$issue")
        if ! full_ci_has_label "$labels" "$label"; then
            printf '%s\n' "$issue"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for label %s to leave PR #%s\n' "$label" "$number" >&2
    return 1
}

full_ci_wait_comment() {
    local number=$1 pattern=$2 app_id=${3:-} timeout=${4:-$FULL_CI_DEQUEUE_TIMEOUT}
    local deadline comments url
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        comments=$(full_ci_list_comments "$number")
        url=$(full_ci_comment_matches "$comments" "$pattern" "$app_id")
        if [ -n "$url" ]; then
            printf '%s\n' "$url"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for PR #%s comment matching %s\n' "$number" "$pattern" >&2
    return 1
}

# full_ci_wait_status_comment NUMBER APP_ID STATE_ERE [TIMEOUT] [CANDIDATE] [MERGE_SHA] [REQUIRE_CLEAN]
# Waits for exactly one valid App status comment whose marker state matches,
# optionally for an exact candidate, an exact merge SHA, and an empty failed
# check list. Filtering the candidate/merge/clean fields here prevents a
# just-started requeue from being read mid-update with stale failure data.
# Distinguishes the states the caller must not paper over:
#   0  matched; prints the normalized comment object
#   1  timeout
#   2  duplicate status comments (never update-in-place)
#   3  malformed status marker
full_ci_wait_status_comment() {
    local number=$1 app_id=$2 pattern=${3:-.*} timeout=${4:-$FULL_CI_DEQUEUE_TIMEOUT}
    local candidate=${5:-} merge_sha=${6:-} require_clean=${7:-0}
    local deadline comments statuses count malformed match
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        comments=$(full_ci_list_comments "$number")
        malformed=$(full_ci_malformed_status_comments "$comments" "$app_id")
        if [ "$malformed" -gt 0 ]; then
            printf 'PR #%s has %s App comment(s) with a missing or malformed status marker\n' \
                "$number" "$malformed" >&2
            return 3
        fi
        statuses=$(full_ci_status_comments "$comments" "$app_id")
        count=$(printf '%s' "$statuses" | jq 'length')
        if [ "$count" -gt 1 ]; then
            printf 'PR #%s has %s status comments; the contract is one updated in place\n' \
                "$number" "$count" >&2
            return 2
        fi
        if [ "$count" -eq 1 ]; then
            match=$(printf '%s' "$statuses" | jq -c \
                --arg pattern "$pattern" \
                --arg candidate "$candidate" \
                --arg merge_sha "$merge_sha" \
                --argjson require_clean "$require_clean" '
                    .[0]
                    | select(.state | test($pattern; "i"))
                    | select($candidate == "" or .candidate == $candidate)
                    | select($merge_sha == "" or .merge_sha == $merge_sha)
                    | select($require_clean == 0 or (.failures | length) == 0)')
            if [ -n "$match" ]; then
                printf '%s\n' "$match"
                return 0
            fi
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for PR #%s status comment state %s\n' "$number" "$pattern" >&2
    return 1
}

full_ci_wait_check_status() {
    local sha=$1 name=$2 wanted=$3 timeout=${4:-$FULL_CI_CANDIDATE_TIMEOUT}
    local deadline checks status
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        checks=$(full_ci_list_check_runs "$sha")
        status=$(full_ci_check_run_status "$checks" "$name")
        if [ "$status" = "$wanted" ]; then
            printf '%s\n' "$checks"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for check %s on %s to be %s\n' "$name" "$sha" "$wanted" >&2
    return 1
}

# full_ci_wait_check_status_any SHA NAME ERE [TIMEOUT]
# Returns the full check-run list when the named check's status matches any
# alternative. A requeue scenario uses this to accept the fresh queued or
# in_progress gate without depending on which state the next poll happens to
# see.
full_ci_wait_check_status_any() {
    local sha=$1 name=$2 pattern=$3 timeout=${4:-$FULL_CI_CANDIDATE_TIMEOUT}
    local deadline checks status
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        checks=$(full_ci_list_check_runs "$sha")
        status=$(full_ci_check_run_status "$checks" "$name")
        if printf '%s' "$status" | grep -qE "$pattern"; then
            printf '%s\n' "$checks"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for check %s on %s to match %s\n' "$name" "$sha" "$pattern" >&2
    return 1
}

full_ci_wait_check_completed() {
    local sha=$1 name=$2 timeout=${3:-$FULL_CI_RUN_TIMEOUT}
    local deadline checks status
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        checks=$(full_ci_list_check_runs "$sha")
        status=$(full_ci_check_run_status "$checks" "$name")
        if [ "$status" = completed ]; then
            printf '%s\n' "$checks"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for check %s on %s to complete\n' "$name" "$sha" >&2
    return 1
}

# full_ci_wait_check_completed_summary SHA NAME PATTERN [TIMEOUT]
# Requires both completed status and a matching output summary. This is how the
# final merged gate is read: the same attempt can briefly be completed/success
# with "Validation passed; merge pending" before the squash, so a bare
# completed check is not terminal evidence.
full_ci_wait_check_completed_summary() {
    local sha=$1 name=$2 pattern=$3 timeout=${4:-$FULL_CI_DEQUEUE_TIMEOUT}
    local deadline checks status summary
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        checks=$(full_ci_list_check_runs "$sha")
        status=$(full_ci_check_run_status "$checks" "$name")
        summary=$(full_ci_check_run_summary "$checks" "$name")
        if [ "$status" = completed ] && printf '%s' "$summary" | grep -qiE "$pattern"; then
            printf '%s\n' "$checks"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for check %s on %s to complete with summary %s\n' "$name" "$sha" "$pattern" >&2
    return 1
}

full_ci_wait_check_summary() {
    local sha=$1 name=$2 pattern=$3 timeout=${4:-$FULL_CI_DEQUEUE_TIMEOUT}
    local deadline checks summary
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        checks=$(full_ci_list_check_runs "$sha")
        summary=$(full_ci_check_run_summary "$checks" "$name")
        if printf '%s' "$summary" | grep -qiE "$pattern"; then
            printf '%s\n' "$checks"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for check %s on %s to say %s\n' "$name" "$sha" "$pattern" >&2
    return 1
}

# full_ci_wait_workflow_run_sha_status SHA STATUS [TIMEOUT]
# Returns the newest push workflow run for this exact head SHA in the requested
# status. S4/S5 capture the id of the run that actually entered in_progress and
# later require that same run (not any other run on the SHA) to be cancelled.
full_ci_wait_workflow_run_sha_status() {
    local sha=$1 wanted=$2 timeout=${3:-$FULL_CI_RUN_TIMEOUT}
    local deadline runs run
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        runs=$(full_ci_list_workflow_runs_for_sha)
        run=$(full_ci_workflow_run_for_sha_status "$runs" "$sha" "$wanted")
        if [ -n "$run" ]; then
            printf '%s\n' "$run"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for a push run on %s to be %s\n' "$sha" "$wanted" >&2
    return 1
}

# full_ci_wait_workflow_run_id_terminal ID [TIMEOUT]
full_ci_wait_workflow_run_id_terminal() {
    local id=$1 timeout=${2:-$FULL_CI_RUN_TIMEOUT}
    local deadline run status
    deadline=$(full_ci_deadline_after "$timeout")
    while [ "$(date -u '+%s')" -lt "$deadline" ]; do
        run=$(full_ci_get_workflow_run "$id")
        status=$(printf '%s' "$run" | jq -r '.status // ""')
        if [ "$status" = completed ]; then
            printf '%s\n' "$run"
            return 0
        fi
        full_ci_sleep
    done
    printf 'timed out waiting for workflow run %s to finish\n' "$id" >&2
    return 1
}

# full_ci_verify_merge NUMBER BASE_SHA CANDIDATE_TREE_SHA
# Prints an evidence object and exits non-zero on any mismatch.
full_ci_verify_merge() {
    local number=$1 base_sha=$2 candidate_tree_sha=$3 pr merge_sha merge_json verdict
    pr=$(full_ci_pr_json "$number") || {
        printf 'PR #%s could not be read\n' "$number" >&2
        return 1
    }
    merge_sha=$(printf '%s' "$pr" | jq -r '.merge_commit_sha // empty')
    if [ -z "$merge_sha" ]; then
        printf 'PR #%s has no merge commit SHA\n' "$number" >&2
        return 1
    fi
    merge_json=$(full_ci_get_commit "$merge_sha") || {
        printf 'merge commit %s could not be read\n' "$merge_sha" >&2
        return 1
    }
    verdict=$(full_ci_merge_matches "$merge_json" "$base_sha" "$candidate_tree_sha")
    if [ "$verdict" != ok ]; then
        jq -cn --arg verdict "$verdict" --argjson pr "$pr" --argjson merge "$merge_json" \
            '{mismatch: $verdict, pr: $pr, merge_commit: $merge}'
        printf 'merge evidence mismatch: %s\n' "$verdict" >&2
        return 1
    fi
    jq -cn --argjson pr "$pr" --argjson merge "$merge_json" \
        '{pr: $pr, merge_commit: $merge, parent: $merge.parents[0].sha, tree: $merge.tree.sha}'
}

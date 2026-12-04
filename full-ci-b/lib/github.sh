#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Thin, read-mostly GitHub helpers. Every call goes through lib/api.sh, so the
# allowlist and write boundary are enforced for all scenarios.

set -euo pipefail

full_ci_urlencode() {
    jq -rn --arg value "$1" '$value | @uri'
}

full_ci_repo_api() {
    printf '/repos/%s%s\n' "$FULL_CI_REPO" "$1"
}

full_ci_get_repo() {
    full_ci_api GET "$(full_ci_repo_api '')"
}

full_ci_get_base_sha() {
    full_ci_api GET "$(full_ci_repo_api '/git/ref/heads/main')" | jq -r '.object.sha'
}

full_ci_get_commit() {
    local sha=$1
    full_ci_api GET "$(full_ci_repo_api "/git/commits/$sha")"
}

full_ci_get_ref_maybe() {
    local ref=$1
    full_ci_api_get_maybe "$(full_ci_repo_api "/git/ref/heads/$ref")"
}

full_ci_get_ref_sha_maybe() {
    local ref=$1 out rc
    if out=$(full_ci_get_ref_maybe "$ref"); then
        printf '%s\n' "$out" | jq -r '.object.sha'
        return 0
    else
        rc=$?
        return "$rc"
    fi
}

full_ci_list_refs_prefix() {
    local prefix=$1 out rc
    if out=$(full_ci_api_get_maybe "$(full_ci_repo_api "/git/matching-refs/heads/$prefix")"); then
        printf '%s\n' "$out"
        return 0
    else
        rc=$?
        return "$rc"
    fi
}

full_ci_get_file_maybe() {
    local path=$1 ref=$2
    full_ci_api_get_maybe "$(full_ci_repo_api "/contents/$path")?ref=$(full_ci_urlencode "$ref")"
}

full_ci_file_absent() {
    local path=$1 ref=$2 rc=0
    full_ci_get_file_maybe "$path" "$ref" >/dev/null 2>&1 || rc=$?
    case "$rc" in
        0) return 1 ;; # present
        3) return 0 ;; # confirmed 404
        *) return 2 ;; # unknown; callers must fail closed
    esac
}

full_ci_list_rulesets() {
    full_ci_api GET "$(full_ci_repo_api '/rulesets?per_page=100&includes_parents=false')"
}

full_ci_get_ruleset() {
    local id=$1
    full_ci_api GET "$(full_ci_repo_api "/rulesets/$id")"
}

full_ci_list_check_runs() {
    local sha=$1
    full_ci_api GET "$(full_ci_repo_api "/commits/$sha/check-runs?per_page=100")"
}

full_ci_list_workflow_runs_for_sha() {
    # The repository run list has no head_sha filter; fetch recent push runs
    # and filter by head_sha in the caller. Keeping the branch-filtered call
    # above would stop working as soon as MergeSpan deletes the candidate ref.
    full_ci_api GET "$(full_ci_repo_api '/actions/runs?event=push&per_page=100')"
}

full_ci_get_workflow_run() {
    local id=$1
    full_ci_api GET "$(full_ci_repo_api "/actions/runs/$id")"
}

full_ci_list_run_jobs() {
    local id=$1
    full_ci_api GET "$(full_ci_repo_api "/actions/runs/$id/jobs?per_page=100")"
}

full_ci_get_pull() {
    local number=$1
    full_ci_api GET "$(full_ci_repo_api "/pulls/$number")"
}

full_ci_get_issue() {
    local number=$1
    full_ci_api GET "$(full_ci_repo_api "/issues/$number")"
}

full_ci_list_comments() {
    local number=$1
    full_ci_api GET "$(full_ci_repo_api "/issues/$number/comments?per_page=100")"
}

full_ci_list_open_pulls() {
    full_ci_api GET "$(full_ci_repo_api '/pulls?state=open&per_page=100')"
}

full_ci_json_sha() {
    local expr=$1 sha
    sha=$(jq -ers 'if length == 1 then .[0] | ('"$expr"') | strings else empty end') || return 1
    full_ci_is_hex_sha "$sha" || return 1
    printf '%s\n' "$sha"
}

full_ci_create_blob() {
    local content=$1 body
    body=$(jq -cn --arg content "$content" '{content: $content, encoding: "utf-8"}') || return 1
    full_ci_api POST "$(full_ci_repo_api '/git/blobs')" "$body" | full_ci_json_sha '.sha'
}

# A string value creates or replaces a blob. A JSON null removes the path from
# the resulting tree (GitHub's tree API uses `sha: null` for a deletion), so a
# scenario can fix a pull request with a normal fast-forward commit.
full_ci_create_tree_from_files() {
    local base_tree=$1 files_json=$2 entries paths path kind content blob_sha body
    entries='[]'
    paths=$(jq -er 'keys | join("\n")' <<<"$files_json") || return 1
    while IFS= read -r path; do
        [ -n "$path" ] || continue
        kind=$(jq -r --arg path "$path" '.[$path] | type' <<<"$files_json") || return 1
        case "$kind" in
            string)
                content=$(jq -er --arg path "$path" '.[$path]' <<<"$files_json") || return 1
                blob_sha=$(full_ci_create_blob "$content") || return 1
                entries=$(printf '%s' "$entries" | jq -c \
                    --arg path "$path" --arg sha "$blob_sha" \
                    '. + [{path: $path, mode: "100644", type: "blob", sha: $sha}]') || return 1
                ;;
            null)
                entries=$(printf '%s' "$entries" | jq -c --arg path "$path" \
                    '. + [{path: $path, mode: "100644", type: "blob", sha: null}]') || return 1
                ;;
            *)
                return 1
                ;;
        esac
    done <<<"$paths"
    body=$(jq -cn --arg base "$base_tree" --argjson entries "$entries" \
        '{base_tree: $base, tree: $entries}') || return 1
    full_ci_api POST "$(full_ci_repo_api '/git/trees')" "$body" | full_ci_json_sha '.sha'
}

# full_ci_create_commit BASE_SHA MESSAGE FILES_JSON
# BASE_SHA is required: this harness never creates a root commit or a first
# branch. FILES_JSON maps repository-relative paths to text content.
full_ci_create_commit() {
    local base_sha=$1 message=$2 files_json=$3 base_tree tree body parent_json
    full_ci_is_hex_sha "$base_sha" || return 1
    base_tree=$(full_ci_get_commit "$base_sha" | full_ci_json_sha '.tree.sha') || return 1
    parent_json=$(jq -cn --arg sha "$base_sha" '[$sha]') || return 1
    tree=$(full_ci_create_tree_from_files "$base_tree" "$files_json") || return 1
    body=$(jq -cn --arg message "$message" --arg tree "$tree" --argjson parents "$parent_json" \
        '{message: $message, tree: $tree, parents: $parents}') || return 1
    full_ci_api POST "$(full_ci_repo_api '/git/commits')" "$body" | full_ci_json_sha '.sha'
}

full_ci_create_ref() {
    local branch=$1 sha=$2 body
    body=$(jq -cn --arg ref "refs/heads/$branch" --arg sha "$sha" '{ref: $ref, sha: $sha}') || return 1
    full_ci_api POST "$(full_ci_repo_api '/git/refs')" "$body"
}

full_ci_delete_ref() {
    local branch=$1
    full_ci_api DELETE "$(full_ci_repo_api "/git/refs/heads/$branch")" >/dev/null
}

full_ci_create_pull() {
    local head=$1 title=$2 body_text=$3 body
    body=$(jq -cn --arg head "$head" --arg title "$title" --arg body "$body_text" \
        '{head: $head, base: "main", title: $title, body: $body, draft: false}') || return 1
    full_ci_api POST "$(full_ci_repo_api '/pulls')" "$body"
}

full_ci_close_pull() {
    local number=$1
    full_ci_api PATCH "$(full_ci_repo_api "/pulls/$number")" '{"state":"closed"}' >/dev/null
}

full_ci_add_labels() {
    local number=$1 labels_json=$2 body
    body=$(jq -cn --argjson labels "$labels_json" '{labels: $labels}')
    full_ci_api POST "$(full_ci_repo_api "/issues/$number/labels")" "$body" >/dev/null
}

# Full name -> PR number. The body marker keeps cleanup scoped even if a
# branch-name prefix is ever reused.
full_ci_pr_marker() {
    local scenario=$1
    printf '<!-- sandbox-e2e run=%s scenario=%s -->' "$(full_ci_run_id)" "$scenario"
}

full_ci_comment_matches() {
    local comments_json=$1 pattern=$2 app_id=${3:-}
    printf '%s' "$comments_json" | jq -r --arg pattern "$pattern" --arg app "$app_id" '
        [ .[]
          | select((.body // "") | test($pattern; "i"))
          | select(
              $app == "" or
              (((.performed_via_github_app.id? // 0) | tostring) == $app)
            )
          | .html_url
        ] | first // empty'
}

full_ci_check_run() {
    local checks_json=$1 name=$2
    # Check run ids increase monotonically, so the highest id is the newest
    # write even when two runs started in the same second.
    printf '%s' "$checks_json" | jq -r --arg name "$name" '
        [ .check_runs[] | select(.name == $name) ]
        | sort_by(.id) | last // empty'
}

full_ci_check_run_status() {
    local checks_json=$1 name=$2
    full_ci_check_run "$checks_json" "$name" | jq -r '.status // ""'
}

full_ci_check_run_conclusion() {
    local checks_json=$1 name=$2
    full_ci_check_run "$checks_json" "$name" | jq -r '.conclusion // ""'
}

full_ci_check_run_app_id() {
    local checks_json=$1 name=$2
    full_ci_check_run "$checks_json" "$name" | jq -r '.app.id // empty'
}

full_ci_check_run_summary() {
    local checks_json=$1 name=$2
    full_ci_check_run "$checks_json" "$name" | jq -r '.output.summary // ""'
}

full_ci_check_run_title() {
    local checks_json=$1 name=$2
    full_ci_check_run "$checks_json" "$name" | jq -r '.output.title // ""'
}

full_ci_check_run_details_url() {
    local checks_json=$1 name=$2
    full_ci_check_run "$checks_json" "$name" | jq -r '.details_url // ""'
}

full_ci_workflow_run_field() {
    local run_json=$1 field=$2
    printf '%s' "$run_json" | jq -r --arg field "$field" '.[$field] // ""'
}

full_ci_labels_json() {
    printf '%s' "$1" | jq -c '[.labels[].name]'
}

full_ci_has_label() {
    local labels_json=$1 label=$2
    printf '%s' "$labels_json" | jq -e --arg label "$label" 'index($label) != null' >/dev/null
}

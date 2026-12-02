#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# The complete GitHub write boundary for the Full CI B harness.
#
# A scenario may create commits in new branches, open pull requests, add or
# remove the two queue labels, and close its own pull requests. It may not
# update repository settings, rulesets, secrets, workflows, the default branch,
# MergeSpan's candidate refs, or any repository outside the checked-in
# allowlist. Unsupported writes fail before the GitHub CLI is invoked.

set -euo pipefail

FULL_CI_GH_BIN=${FULL_CI_GH_BIN:-gh}

full_ci_api_reject() {
    FULL_CI_WRITE_REJECT=$1
    return 1
}

full_ci_is_hex_sha() {
    local value=${1:-}
    case "$value" in
        *[!0-9a-fA-F]* | '') return 1 ;;
    esac
    [ "${#value}" -eq 40 ] || [ "${#value}" -eq 64 ]
}

# Label and close operations are restricted to pull requests this run created.
# prepare-coldstart.sh records its PR before the App is installed, so S1 is
# covered too.
full_ci_is_created_pr() {
    local number=${1:-} file repo recorded
    case "$number" in
        '' | *[!0-9]*) return 1 ;;
    esac
    file="${FULL_CI_STATE_DIR:-}/created-prs.all.tsv"
    [ -f "$file" ] || file="${FULL_CI_STATE_DIR:-}/created-prs.tsv"
    [ -f "$file" ] || return 1
    while IFS=$'\t' read -r repo recorded _; do
        if [ "$recorded" = "$number" ] && [ "$repo" = "${FULL_CI_REPO:-}" ]; then
            return 0
        fi
    done <"$file"
    return 1
}

# full_ci_check_write METHOD PATH [BODY]
#
# Prints nothing. Returns 0 only for the narrow set of mutations the harness
# owns. On failure, FULL_CI_WRITE_REJECT contains a human-readable reason.
full_ci_check_write() {
    local method=$1 path=$2 body=${3:-}
    local prefix rel ref sha base

    FULL_CI_WRITE_REJECT=
    if ! full_ci_allowlist_repo "${FULL_CI_REPO:-}" >/dev/null; then
        full_ci_api_reject "repository '${FULL_CI_REPO:-}' is not in the sandbox allowlist"
        return 1
    fi
    case "$method" in
        POST | PATCH | DELETE) ;;
        *)
            full_ci_api_reject "method $method is not an allowed harness mutation"
            return 1
            ;;
    esac

    prefix="/repos/$FULL_CI_REPO/"
    case "$path" in
        "$prefix"*) rel=${path#"$prefix"} ;;
        *)
            full_ci_api_reject "path '$path' is outside the active sandbox repository"
            return 1
            ;;
    esac

    case "$method $rel" in
        "POST git/blobs" | "POST git/trees" | "POST git/commits")
            printf '%s' "$body" | jq -e 'type == "object"' >/dev/null 2>&1 ||
                full_ci_api_reject "malformed JSON body for $rel"
            ;;
        "POST git/refs")
            ref=$(printf '%s' "$body" | jq -r '.ref // empty' 2>/dev/null || true)
            sha=$(printf '%s' "$body" | jq -r '.sha // empty' 2>/dev/null || true)
            if [ -z "$ref" ] || [ -z "$sha" ]; then
                full_ci_api_reject "git/refs POST needs ref and sha"
            elif [ "${ref#refs/heads/}" = "$ref" ] ||
                ! full_ci_is_namespaced_branch "${ref#refs/heads/}"; then
                full_ci_api_reject "ref '$ref' is outside this run's namespace or is not a valid ref"
            elif ! full_ci_is_hex_sha "$sha"; then
                full_ci_api_reject "git/refs POST sha is not a commit SHA"
            fi
            ;;
        "PATCH git/refs/heads/"* | "DELETE git/refs/heads/"*)
            if ! full_ci_is_namespaced_branch "${rel#git/refs/heads/}"; then
                full_ci_api_reject "ref update '$rel' is outside this run's namespace or is not a valid ref"
            fi
            if [ "$method" = PATCH ]; then
                sha=$(printf '%s' "$body" | jq -r '.sha // empty' 2>/dev/null || true)
                if [ -z "$sha" ] || ! full_ci_is_hex_sha "$sha"; then
                    full_ci_api_reject "git/refs PATCH sha is not a commit SHA"
                elif printf '%s' "$body" | jq -e '.force == true' >/dev/null 2>&1; then
                    full_ci_api_reject "force updates are never allowed"
                fi
            fi
            ;;
        "POST pulls")
            ref=$(printf '%s' "$body" | jq -r '.head // empty' 2>/dev/null || true)
            base=$(printf '%s' "$body" | jq -r '.base // empty' 2>/dev/null || true)
            if [ -z "$ref" ] || ! full_ci_is_namespaced_branch "$ref"; then
                full_ci_api_reject "pull request head is outside this run's namespace or is not a valid ref"
            elif [ "$base" != "main" ]; then
                full_ci_api_reject "pull requests must target main"
            fi
            ;;
        "PATCH pulls/"*)
            if [[ $rel =~ ^pulls/([0-9]+)$ ]] &&
                full_ci_is_created_pr "${BASH_REMATCH[1]}" &&
                printf '%s' "$body" | jq -e 'type == "object" and . == {state:"closed"}' >/dev/null 2>&1; then
                :
            else
                full_ci_api_reject "the only allowed pull request PATCH is closing a PR this run created"
            fi
            ;;
        "POST issues/"*)
            if [[ $rel =~ ^issues/([0-9]+)/labels$ ]] &&
                full_ci_is_created_pr "${BASH_REMATCH[1]}" &&
                printf '%s' "$body" |
                jq -e '(.labels | type) == "array" and ((.labels - ["queue","urgent"]) | length) == 0' \
                    >/dev/null 2>&1; then
                :
            else
                full_ci_api_reject "only queue and urgent labels may be added to a PR this run created"
            fi
            ;;
        "POST actions/workflows/hosted-runner-smoke.yml/dispatches")
            # The smoke only proves a hosted runner is available. It never
            # edits a workflow, and it must target the default branch.
            if printf '%s' "$body" | jq -e 'type == "object" and . == {ref:"main"}' >/dev/null 2>&1; then
                :
            else
                full_ci_api_reject "the runner smoke may only be dispatched on main"
            fi
            ;;
        "DELETE issues/"*)
            if [[ $rel =~ ^issues/([0-9]+)/labels/(queue|urgent)$ ]] &&
                full_ci_is_created_pr "${BASH_REMATCH[1]}"; then
                :
            else
                full_ci_api_reject "only queue and urgent labels may be removed from a PR this run created"
            fi
            ;;
        *)
            full_ci_api_reject "write '$method $path' is not in the harness allowlist"
            return 1
            ;;
    esac
    if [ -n "$FULL_CI_WRITE_REJECT" ]; then
        return 1
    fi
    return 0
}

# full_ci_api METHOD PATH [BODY]
#
# Every GitHub call from the E2E harness goes through this function. Reads are
# confined to the active sandbox repository; writes additionally pass
# full_ci_check_write. Errors from gh are passed through on stderr; the token
# is inherited through GH_TOKEN and never placed on a command line.
full_ci_api() {
    local method=$1 path=$2 body=${3:-}
    local prefix="/repos/${FULL_CI_REPO:-}"

    [ -n "${FULL_CI_REPO:-}" ] || full_ci_die "FULL_CI_REPO is not set"
    full_ci_allowlist_repo "$FULL_CI_REPO" >/dev/null ||
        full_ci_die "repository '$FULL_CI_REPO' is not in the sandbox allowlist"
    [[ $path == /* ]] || full_ci_die "GitHub API path must start with /: $path"
    case "$path" in
        *$'\n'* | *$'\r'*) full_ci_die "GitHub API path contains a newline" ;;
        */secrets* | */keys* | */variables* | */environments*)
            full_ci_die "sensitive metadata reads are not part of the harness contract: $path"
            ;;
    esac

    case "$method" in
        GET | HEAD)
            case "$path" in
                "$prefix" | "$prefix"/*) ;;
                *) full_ci_die "read '$path' is outside the active sandbox repository" ;;
            esac
            "$FULL_CI_GH_BIN" api --method "$method" \
                --header 'Accept: application/vnd.github+json' "$path"
            ;;
        POST | PATCH | DELETE)
            if ! full_ci_check_write "$method" "$path" "$body"; then
                full_ci_die "refused GitHub write: $FULL_CI_WRITE_REJECT"
            fi
            if [ -n "$body" ]; then
                printf '%s' "$body" | "$FULL_CI_GH_BIN" api --method "$method" \
                    --header 'Accept: application/vnd.github+json' \
                    --input - "$path"
            else
                "$FULL_CI_GH_BIN" api --method "$method" \
                    --header 'Accept: application/vnd.github+json' "$path"
            fi
            ;;
        *)
            full_ci_die "unsupported HTTP method: $method"
            ;;
    esac
}

# Like full_ci_api GET, but maps an HTTP 404 to exit code 3 so callers can
# distinguish "not found yet" from transport or authorization failures.
full_ci_api_get_maybe() {
    local path=$1 err out rc
    err=$(mktemp "${TMPDIR:-/tmp}/full-ci-b-gh.XXXXXX")
    if out=$(full_ci_api GET "$path" 2>"$err"); then
        printf '%s' "$out"
        rm -f "$err"
        return 0
    fi
    rc=$?
    if grep -q 'HTTP 404' "$err"; then
        rm -f "$err"
        return 3
    fi
    cat "$err" >&2
    rm -f "$err"
    return "$rc"
}

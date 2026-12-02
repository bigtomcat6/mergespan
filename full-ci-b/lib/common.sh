#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Shared, side-effect-free helpers for the Full CI B sandbox harness.
#
# Everything in this file is safe to source in offline tests. It never calls
# GitHub, never reads a token, and never writes to a repository. The write
# boundary lives in lib/api.sh; the allowlist and namespace rules here are the
# first half of that boundary.

set -euo pipefail

FULL_CI_B_ROOT=${FULL_CI_B_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}

full_ci_log() {
    printf 'full-ci-b: %s\n' "$*" >&2
}

full_ci_die() {
    printf 'full-ci-b: error: %s\n' "$*" >&2
    exit 1
}

full_ci_now_iso() {
    date -u '+%Y-%m-%dT%H:%M:%SZ'
}

# Integer milliseconds since the epoch. Bash 3.2 has no EPOCHREALTIME, so this
# intentionally resolves to one second. Scenario durations are reported at
# second granularity; the workflow-level timeout is the hard bound.
full_ci_now_ms() {
    printf '%s000\n' "$(date -u '+%s')"
}

# The allowlist is a checked-in TSV. Comments and blank lines are ignored. A
# repository is allowed only by an exact owner/name match; no prefixes, globs,
# URLs or case folding are accepted.
full_ci_allowlist_file() {
    printf '%s/config/sandboxes.tsv\n' "$FULL_CI_B_ROOT"
}

full_ci_allowlist_entries() {
    local file role repo visibility
    file=$(full_ci_allowlist_file)
    [ -f "$file" ] || full_ci_die "missing sandbox allowlist: $file"
    while IFS=$'\t' read -r role repo visibility _; do
        case "${role:-}" in
            '' | '#'*) continue ;;
        esac
        printf '%s\t%s\t%s\n' "$role" "$repo" "${visibility:-public}"
    done <"$file"
}

full_ci_allowlist_repo() {
    local wanted=$1 role repo visibility
    [ -n "$wanted" ] || return 1
    # Restrict the syntax before comparing so a URL or a path cannot slip past
    # an exact-match check that was only accidentally formatting the input.
    if ! [[ $wanted =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]]; then
        return 1
    fi
    while IFS=$'\t' read -r role repo visibility; do
        if [ "$repo" = "$wanted" ]; then
            printf '%s\n' "$role"
            return 0
        fi
    done < <(full_ci_allowlist_entries)
    return 1
}

full_ci_repo_for_role() {
    local wanted=$1 role repo visibility
    while IFS=$'\t' read -r role repo visibility; do
        if [ "$role" = "$wanted" ]; then
            printf '%s\n' "$repo"
            return 0
        fi
    done < <(full_ci_allowlist_entries)
    return 1
}

# A run namespace is the only thing this harness is allowed to create. Keep it
# to characters accepted by both git refs and GitHub's ref API, and bound the
# length so a four-component branch stays below GitHub's 255-byte ref limit.
# Git ref rules that matter here: no `..`, no `//`, no `@{`, no trailing `/`,
# no component starting with `.`, no `.lock` suffix, no control/space characters.
full_ci_sanitize_run_id() {
    local value=${1:-}
    value=$(printf '%s' "$value" | LC_ALL=C tr -c 'A-Za-z0-9._-' '-')
    value=$(printf '%s' "$value" | sed -e 's/^[-.]*//' -e 's/[-.]*$//')
    if [ -z "$value" ]; then
        value="local-$(date -u '+%Y%m%dT%H%M%SZ')-$$"
    fi
    printf '%s\n' "${value:0:48}"
}

full_ci_run_id() {
    full_ci_sanitize_run_id "${FULL_CI_B_RUN_ID:-local-$(date -u '+%Y%m%dT%H%M%SZ')-$$}"
}

# True when a branch name is a valid git ref and is inside this run's
# namespace. Used for every ref create/update/delete.
full_ci_is_namespaced_branch() {
    local branch=${1:-} prefix
    prefix="full-ci-b/$(full_ci_run_id)/"
    case "$branch" in
        "$prefix"?*) ;;
        *) return 1 ;;
    esac
    # Reject git-ref syntax the API would reject anyway, plus path tricks.
    if printf '%s' "$branch" | grep -qE '(^|/)\.|\.\.|//|@\{|\.lock$| |[[:cntrl:]]'; then
        return 1
    fi
    case "$branch" in
        *[!A-Za-z0-9._/-]* | */) return 1 ;;
    esac
    return 0
}

full_ci_namespace_prefix() {
    printf 'full-ci-b/%s/\n' "$(full_ci_run_id)"
}

full_ci_branch_for() {
    local scenario=$1 slug=$2
    printf 'full-ci-b/%s/%s/%s\n' "$(full_ci_run_id)" "$scenario" "$slug"
}

# Both writers and cleanup use this hold while a ref or PR mutation is unproven.
full_ci_cleanup_hold_path() {
    printf '%s/cleanup-hold/%s/%s.hold\n' "$FULL_CI_STATE_DIR" "$1" "$2"
}

# The candidate ref that MergeSpan owns. This is read-only evidence; the
# harness must never create, update or delete it.
full_ci_candidate_branch() {
    printf 'mergespan/queue/%s\n' "$1"
}

full_ci_valid_status() {
    case "$1" in
        passed | expected_refusal | failed | not_configured | skipped | cancelled | timed_out | prepared) return 0 ;;
        *) return 1 ;;
    esac
}

full_ci_require_command() {
    command -v "$1" >/dev/null 2>&1 || full_ci_die "required command not found: $1"
}

# Echo a value only if it is a JSON object; otherwise echo {}. Evidence
# builders must not fail because a failed helper produced no stdout.
full_ci_json_object_or_empty() {
    local value=${1:-}
    if [ -n "$value" ] && printf '%s' "$value" | jq -e 'type == "object"' >/dev/null 2>&1; then
        printf '%s\n' "$value"
    else
        printf '{}\n'
    fi
}

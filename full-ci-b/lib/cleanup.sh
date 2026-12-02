#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Scoped cleanup. Only objects recorded in this run's state are removed, and
# only after re-reading them and proving their identity: the PR is in the same
# repository, still has the recorded head branch/base main/SHA and this run's
# body marker; the branch still points at a commit this run recorded. A merged
# PR is left alone. Anything that cannot be proven is reported, never deleted.
# There is no force-reset or force-update fallback.

set -euo pipefail

# full_ci_recorded_values FILE REPO KEY KEY_COLUMN VALUE_COLUMN
# Prints every distinct value recorded for one object, one per line.
full_ci_recorded_values() {
    local file=$1 repo=$2 key=$3 key_column=$4 value_column=$5
    awk -F'\t' -v repo="$repo" -v key="$key" -v keyc="$key_column" -v valuec="$value_column" \
        '$1 == repo && $keyc == key { print $valuec }' "$file" 2>/dev/null | sort -u
}

# Sets FULL_CI_CLEANUP_RC to 1 when any recorded object could not be verified.
full_ci_cleanup_prs() {
    local file="$FULL_CI_STATE_DIR/created-prs.tsv"
    local all_file="$FULL_CI_STATE_DIR/created-prs.all.tsv"
    local failures=0 repo number branch head_sha pr verdict allowed rc hold

    FULL_CI_CLEANUP_RC=0
    [ -s "$file" ] || return 0
    cp "$file" "$file.pending"
    : >"$file"
    while IFS=$'\t' read -r repo number branch head_sha; do
        [ -n "${number:-}" ] || continue
        if ! full_ci_allowlist_repo "$repo" >/dev/null; then
            printf 'cleanup: refusing unknown repository %s\n' "$repo" >&2
            failures=$((failures + 1))
            continue
        fi
        hold=$(full_ci_cleanup_hold_path "$repo" "$branch")
        if [ -f "$hold" ]; then
            printf 'cleanup: leaving PR #%s in %s untouched after an unverified write; review manually\n' "$number" "$repo" >&2
            failures=$((failures + 1))
            continue
        fi
        rc=0
        pr=$(FULL_CI_REPO=$repo full_ci_get_pull "$number") || rc=$?
        if [ "$rc" -ne 0 ]; then
            printf 'cleanup: could not read PR #%s in %s; leaving it untouched\n' "$number" "$repo" >&2
            failures=$((failures + 1))
            continue
        fi
        # A push legitimately changes the head after the first record; any head
        # this run recorded is a valid identity.
        allowed=$(full_ci_recorded_values "$all_file" "$repo" "$branch" 3 4)
        allowed=$(printf '%s\n%s\n' "$allowed" "$head_sha")
        verdict=mismatch
        for candidate_head in $allowed; do
            if [ "$(full_ci_pr_identity_verdict "$pr" "$repo" "$(full_ci_run_id)" "$branch" "$candidate_head")" = ok ]; then
                verdict=ok
                break
            fi
        done
        if [ "$verdict" != ok ]; then
            printf 'cleanup: refusing PR #%s in %s: identity no longer matches this run (%s)\n' \
                "$number" "$repo" "$(full_ci_pr_identity_verdict "$pr" "$repo" "$(full_ci_run_id)" "$branch" "$head_sha")" >&2
            failures=$((failures + 1))
            continue
        fi
        if printf '%s' "$pr" | jq -e '.merged != true and .state == "open"' >/dev/null; then
            rc=0
            FULL_CI_REPO=$repo full_ci_close_pull "$number" || rc=$?
            if [ "$rc" -ne 0 ]; then
                printf 'cleanup: could not close PR #%s\n' "$number" >&2
                failures=$((failures + 1))
                continue
            fi
            printf 'cleanup: closed PR #%s in %s\n' "$number" "$repo"
        fi
    done <"$file.pending"
    rm -f "$file.pending"
    if [ "$failures" -gt 0 ]; then
        printf 'cleanup: %s pull request(s) were not touched; review them manually\n' "$failures" >&2
        FULL_CI_CLEANUP_RC=1
    fi
    return 0
}

full_ci_cleanup_refs() {
    local file="$FULL_CI_STATE_DIR/created-refs.tsv"
    local failures=0 repo branch sha prefix rc ref_json verdict allowed hold
    local seen=""

    [ -s "$file" ] || return 0
    prefix="full-ci-b/$(full_ci_run_id)/"
    cp "$file" "$file.pending"
    : >"$file"
    while IFS=$'\t' read -r repo branch sha; do
        [ -n "${branch:-}" ] || continue
        case "$seen" in
            *"|$repo/$branch|"*) continue ;;
        esac
        seen="$seen|$repo/$branch|"
        if ! full_ci_allowlist_repo "$repo" >/dev/null; then
            printf 'cleanup: refusing unknown repository %s\n' "$repo" >&2
            failures=$((failures + 1))
            continue
        fi
        if [ "${branch#"$prefix"}" = "$branch" ]; then
            printf 'cleanup: refusing non-namespaced ref %s\n' "$branch" >&2
            failures=$((failures + 1))
            continue
        fi
        hold=$(full_ci_cleanup_hold_path "$repo" "$branch")
        if [ -f "$hold" ]; then
            printf 'cleanup: leaving %s in %s untouched after an unverified write; review manually\n' "$branch" "$repo" >&2
            failures=$((failures + 1))
            continue
        fi
        rc=0
        ref_json=$(FULL_CI_REPO=$repo full_ci_get_ref_maybe "$branch" 2>/dev/null) || rc=$?
        case "$rc" in
            0) ;;
            3)
                # Confirmed 404: already deleted, nothing to do.
                printf 'cleanup: branch %s already gone\n' "$branch"
                continue
                ;;
            *)
                printf 'cleanup: could not prove branch %s absent (rc=%s); leaving it untouched\n' "$branch" "$rc" >&2
                failures=$((failures + 1))
                continue
                ;;
        esac
        allowed=$(full_ci_recorded_values "$file.pending" "$repo" "$branch" 2 3)
        allowed=$(printf '%s\n%s\n' "$allowed" "$sha")
        verdict=mismatch
        for candidate_sha in $allowed; do
            if [ "$(full_ci_ref_identity_verdict "$ref_json" "$branch" "$candidate_sha")" = ok ]; then
                verdict=ok
                break
            fi
        done
        if [ "$verdict" != ok ]; then
            printf 'cleanup: refusing branch %s in %s: it no longer points at a SHA this run recorded\n' "$branch" "$repo" >&2
            failures=$((failures + 1))
            continue
        fi
        rc=0
        FULL_CI_REPO=$repo full_ci_delete_ref "$branch" >/dev/null 2>&1 || rc=$?
        if [ "$rc" -ne 0 ]; then
            printf 'cleanup: branch %s could not be deleted (rc=%s)\n' "$branch" "$rc" >&2
            failures=$((failures + 1))
        fi
    done <"$file.pending"
    rm -f "$file.pending"
    if [ "$failures" -gt 0 ]; then
        printf 'cleanup: %s branch(es) were not touched; no destructive fallback was attempted\n' "$failures" >&2
        FULL_CI_CLEANUP_RC=1
    fi
    return 0
}

full_ci_cleanup_run() {
    FULL_CI_CLEANUP_RC=0
    full_ci_cleanup_prs
    full_ci_cleanup_refs
    return "$FULL_CI_CLEANUP_RC"
}

# A dry-run cleanup used by offline tests: it only prints what would happen and
# never calls GitHub. The test provides full_ci_* stubs when needed.
full_ci_cleanup_dry_run() {
    local file repo number branch prefix
    prefix="full-ci-b/$(full_ci_run_id)/"
    for file in "$FULL_CI_STATE_DIR/created-prs.tsv" "$FULL_CI_STATE_DIR/created-refs.tsv"; do
        [ -s "$file" ] || continue
        printf 'would clean %s\n' "$file"
    done
    if [ -s "$FULL_CI_STATE_DIR/created-prs.tsv" ]; then
        while IFS=$'\t' read -r repo number branch _sha; do
            printf 'would close %s#%s (%s)\n' "$repo" "$number" "$branch"
        done <"$FULL_CI_STATE_DIR/created-prs.tsv"
    fi
    if [ -s "$FULL_CI_STATE_DIR/created-refs.tsv" ]; then
        while IFS=$'\t' read -r repo branch _sha; do
            if [ "${branch#"$prefix"}" = "$branch" ]; then
                printf 'would refuse non-namespaced ref %s\n' "$branch"
            else
                printf 'would delete %s:%s\n' "$repo" "$branch"
            fi
        done <"$FULL_CI_STATE_DIR/created-refs.tsv"
    fi
}

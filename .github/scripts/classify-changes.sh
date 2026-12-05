#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Classify a pull request or queue-candidate change set for CI routing.
#
# Usage:
#   classify-changes.sh --files <path|->
#   classify-changes.sh --git --base <base-commit> --head <merge-commit>
#
# `--git` expects the synthetic two-parent merge commit GitHub checks out for a
# pull_request: its first parent must be the supplied base commit. Anything
# else fails closed to `full`.
#
# Options:
#   --candidate-ref <full-ref>  Actual event ref. Only the exact MergeSpan
#                               candidate shapes refs/heads/mergespan/queue/<n>
#                               and refs/heads/mergespan/queue/<n>-r<nonce>
#                               are treated as queue candidates; any malformed
#                               ref with that prefix fails the classification
#                               closed to `full`.
#
# Output: exactly one of `docs`, `web`, or `full` on stdout.
#
# Rules:
#   docs  every path is under the explicit docs/ allowlist.
#   web   every path is under web/ (the dashboard assets the runtimes embed).
#   full  anything else, a mixed set, an empty set, or any uncertainty.
#         In particular tests/web/ is source and raises the scope to full even
#         though the `web` build mode still runs the dashboard unit tests.
#
# This is deliberately conservative. A skipped build must never hide a source,
# workflow, manifest, embedded-Markdown or packaging change. In particular,
# README.md and Markdown that is embedded with include_str!/include_bytes! (for
# example web/README.md, which the native runtime and Worker package embed) are
# not documentation-only changes.

set -euo pipefail

repo_dir=${REPO_DIR:-.}
mode=
files_path=
base_ref=
head_ref=
candidate_ref=

usage() {
    cat <<'EOF'
usage: classify-changes.sh --files <path|->
       classify-changes.sh --git --base <base-commit> --head <merge-commit>
              [--candidate-ref <full-ref>]
EOF
}

warn() {
    printf 'classify-changes: %s\n' "$*" >&2
}

is_candidate_ref() {
    [[ $1 =~ ^refs/heads/mergespan/queue/[1-9][0-9]*(-r[1-9][0-9]*)?$ ]]
}

looks_like_candidate_ref() {
    [[ $1 == refs/heads/mergespan/queue/* ]]
}

# Reject paths that are absolute, dot-prefixed, contain traversal, use
# non-forward slashes, or are otherwise not the clean repository-relative form
# emitted by `git diff --name-only`. A rejected path makes the scope `full`.
valid_path() {
    local path=$1
    [[ -n $path ]] || return 1
    [[ $path != /* ]] || return 1
    [[ $path != ./* && $path != ../* ]] || return 1
    [[ $path != ./ && $path != ../ && $path != . && $path != .. ]] || return 1
    [[ $path != */./* && $path != */../* && $path != */. && $path != */.. ]] || return 1
    [[ $path != *//* && $path != */ ]] || return 1
    [[ $path != *\\* ]] || return 1
    [[ $path != *$'\r'* && $path != *$'\n'* ]] || return 1
    return 0
}

classify_stream() {
    local path seen_docs=0 seen_web=0 unknown=0 count=0
    while IFS= read -r path || [[ -n $path ]]; do
        [[ -n $path ]] || continue
        count=$((count + 1))
        if ! valid_path "$path"; then
            unknown=1
        elif [[ $path == docs/* ]]; then
            seen_docs=1
        elif [[ $path == web/* ]]; then
            seen_web=1
        else
            unknown=1
        fi
    done

    if [[ $count -eq 0 || $unknown -eq 1 ]]; then
        printf 'full\n'
    elif [[ $seen_docs -eq 1 && $seen_web -eq 0 ]]; then
        printf 'docs\n'
    elif [[ $seen_web -eq 1 && $seen_docs -eq 0 ]]; then
        printf 'web\n'
    else
        printf 'full\n'
    fi
}

classify_git_diff() {
    local status path seen_docs=0 seen_web=0 unknown=0 count=0
    while IFS= read -r -d '' status; do
        if ! IFS= read -r -d '' path; then
            unknown=1
            break
        fi
        count=$((count + 1))
        case "$status" in
            D)
                # A deleted docs file must not make a docs-only skip unsafe;
                # a deleted frontend file still needs the frontend path. A
                # deletion elsewhere is a full build.
                if ! valid_path "$path"; then
                    unknown=1
                else
                    case "$path" in
                        docs/*) ;;
                        web/*) seen_web=1 ;;
                        *) unknown=1 ;;
                    esac
                fi
                ;;
            A | M | T | U | X | B)
                if ! valid_path "$path"; then
                    unknown=1
                elif [[ $path == docs/* ]]; then
                    seen_docs=1
                elif [[ $path == web/* ]]; then
                    seen_web=1
                else
                    unknown=1
                fi
                ;;
            *)
                unknown=1
                ;;
        esac
    done

    if [[ $count -eq 0 || $unknown -eq 1 ]]; then
        printf 'full\n'
    elif [[ $seen_docs -eq 1 && $seen_web -eq 1 ]]; then
        printf 'full\n'
    elif [[ $seen_web -eq 1 ]]; then
        printf 'web\n'
    elif [[ $seen_docs -eq 1 ]]; then
        printf 'docs\n'
    else
        printf 'full\n'
    fi
}

resolve_commit() {
    local ref=$1 sha
    sha=$(git -C "$repo_dir" rev-parse --verify --quiet --end-of-options \
        "${ref}^{commit}" 2>/dev/null) || return 1
    [[ $sha =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] || return 1
    printf '%s\n' "$sha"
}

classify_git() {
    local base_sha head_sha parents parent1 scope

    if [[ -n $candidate_ref ]] && looks_like_candidate_ref "$candidate_ref" &&
        ! is_candidate_ref "$candidate_ref"; then
        warn "candidate ref does not match refs/heads/mergespan/queue/<number>[-r<nonce>]: $candidate_ref"
        printf 'full\n'
        return 0
    fi

    if [[ -z $base_ref || -z $head_ref ]]; then
        warn "both --base and --head are required"
        printf 'full\n'
        return 0
    fi

    if ! base_sha=$(resolve_commit "$base_ref"); then
        warn "cannot resolve base commit: $base_ref"
        printf 'full\n'
        return 0
    fi
    if ! head_sha=$(resolve_commit "$head_ref"); then
        warn "cannot resolve head commit: $head_ref"
        printf 'full\n'
        return 0
    fi

    # GitHub checks out a synthetic two-parent merge commit for pull_request
    # runs. Its first parent is the base and the diff against that parent is
    # exactly what the PR contributes. Refuse anything that is not that shape:
    # a plain commit, an octopus merge, or a merge whose first parent is not
    # the supplied base is uncertain and must run full.
    if ! parents=$(git -C "$repo_dir" rev-list --parents -n 1 "$head_sha" 2>/dev/null); then
        warn "cannot read parents of $head_sha"
        printf 'full\n'
        return 0
    fi
    read -r -a parent_list <<<"$parents" || true
    if [[ ${#parent_list[@]} -ne 3 ]]; then
        warn "head $head_sha is not a two-parent merge commit"
        printf 'full\n'
        return 0
    fi
    parent1=${parent_list[1]}
    if [[ $parent1 != "$base_sha" ]]; then
        warn "head $head_sha does not have base $base_sha as its first parent"
        printf 'full\n'
        return 0
    fi

    # --no-renames makes a rename an explicit delete plus add. The add path
    # decides the scope; a deleted docs path is ignored above, while a deleted
    # web path still counts as frontend.
    if ! scope=$(git -C "$repo_dir" diff --name-status -z --no-renames \
        "$parent1" "$head_sha" 2>/dev/null | classify_git_diff); then
        warn "cannot list changed files between $parent1 and $head_sha"
        printf 'full\n'
        return 0
    fi

    if [[ -n $candidate_ref ]] && is_candidate_ref "$candidate_ref" && [[ $scope != docs ]]; then
        scope=full
    fi
    printf '%s\n' "$scope"
}

classify_files() {
    local scope candidate_invalid=0
    if [[ -n $candidate_ref ]] && looks_like_candidate_ref "$candidate_ref" &&
        ! is_candidate_ref "$candidate_ref"; then
        warn "candidate ref does not match refs/heads/mergespan/queue/<number>[-r<nonce>]: $candidate_ref"
        candidate_invalid=1
    fi

    if [[ $files_path == - ]]; then
        scope=$(classify_stream)
    elif [[ -f $files_path && -r $files_path ]]; then
        scope=$(classify_stream <"$files_path")
    else
        warn "cannot read changed-files list: $files_path"
        printf 'full\n'
        return 0
    fi

    if [[ $candidate_invalid -eq 1 ]]; then
        scope=full
    elif [[ -n $candidate_ref ]] && is_candidate_ref "$candidate_ref" && [[ $scope != docs ]]; then
        scope=full
    fi
    printf '%s\n' "$scope"
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --files)
            [[ $# -ge 2 ]] || {
                usage >&2
                exit 2
            }
            files_path=$2
            shift 2
            ;;
        --git)
            mode=git
            shift
            ;;
        --base)
            [[ $# -ge 2 ]] || {
                usage >&2
                exit 2
            }
            base_ref=$2
            shift 2
            ;;
        --head)
            [[ $# -ge 2 ]] || {
                usage >&2
                exit 2
            }
            head_ref=$2
            shift 2
            ;;
        --candidate-ref)
            [[ $# -ge 2 ]] || {
                usage >&2
                exit 2
            }
            candidate_ref=$2
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
done

if [[ $mode == git ]]; then
    [[ -z $files_path ]] || {
        usage >&2
        exit 2
    }
    classify_git
else
    [[ -n $files_path ]] || {
        usage >&2
        exit 2
    }
    classify_files
fi

#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Validate a MergeSpan release tag against the actual workspace version and
# origin/main before any build or publication step uses it.
#
# Usage:
#   TAG=v0.1.0 REPO_DIR=. MAIN_REF=refs/remotes/origin/main \
#     .github/scripts/check-release-tag.sh
#
# Inputs (environment):
#   TAG              Tag to verify. Required for tag-push runs. When empty, the
#                    script computes the tag from the workspace version and
#                    reports tag_verified=false for a dry run.
#   REPO_DIR         Git checkout to inspect. Defaults to the current directory.
#   MAIN_REF         Full ref that the tag commit must be reachable from.
#                    Defaults to refs/remotes/origin/main.
#   EVENT_NAME       GitHub event name. "push" requires an explicit TAG.
#   EXPECTED_COMMIT  Optional full commit the tag must still peel to. The
#                    publish job uses this after the build delay.
#   GITHUB_OUTPUT    When set, validated values are appended for the workflow.
#
# Outputs: tag, version, commit, tag_verified.

set -euo pipefail

repo_dir=${REPO_DIR:-.}
main_ref=${MAIN_REF:-refs/remotes/origin/main}
event_name=${EVENT_NAME:-}
tag=${TAG:-}
expected_commit=${EXPECTED_COMMIT:-}
cargo_toml="$repo_dir/Cargo.toml"

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

emit() {
    printf '%s=%s\n' "$1" "$2"
    if [[ -n ${GITHUB_OUTPUT:-} ]]; then
        printf '%s=%s\n' "$1" "$2" >>"$GITHUB_OUTPUT"
    fi
}

[[ -f $cargo_toml ]] || die "workspace Cargo.toml not found at $cargo_toml"
git -C "$repo_dir" rev-parse --git-dir >/dev/null 2>&1 ||
    die "$repo_dir is not a Git checkout"

# Read the single source of truth without a TOML dependency. The workspace
# package table is the only table allowed to define the product version.
version=$(
    awk '
        /^\[workspace\.package\][[:space:]]*$/ { in_package = 1; next }
        /^\[/ { in_package = 0 }
        in_package && /^[[:space:]]*version[[:space:]]*=/ {
            line = $0
            sub(/^[^=]*=[[:space:]]*"/, "", line)
            sub(/".*$/, "", line)
            print line
            exit
        }
    ' "$cargo_toml"
)
[[ -n $version ]] || die "Cargo.toml has no [workspace.package] version"
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ ]] ||
    die "workspace version is not a tag-able SemVer: $version"

if [[ -n $tag ]]; then
    git check-ref-format "refs/tags/$tag" >/dev/null 2>&1 ||
        die "tag is not a valid Git ref: $tag"
    [[ $tag == "v$version" ]] ||
        die "tag $tag does not match workspace version $version (expected v$version)"

    # `^{commit}` peels both lightweight and annotated tags to the commit the
    # build will use. Never publish an unpeeled tag object.
    tag_commit=$(git -C "$repo_dir" rev-parse --verify --quiet "refs/tags/${tag}^{commit}") ||
        die "tag $tag is not present in $repo_dir; fetch tags before validating"
    [[ $tag_commit =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]] ||
        die "tag $tag did not resolve to a full commit: $tag_commit"

    if [[ -n $expected_commit && $tag_commit != "$expected_commit" ]]; then
        die "tag $tag now resolves to $tag_commit, not the built commit $expected_commit"
    fi

    main_commit=$(git -C "$repo_dir" rev-parse --verify --quiet "$main_ref^{commit}") ||
        die "main ref $main_ref is not present; fetch origin/main with full history"
    git -C "$repo_dir" merge-base --is-ancestor "$tag_commit" "$main_commit" ||
        die "tag $tag commit $tag_commit is not on $main_ref"

    emit tag "$tag"
    emit version "$version"
    emit commit "$tag_commit"
    emit tag_verified true
    exit 0
fi

[[ $event_name != "push" ]] ||
    die "tag-push runs must pass the pushed tag in TAG"

# Dry run: the tag does not have to exist yet, but the computed tag and the
# checkout commit are still validated so a dispatch exercises the same version gate.
commit=$(git -C "$repo_dir" rev-parse --verify HEAD) ||
    die "could not resolve HEAD"
[[ $commit =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]] ||
    die "HEAD is not a full commit: $commit"
emit tag "v$version"
emit version "$version"
emit commit "$commit"
emit tag_verified false

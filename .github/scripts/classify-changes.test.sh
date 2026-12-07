#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Tests for the CI change classifier. Most cases feed an explicit changed-file
# list; the Git cases use throwaway checkouts so the real repository is never
# modified. A classification failure must always degrade to `full`, never to a
# skipped build.
#
# Git mode mirrors what GitHub Actions checks out for a pull_request event: a
# synthetic merge commit whose first parent is the base and whose second parent
# is the PR head. The classifier diffs HEAD^1..HEAD rather than computing a
# merge base, so base-side renames or deletions expand the scope instead of
# being hidden by three-dot drift.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
classifier="$script_dir/classify-changes.sh"
tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mergespan-classify.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

expect_list() {
    local name=$1 expected=$2 candidate=$3
    shift 3
    local got input
    input=$(printf '%s\n' "$@")
    if [[ -n $candidate ]]; then
        got=$("$classifier" --files - --candidate-ref "$candidate" <<<"$input") ||
            fail "$name: classifier exited non-zero"
    else
        got=$("$classifier" --files - <<<"$input") ||
            fail "$name: classifier exited non-zero"
    fi
    [[ $got == "$expected" ]] ||
        fail "$name: expected $expected, got ${got:-<empty>}"
    pass "$name"
}

# Documentation is an explicit allowlist, not an extension match.
expect_list "docs file" docs "" docs/quick-start.md
expect_list "several docs files" docs "" docs/README.md docs/SUMMARY.md
expect_list "root README is not docs" full "" README.md
expect_list "embedded web Markdown is not docs" web "" web/README.md
expect_list "skill Markdown is not docs" full "" skills/mergespan-pr/SKILL.md
expect_list "deploy Markdown is not docs" full "" deploy/README.md
expect_list "docs mixed with README is full" full "" docs/README.md README.md

# Frontend asset changes run the frontend path.
expect_list "web JavaScript" web "" web/js/main.js
expect_list "web stylesheet and fixture" web "" web/app.css web/mock/state.json
expect_list "docs mixed with web is full" full "" docs/README.md web/js/main.js

# Dashboard test changes are source changes. The web build still runs the
# tests, but a test-only diff cannot prove the packaged assets are unaffected,
# so it must not take the asset-only path.
expect_list "frontend tests only are full" full "" tests/web/format.test.mjs
expect_list "frontend tests mixed with web are full" full "" \
    tests/web/format.test.mjs web/js/main.js

# Everything else runs the full build.
expect_list "empty list is full" full ""
# Regression: a full classification returned before reading the rest of a very
# large stream used to give the upstream writer SIGPIPE (exit 141 with
# pipefail). The classifier must drain the list and still report full.
stress="$tmp/stress-files"
printf '.github/workflows/ci.yml\n' >"$stress"
for i in $(seq 1 3000); do
    printf 'docs/stress-%04d.md\n' "$i" >>"$stress"
done
got=$(cat "$stress" | "$classifier" --files -) ||
    fail "large mixed list: classifier pipeline exited non-zero"
[[ $got == full ]] || fail "large mixed list: expected full, got $got"
pass "large mixed list through a pipe"

stress_docs="$tmp/stress-docs"
for i in $(seq 1 3000); do
    printf 'docs/stress-%04d.md\n' "$i" >>"$stress_docs"
done
got=$(cat "$stress_docs" | "$classifier" --files -) ||
    fail "large docs list: classifier pipeline exited non-zero"
[[ $got == docs ]] || fail "large docs list: expected docs, got $got"
pass "large docs list through a pipe"

expect_list "Rust source is full" full "" crates/core/src/lib.rs
expect_list "workflow is full" full "" .github/workflows/ci.yml
expect_list "workspace manifest is full" full "" Cargo.toml
expect_list "unknown path is full" full "" new-top-level-file
expect_list "path traversal is full" full "" docs/../crates/core/src/lib.rs
expect_list "absolute path is full" full "" /docs/quick-start.md
expect_list "dot-prefixed path is full" full "" ./docs/quick-start.md

# Candidate branches run full for every non-docs change.
expect_list "candidate docs stays docs" docs refs/heads/mergespan/queue/7 docs/quick-start.md
expect_list "candidate web is full" full refs/heads/mergespan/queue/7 web/js/main.js
expect_list "candidate source is full" full refs/heads/mergespan/queue/7 crates/core/src/lib.rs
expect_list "candidate zero is not a valid ref" full refs/heads/mergespan/queue/0 docs/quick-start.md
expect_list "candidate suffix is not a valid ref" full refs/heads/mergespan/queue/7/extra docs/quick-start.md
expect_list "recovery sibling docs stays docs" docs refs/heads/mergespan/queue/7-r4 docs/quick-start.md
expect_list "recovery sibling web is full" full refs/heads/mergespan/queue/7-r4 web/js/main.js
expect_list "recovery sibling source is full" full refs/heads/mergespan/queue/7-r4 crates/core/src/lib.rs
expect_list "recovery sibling zero nonce is invalid" full refs/heads/mergespan/queue/7-r0 docs/quick-start.md
expect_list "recovery sibling empty nonce is invalid" full refs/heads/mergespan/queue/7-r docs/quick-start.md
expect_list "recovery sibling mixed suffix is invalid" full refs/heads/mergespan/queue/7-r4x docs/quick-start.md
expect_list "non-candidate ref uses normal rules" docs refs/heads/main docs/quick-start.md

# An explicit --files path is supported for workflow use.
printf 'docs/quick-start.md\n' >"$tmp/changed-docs"
got=$("$classifier" --files "$tmp/changed-docs")
[[ $got == docs ]] || fail "--files docs: expected docs, got $got"
pass "--files path"

got=$("$classifier" --files "$tmp/missing")
[[ $got == full ]] || fail "missing --files path: expected full, got $got"
pass "missing --files path is full"

new_repo() {
    local dir=$1
    mkdir -p "$dir"
    git -C "$dir" init -q
    git -C "$dir" symbolic-ref HEAD refs/heads/main
    git -C "$dir" config user.name "MergeSpan classify test"
    git -C "$dir" config user.email "classify-test@example.invalid"
    git -C "$dir" config commit.gpgsign false
    git -C "$dir" config tag.gpgSign false
    git -C "$dir" config core.hooksPath /dev/null
    printf '# fixture\n' >"$dir/README.md"
    git -C "$dir" add README.md
    git -C "$dir" commit -q -m "test(classify): initial"
}

commit_paths() {
    local dir=$1 message=$2
    shift 2
    git -C "$dir" add -- "$@"
    git -C "$dir" commit -q -m "$message"
}

# Build a merge commit that mirrors what GitHub checks out for a PR: two
# parents (base, head), no working-tree side effects. The resulting SHA is
# what the classifier receives as --head; --base is the first parent.
make_merge_commit() {
    local dir=$1 base_sha=$2 head_sha=$3 message=$4
    local tree_sha merge_sha
    # The merge commit's tree matches the head side so the diff against the
    # base parent reflects exactly what the PR contributes. Real PR merges
    # may include conflict resolutions; the classifier only needs the parent
    # shape and the resulting file list.
    tree_sha=$(git -C "$dir" rev-parse --verify "${head_sha}^{tree}")
    merge_sha=$(git -C "$dir" commit-tree "$tree_sha" \
        -p "$base_sha" -p "$head_sha" -m "$message")
    printf '%s\n' "$merge_sha"
}

repo="$tmp/repo"
new_repo "$repo"
base=$(git -C "$repo" rev-parse HEAD)

git -C "$repo" switch -q -c docs
mkdir -p "$repo/docs"
printf '# docs\n' >"$repo/docs/quick-start.md"
commit_paths "$repo" "test(classify): docs" docs/quick-start.md
docs_head=$(git -C "$repo" rev-parse HEAD)
docs_merge=$(make_merge_commit "$repo" "$base" "$docs_head" "test(classify): merge docs")

git -C "$repo" switch -q main
git -C "$repo" switch -q -c web
mkdir -p "$repo/web/js"
printf 'export {};\n' >"$repo/web/js/main.js"
commit_paths "$repo" "test(classify): web" web/js/main.js
web_head=$(git -C "$repo" rev-parse HEAD)
web_merge=$(make_merge_commit "$repo" "$base" "$web_head" "test(classify): merge web")

git -C "$repo" switch -q main
git -C "$repo" switch -q -c mixed
mkdir -p "$repo/docs" "$repo/web"
printf '# docs\n' >"$repo/docs/guide.md"
printf 'body {}\n' >"$repo/web/app.css"
commit_paths "$repo" "test(classify): mixed" docs/guide.md web/app.css
mixed_head=$(git -C "$repo" rev-parse HEAD)
mixed_merge=$(make_merge_commit "$repo" "$base" "$mixed_head" "test(classify): merge mixed")

git -C "$repo" switch -q main
mkdir -p "$repo/crates/core/src"
printf 'pub fn fixture() {}\n' >"$repo/crates/core/src/lib.rs"
commit_paths "$repo" "test(classify): source" crates/core/src/lib.rs
advanced_main=$(git -C "$repo" rev-parse HEAD)

# Base rename: docs/quick-start.md becomes web/quick-start.md on the PR side.
# The merge commit's tree has the file under web/; the diff against the base
# parent shows both the deletion from docs/ and the addition under web/, so
# the classifier must see both prefixes and return `web` (not `docs`).
git -C "$repo" switch -q main
git -C "$repo" switch -q -c rename-docs-to-web
mkdir -p "$repo/docs"
printf '# renamed\n' >"$repo/docs/quick-start.md"
commit_paths "$repo" "test(classify): seed docs" docs/quick-start.md
rename_base=$(git -C "$repo" rev-parse HEAD)
git -C "$repo" rm -q docs/quick-start.md
mkdir -p "$repo/web"
printf '# renamed\n' >"$repo/web/quick-start.md"
commit_paths "$repo" "test(classify): rename docs -> web" web/quick-start.md
rename_head=$(git -C "$repo" rev-parse HEAD)
rename_merge=$(make_merge_commit "$repo" "$rename_base" "$rename_head" "test(classify): merge rename")

# A source file moved under docs/ must remain full: the destination is docs,
# but the deleted source path must not be hidden by the docs allowlist.
git -C "$repo" switch -q main
git -C "$repo" switch -q -c source-to-docs
git -C "$repo" rm -q crates/core/src/lib.rs
mkdir -p "$repo/docs"
printf '# moved source\n' >"$repo/docs/moved-source.md"
commit_paths "$repo" "test(classify): source -> docs" docs/moved-source.md
source_to_docs_head=$(git -C "$repo" rev-parse HEAD)
source_to_docs_merge=$(make_merge_commit "$repo" "$advanced_main" "$source_to_docs_head" \
    "test(classify): merge source -> docs")

git -C "$repo" switch -q main
git -C "$repo" switch -q -c frontend-tests
mkdir -p "$repo/tests/web"
printf 'export {};\n' >"$repo/tests/web/fixture.test.mjs"
commit_paths "$repo" "test(classify): frontend tests" tests/web/fixture.test.mjs
frontend_tests_head=$(git -C "$repo" rev-parse HEAD)
frontend_tests_merge=$(make_merge_commit "$repo" "$base" "$frontend_tests_head" \
    "test(classify): merge frontend tests")

git -C "$repo" switch -q -c delete-frontend-tests
git -C "$repo" rm -q tests/web/fixture.test.mjs
commit_paths "$repo" "test(classify): delete frontend tests"
delete_frontend_tests_head=$(git -C "$repo" rev-parse HEAD)
delete_frontend_tests_merge=$(make_merge_commit "$repo" "$frontend_tests_head" \
    "$delete_frontend_tests_head" "test(classify): merge test deletion")

expect_git() {
    local name=$1 expected=$2 base_ref=$3 head_ref=$4 candidate_ref=${5:-}
    local got
    if [[ -n $candidate_ref ]]; then
        got=$(REPO_DIR="$repo" "$classifier" --git \
            --base "$base_ref" --head "$head_ref" --candidate-ref "$candidate_ref") ||
            fail "$name: classifier exited non-zero"
    else
        got=$(REPO_DIR="$repo" "$classifier" --git \
            --base "$base_ref" --head "$head_ref") ||
            fail "$name: classifier exited non-zero"
    fi
    [[ $got == "$expected" ]] ||
        fail "$name: expected $expected, got ${got:-<empty>}"
    pass "$name"
}

expect_git "git docs merge" docs "$base" "$docs_merge"
expect_git "git web merge" web "$base" "$web_merge"
expect_git "git mixed merge" full "$base" "$mixed_merge"
# Base moved after the docs branch was created. The merge commit's first
# parent is still the original base, so the diff sees only the docs file
# even though main now contains crates/. Three-dot merge-base would have
# pulled the new crates file into the diff and forced `full`; parent-based
# comparison avoids that drift.
expect_git "git merge against moved base" docs "$base" "$docs_merge"
# Renaming a file from docs/ to web/ on the PR side must classify as `web`,
# not `docs`: the diff against the base parent includes both the deletion
# under docs/ and the addition under web/, and the classifier treats any
# web/ path as the web scope.
expect_git "git base rename docs->web yields web" web "$rename_base" "$rename_merge"
expect_git "git source->docs rename is full" full "$advanced_main" "$source_to_docs_merge"
expect_git "git frontend-test-only merge is full" full "$base" "$frontend_tests_merge"
expect_git "git frontend-test deletion is full" full "$frontend_tests_head" "$delete_frontend_tests_merge"
expect_git "git candidate docs merge" docs "$base" "$docs_merge" refs/heads/mergespan/queue/7
expect_git "git candidate web merge is full" full "$base" "$web_merge" refs/heads/mergespan/queue/7
expect_git "git recovery sibling docs merge" docs "$base" "$docs_merge" refs/heads/mergespan/queue/7-r4
expect_git "git recovery sibling web merge is full" full "$base" "$web_merge" refs/heads/mergespan/queue/7-r4
expect_git "git invalid base is full" full deadbeef "$docs_merge"
expect_git "git invalid head is full" full "$base" deadbeef

# Non-merge commits must fail closed: the classifier expects the exact
# two-parent shape GitHub produces for pull_request checkouts.
expect_git "git non-merge head is full" full "$base" "$docs_head"

# A merge whose parents do not match the caller-supplied base/head pair is
# uncertain (stale checkout, moved tag, hostile payload) and must be `full`.
wrong_parent_merge=$(make_merge_commit "$repo" "$advanced_main" "$docs_head" "test(classify): wrong parents")
expect_git "git mismatched base parent is full" full "$base" "$wrong_parent_merge"

got=$(REPO_DIR="$tmp/not-a-repository" "$classifier" --git \
    --base "$base" --head "$docs_merge") ||
    fail "git missing repository: classifier exited non-zero"
[[ $got == full ]] || fail "git missing repository: expected full, got $got"
pass "git missing repository is full"

printf 'all classify-changes tests passed\n'

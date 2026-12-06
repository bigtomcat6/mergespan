#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise check-ci-cache-policy.rb against temporary repositories.
#
# The policy is a repository-wide guard, so these fixtures cover workflows and
# composite actions in both extensions, action files outside .github, YAML
# aliases, exact `on` key handling, case-insensitive cache action refs, and
# malformed/empty/missing warmers. No workflow is executed here.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
checker="$script_dir/check-ci-cache-policy.rb"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-ci-cache-policy.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
case_dir="$tmp/repo"
output="$tmp/output"

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

write_valid_repo() {
    rm -rf "$case_dir"
    mkdir -p "$case_dir/.github/workflows" \
        "$case_dir/.github/actions/ci-build" \
        "$case_dir/.github/actions/other"
    git -C "$case_dir" init -q
    cat >"$case_dir/.github/workflows/ci.yml" <<'YAML'
name: ci
on:
  push:
    branches:
      - "mergespan/queue/**"
  pull_request:
    branches:
      - main
permissions:
  contents: read
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830
      - uses: ./.github/actions/ci-build
        with:
          mode: full
YAML
    cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
name: ci-cache
on: {push: {branches: [main]}}
permissions:
  contents: read
jobs:
  warm:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
    cat >"$case_dir/.github/workflows/release.yml" <<'YAML'
name: release
on:
  push:
    tags:
      - 'v*'
jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830
      - uses: ./.github/actions/ci-build
YAML
    cat >"$case_dir/.github/workflows/scheduled.yaml" <<'YAML'
name: scheduled
on:
  schedule:
    - cron: '30 2 * * *'
jobs: {}
YAML
    cat >"$case_dir/.github/actions/ci-build/action.yml" <<'YAML'
name: shared build
runs:
  using: composite
  steps:
    - uses: actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830
      with:
        path: target
        key: test
    - run: echo ok
      shell: bash
YAML
    cat >"$case_dir/.github/actions/other/action.yaml" <<'YAML'
name: other action
runs:
  using: composite
  steps:
    - run: echo other
      shell: bash
YAML
}

expect_pass() {
    local label=$1
    if ! "$checker" "$case_dir" >"$output" 2>&1; then
        cat "$output" >&2
        fail "$label should pass"
    fi
    pass "$label"
}

expect_fail() {
    local label=$1 pattern=$2
    if "$checker" "$case_dir" >"$output" 2>&1; then
        fail "$label should fail"
    fi
    grep -Fq -- "$pattern" "$output" ||
        { cat "$output" >&2; fail "$label did not mention: $pattern"; }
    pass "$label"
}

# A complete, valid repository must pass. This also exercises the unquoted
# `on` YAML 1.1 boolean key, flow mappings, both workflow extensions and a
# composite action in .yaml form.
write_valid_repo
expect_pass "valid repository with flow-style warmer"

# Quoted and block-style triggers are the same YAML semantics.
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
name: ci-cache
"on":
  push:
    branches: [main]
YAML
expect_pass "quoted on key with block-style warmer"

# Valid YAML aliases must be accepted, including aliases used by steps/env.
cat >"$case_dir/.github/workflows/ci.yml" <<'YAML'
name: ci
on: &on
  pull_request:
    branches: [main]
env: &env
  POLICY: enabled
jobs:
  ci:
    runs-on: ubuntu-24.04
    env: *env
    steps:
      - &step
        uses: actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830
      - *step
YAML
expect_pass "valid YAML aliases in workflow steps and env"

# Aliases may also supply the trigger mapping itself.
cat >"$case_dir/.github/workflows/ci.yml" <<'YAML'
name: ci
triggers: &triggers
  push:
    branches: [main]
on: *triggers
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok
YAML
expect_pass "valid YAML alias for the on mapping"

# Safe restore is not restricted anywhere, including an arbitrary composite
# and the release workflow.
cat >"$case_dir/.github/actions/other/action.yaml" <<'YAML'
name: reader
runs:
  using: composite
  steps:
    - uses: Actions/Cache/Restore@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
cat >"$case_dir/.github/workflows/release.yml" <<'YAML'
name: release
on: push
jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_pass "safe cache restores are allowed"

# Only structural step uses fields are action calls. A data key named `uses`
# inside env or with must not be mistaken for an action.
write_valid_repo
cat >"$case_dir/.github/workflows/ci.yml" <<'YAML'
name: ci
on: push
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - name: data
        run: echo ok
        env:
          uses: actions/cache@0057852bfaa89a56745cba8c7296529d2fc39830
        with:
          uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
cat >"$case_dir/.github/actions/other/action.yaml" <<'YAML'
name: data action
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
      env:
        uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_pass "nested uses data is not a structural action call"

# Forbidden event routes must be rejected in every workflow, including .yaml.
cat >"$case_dir/.github/workflows/alternate.yaml" <<'YAML'
on: {pull_request_target: {branches: [main]}}
jobs: {}
YAML
expect_fail "pull_request_target in a .yaml workflow" "pull_request_target"

write_valid_repo
cat >"$case_dir/.github/workflows/alternate.yaml" <<'YAML'
on: [push, workflow_run]
jobs: {}
YAML
expect_fail "workflow_run in a trigger list" "workflow_run"

write_valid_repo
cat >"$case_dir/.github/workflows/alternate.yaml" <<'YAML'
"on":
  issue_comment:
    types: [created]
jobs: {}
YAML
expect_fail "issue_comment trigger" "issue_comment"

# An alias that resolves to a forbidden trigger must fail.
write_valid_repo
cat >"$case_dir/.github/workflows/alternate.yaml" <<'YAML'
triggers: &triggers
  pull_request_target: {}
on: *triggers
jobs: {}
YAML
expect_fail "aliased forbidden trigger" "pull_request_target"

# actions/cache full and save use are writers; only the warmer may use them.
write_valid_repo
cat >"$case_dir/.github/workflows/ci.yml" <<'YAML'
on: push
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/cache@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_fail "full actions/cache in ci.yml" "cache writer is only allowed"

write_valid_repo
cat >"$case_dir/.github/workflows/ci.yml" <<'YAML'
on: push
jobs:
  ci:
    runs-on: ubuntu-24.04
    steps:
      - uses: Actions/Cache@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_fail "case-insensitive full actions/cache" "cache writer is only allowed"

write_valid_repo
cat >"$case_dir/.github/actions/other/action.yml" <<'YAML'
name: writer
runs:
  using: composite
  steps:
    - uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_fail "actions/cache/save in a .github composite" "cache writer is only allowed"

write_valid_repo
cat >"$case_dir/.github/actions/other/action.yml" <<'YAML'
name: writer
runs:
  using: composite
  steps:
    - uses: ACTIONS/CACHE/SAVE@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_fail "case-insensitive actions/cache/save in a composite" "cache writer is only allowed"

# Action files outside .github are scanned too.
write_valid_repo
mkdir -p "$case_dir/ci"
cat >"$case_dir/ci/action.yml" <<'YAML'
name: repo-wide writer
runs:
  using: composite
  steps:
    - uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_fail "cache writer outside .github/actions" "ci/action.yml"

# Ignore local build output, but never skip metadata Git already tracks.
write_valid_repo
printf '/dist/\n' >"$case_dir/.gitignore"
mkdir -p "$case_dir/dist/shared"
cat >"$case_dir/dist/shared/action.yaml" <<'YAML'
name: tracked composite
runs:
  using: composite
  steps:
    - uses: actions/cache/save@0057852bfaa89a56745cba8c7296529d2fc39830
YAML
expect_pass "ignored untracked action in dist"
git -C "$case_dir" add -f -- dist/shared/action.yaml
expect_fail "tracked cache writer in dist" "dist/shared/action.yaml: cache writer is only allowed"

write_valid_repo
mkdir -p "$case_dir/.github/workflows/examples"
printf 'on: issue_comment\n' >"$case_dir/.github/workflows/examples/example.yml"
printf 'on: issue_comment\n' >"$case_dir/.github/workflows/example.txt"
expect_pass "nested and non-YAML files are not workflow metadata"

write_valid_repo
printf 'invalid index\n' >"$case_dir/.git/index"
expect_fail "Git discovery failure is fatal" "cannot list repository files"

# The warmer must exist and fail closed when malformed, empty, or keyless.
write_valid_repo
rm "$case_dir/.github/workflows/ci-cache.yml"
expect_fail "missing warmer workflow" "ci-cache.yml is required"

write_valid_repo
printf '/.github/workflows/ci-cache.yml\n' >"$case_dir/.gitignore"
expect_fail "ignored untracked warmer workflow" "ci-cache.yml is required"

write_valid_repo
printf 'on: [\n' >"$case_dir/.github/workflows/ci-cache.yml"
expect_fail "malformed warmer workflow" "invalid YAML"

write_valid_repo
printf '' >"$case_dir/.github/workflows/ci-cache.yml"
expect_fail "empty warmer workflow" "empty YAML document"

write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
true: {push: {branches: [main]}}
jobs: {}
YAML
expect_fail "warmer without an exact on key" "exact on trigger key"

# The warmer must route only a push to main.
write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
on: pull_request
jobs: {}
YAML
expect_fail "warmer on pull_request" "must have exactly one push trigger"

write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
on:
  push:
    branches: [dev]
jobs: {}
YAML
expect_fail "warmer on a non-main branch" "branches must be exactly [main]"

write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
on:
  push:
    tags: ['v*']
jobs: {}
YAML
expect_fail "warmer on tags" "push must configure only branches"

write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
on:
  push:
    branches: [main]
    paths: ['src/**']
jobs: {}
YAML
expect_fail "warmer with a paths filter" "push must configure only branches"

write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
on:
  push:
    branches-ignore: [dev]
jobs: {}
YAML
expect_fail "warmer with branches-ignore" "push must configure only branches"

write_valid_repo
cat >"$case_dir/.github/workflows/ci-cache.yml" <<'YAML'
on:
  push:
    branches: [main]
  schedule:
    - cron: '0 0 * * *'
jobs: {}
YAML
expect_fail "warmer with an extra trigger" "must have exactly one push trigger"

# Malformed YAML cannot be silently skipped.
write_valid_repo
printf 'on: [\n' >"$case_dir/.github/workflows/broken.yaml"
expect_fail "invalid YAML" "invalid YAML"

printf 'all check-ci-cache-policy tests passed\n'

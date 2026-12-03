#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise release-evidence.py with synthetic, temporary assets and API
# fixtures. This never creates a tag, calls GitHub or changes a real release.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
evidence="$script_dir/release-evidence.py"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-release-evidence.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

REPO=acme/demo
VERSION=0.1.0
SHA=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
OTHER_SHA=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
NOW=2026-12-02T12:00:00Z
RECENT=2026-12-02T11:00:00Z
OLD=2026-11-01T00:00:00Z
RC_TAG=v0.1.0-rc.1

make_dist() {
    local dir=$1
    rm -rf "$dir"
    mkdir -p "$dir"
    python3 - "$dir" "$VERSION" <<'PY'
import hashlib
import pathlib
import sys

root = pathlib.Path(sys.argv[1])
version = sys.argv[2]
artifacts = {
    "mergespan-linux-amd64": b"static-amd64\n",
    "mergespan-linux-arm64": b"static-arm64\n",
    f"mergespan-worker-{version}.tar.gz": b"worker-package\n",
}
for name, value in artifacts.items():
    (root / name).write_bytes(value)
    digest = hashlib.sha256(value).hexdigest()
    (root / f"{name}.sha256").write_text(f"{digest}  {name}\n", encoding="utf-8")
PY
}

make_digest() {
    local manifest=$1 digest=$2
    python3 - "$manifest" "$digest" <<'PY'
import hashlib
import pathlib
import sys

manifest = pathlib.Path(sys.argv[1])
digest = hashlib.sha256(manifest.read_bytes()).hexdigest()
pathlib.Path(sys.argv[2]).write_text(f"{digest}  {manifest.name}\n", encoding="utf-8")
PY
}

write_run() {
    local out=$1 id=$2 event=$3 branch=$4 sha=$5 updated=$6
    local path=${7:-.github/workflows/release.yml}
    local head_repo=${8:-$REPO}
    local conclusion=${9:-success}
    local attempt=${10:-1}
    cat >"$out" <<EOF
{
  "id": $id,
  "run_attempt": $attempt,
  "path": "$path",
  "event": "$event",
  "status": "completed",
  "conclusion": "$conclusion",
  "head_branch": "$branch",
  "head_sha": "$sha",
  "created_at": "$updated",
  "updated_at": "$updated",
  "html_url": "https://github.com/$REPO/actions/runs/$id",
  "repository": { "full_name": "$REPO" },
  "head_repository": { "full_name": "$head_repo" }
}
EOF
}

write_runs() {
    local out=$1
    shift
    # gh api --paginate --slurp shape: one page per line.
    printf '[[' >"$out"
    local first=1 entry
    for entry in "$@"; do
        if [[ $first == 1 ]]; then first=0; else printf ',' >>"$out"; fi
        cat "$entry" >>"$out"
    done
    printf ']]\n' >>"$out"
}

write_releases() {
    local out=$1 body=$2
    printf '%s\n' "$body" >"$out"
}

last_output=
expect_pass() {
    local name=$1
    shift
    if ! last_output=$("$@" 2>&1); then
        fail "$name: command failed: $last_output"
    fi
    pass "$name"
}

expect_fail() {
    local name=$1 pattern=$2
    shift 2
    if last_output=$("$@" 2>&1); then
        fail "$name: command unexpectedly passed: $last_output"
    fi
    grep -Eq "$pattern" <<<"$last_output" ||
        fail "$name: expected error matching $pattern, got: $last_output"
    pass "$name"
}

expect_blocked() {
    local name=$1 pattern=$2
    shift 2
    local status=0
    last_output=$("$@" 2>&1) || status=$?
    if [[ $status -ne 2 ]]; then
        fail "$name: expected exit 2 (BLOCKED), got $status: $last_output"
    fi
    grep -q '^BLOCKED: ' <<<"$last_output" ||
        fail "$name: expected a BLOCKED line, got: $last_output"
    grep -Eq "$pattern" <<<"$last_output" ||
        fail "$name: expected BLOCKED matching $pattern, got: $last_output"
    pass "$name"
}

write_evidence() {
    local tag=$1 out=$2 generated=${3:-$RECENT}
    local commit=${4:-$SHA}
    shift 4 || true
    local args=(
        write
        --repository "$REPO"
        --run-id 777
        --run-attempt 1
        --version "$VERSION"
        --commit "$commit"
        --dist-dir "$tmp/dist"
        --output "$out"
        --generated-at "$generated"
    )
    if [[ -n $tag ]]; then
        args+=(--tag "$tag")
    else
        args+=(--dry-run --head-branch "${HEAD_BRANCH:-main}")
    fi
    for flag in "${@:-}"; do
        [[ -z $flag ]] && continue
        case "$flag" in
            qualified) args+=(--long-tests --native-checkpoint --worker-checkpoint) ;;
            long) args+=(--long-tests) ;;
            native) args+=(--native-checkpoint) ;;
            worker) args+=(--worker-checkpoint) ;;
            *) fail "unknown qualifying flag: $flag" ;;
        esac
    done
    python3 "$evidence" "${args[@]}"
}

verify_evidence() {
    local manifest=$1 digest=$2 run=$3
    shift 3
    python3 "$evidence" verify \
        --run-json "$run" \
        --evidence "$manifest" \
        --digest "$digest" \
        --repository "$REPO" \
        --commit "$SHA" \
        --now "$NOW" \
        "$@"
}

promote() {
    local manifest=$1 digest=$2 run=$3 dist=$4
    local releases=${PROMOTE_RELEASES:-$tmp/rc-published-only.json}
    shift 4
    python3 "$evidence" promotion \
        --run-json "$run" \
        --evidence "$manifest" \
        --digest "$digest" \
        --dist-dir "$dist" \
        --releases-json "$releases" \
        --repository "$REPO" \
        --commit "$SHA" \
        --now "$NOW" \
        "$@"
}

resolve_rc() {
    local runs=$1 releases=$2
    python3 "$evidence" resolve-rc \
        --runs-json "$runs" \
        --releases-json "$releases" \
        --repository "$REPO" \
        --version "$VERSION" \
        --commit "$SHA" \
        --now "$NOW"
}

make_dist "$tmp/dist"
write_run "$tmp/rc-run.json" 777 push "$RC_TAG" "$SHA" "$RECENT"
write_run "$tmp/stable-run.json" 777 push v0.1.0 "$SHA" "$RECENT"
write_run "$tmp/dry-run.json" 777 workflow_dispatch main "$SHA" "$RECENT"
write_releases "$tmp/no-stable.json" '[[]]'
write_releases "$tmp/previous-stable.json" \
    '[[{"tag_name":"v0.0.9","draft":false,"prerelease":false,"published_at":"2026-01-01T00:00:00Z"},{"tag_name":"v0.1.0-rc.1","draft":false,"prerelease":true}]]'
write_releases "$tmp/previous-stable-without-rc.json" \
    '[[{"tag_name":"v0.0.9","draft":false,"prerelease":false}]]'
write_releases "$tmp/drafts-only.json" \
    '[[{"tag_name":"v0.1.0-rc.1","draft":true,"prerelease":true},{"tag_name":"v0.1.0","draft":true,"prerelease":false}]]'
write_releases "$tmp/rc-published-only.json" \
    '[[{"tag_name":"v0.1.0-rc.1","draft":false,"prerelease":true,"published_at":"2026-12-02T11:30:00Z"}]]'
write_releases "$tmp/published-stable.json" \
    '[[{"tag_name":"v0.0.9","draft":false,"prerelease":false,"published_at":"2026-01-01T00:00:00Z"},{"tag_name":"v0.1.0-rc.1","draft":false,"prerelease":true},{"tag_name":"v0.1.0","draft":false,"prerelease":false,"published_at":"2026-12-02T11:30:00Z"}]]'

# ---------------------------------------------------------------------------
# RC evidence: qualification required, digest, exact run identity and age.
# ---------------------------------------------------------------------------
write_evidence "$RC_TAG" "$tmp/rc-evidence.json" "$RECENT" "$SHA" qualified
make_digest "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256"
expect_pass "qualified RC tag-push evidence verifies" \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --dist-dir "$tmp/dist"
grep -q '^release_eligible=true$' <<<"$last_output" ||
    fail "RC: expected release_eligible=true: $last_output"
grep -q '^channel=rc$' <<<"$last_output" ||
    fail "RC: expected channel=rc: $last_output"
grep -q '^decision=RC$' <<<"$last_output" ||
    fail "RC: expected decision=RC: $last_output"
grep -q '^stable_eligible=false$' <<<"$last_output" ||
    fail "RC: an RC must never be stable-eligible: $last_output"

write_evidence "$RC_TAG" "$tmp/unqualified-rc.json" "$RECENT" "$SHA" long
make_digest "$tmp/unqualified-rc.json" "$tmp/unqualified-rc.json.sha256"
expect_blocked "RC evidence without all qualification gates is BLOCKED" \
    'lacks required qualification evidence: native_checkpoint, worker_checkpoint' \
    verify_evidence "$tmp/unqualified-rc.json" "$tmp/unqualified-rc.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG"

# ---------------------------------------------------------------------------
# Dry run: never a release, never a tag.
# ---------------------------------------------------------------------------
write_evidence "" "$tmp/dry-evidence.json" "$RECENT" "$SHA" qualified
make_digest "$tmp/dry-evidence.json" "$tmp/dry-evidence.json.sha256"
expect_pass "no-tag dispatch is a dry run" \
    verify_evidence "$tmp/dry-evidence.json" "$tmp/dry-evidence.json.sha256" "$tmp/dry-run.json"
grep -q '^release_eligible=false$' <<<"$last_output" ||
    fail "dry run: expected release_eligible=false: $last_output"
grep -q '^decision=DRY_RUN$' <<<"$last_output" ||
    fail "dry run: expected decision=DRY_RUN: $last_output"
grep -q '^channel=dry-run$' <<<"$last_output" ||
    fail "dry run: expected channel=dry-run: $last_output"
expect_fail "dry-run evidence cannot pass as a tag push" 'tag .* is not the expected tag' \
    verify_evidence "$tmp/dry-evidence.json" "$tmp/dry-evidence.json.sha256" "$tmp/dry-run.json" \
    --tag "$RC_TAG"
write_evidence v0.1.0 "$tmp/stable-evidence.json" "$RECENT" "$SHA" qualified
make_digest "$tmp/stable-evidence.json" "$tmp/stable-evidence.json.sha256"
expect_fail "a stable tag cannot use verify; promotion is mandatory" \
    'must use the promotion subcommand' \
    verify_evidence "$tmp/stable-evidence.json" "$tmp/stable-evidence.json.sha256" "$tmp/stable-run.json" \
    --tag v0.1.0

# ---------------------------------------------------------------------------
# No-tag dispatch validation (mode=promote equivalent), read-only.
# ---------------------------------------------------------------------------
make_artifact_zip() {
    local dir=$1 out=$2
    python3 - "$dir" "$out" <<'PY'
import pathlib
import sys
import zipfile

root, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
with zipfile.ZipFile(out, "w") as archive:
    for path in sorted(root.iterdir()):
        archive.write(path, path.name)
PY
}
make_artifact_zip "$tmp/dist" "$tmp/release-bundle.zip"
bundle_zip_digest=$(sha256sum "$tmp/release-bundle.zip" | awk '{ print $1 }')
python3 - "$tmp/dry-evidence.json" "$tmp/release-evidence.zip" <<'PY'
import pathlib
import sys
import zipfile

evidence, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
with zipfile.ZipFile(out, "w") as archive:
    archive.write(evidence, evidence.name)
PY
evidence_zip_digest=$(sha256sum "$tmp/release-evidence.zip" | awk '{ print $1 }')
validation() {
    local releases=${VALIDATION_RELEASES:-$tmp/no-stable.json}
    python3 "$evidence" validate-run \
        --run-json "${VALIDATION_RUN:-$tmp/dry-run.json}" \
        --evidence "$tmp/dry-evidence.json" \
        --digest "$tmp/dry-evidence.json.sha256" \
        --dist-dir "$tmp/dist" \
        --releases-json "$releases" \
        --repository "$REPO" \
        --expected-commit "${VALIDATION_COMMIT:-$SHA}" \
        --expected-branch "${VALIDATION_BRANCH:-main}" \
        --bundle-file "$tmp/release-bundle.zip" \
        --bundle-digest "${VALIDATION_BUNDLE_DIGEST:-$bundle_zip_digest}" \
        --evidence-artifact-file "$tmp/release-evidence.zip" \
        --evidence-artifact-digest "${VALIDATION_EVIDENCE_DIGEST:-$evidence_zip_digest}" \
        --now "$NOW" \
        "$@"
}
expect_pass "a valid no-tag dispatch run is validation-only" validation
grep -q '^validation_only=true$' <<<"$last_output" ||
    fail "validation: expected validation_only=true: $last_output"
grep -q '^release_eligible=false$' <<<"$last_output" ||
    fail "validation: must never be release eligible: $last_output"
grep -q '^decision=DRY_RUN_VALIDATION$' <<<"$last_output" ||
    fail "validation: wrong decision: $last_output"
grep -q '^upgrade_decision=SKIP(no previous stable)$' <<<"$last_output" ||
    fail "validation: empty history must SKIP the upgrade proof: $last_output"
write_run "$tmp/dry-run-other.json" 777 workflow_dispatch main "$OTHER_SHA" "$RECENT"
VALIDATION_RUN=$tmp/dry-run-other.json expect_fail "validation rejects a wrong source SHA" \
    'not the expected commit' validation
VALIDATION_COMMIT=$OTHER_SHA expect_fail "validation pins the expected dispatch commit" \
    'not the expected commit' validation
VALIDATION_BRANCH=ci/full-ci-c expect_fail "validation rejects another branch" \
    "branch 'main' is not 'ci/full-ci-c'" validation
VALIDATION_RUN=$tmp/rc-run.json expect_fail "validation rejects a tag-push run" \
    'event.*is not.*workflow_dispatch' validation
VALIDATION_BUNDLE_DIGEST=0000000000000000000000000000000000000000000000000000000000000000 \
    expect_fail "validation verifies the bundle artifact ZIP digest" \
    'does not match the Actions artifact digest' validation
VALIDATION_EVIDENCE_DIGEST=0000000000000000000000000000000000000000000000000000000000000000 \
    expect_fail "validation verifies the evidence artifact ZIP digest" \
    'does not match the Actions artifact digest' validation
cp "$tmp/dry-evidence.json" "$tmp/tampered-manifest.json"
python3 - "$tmp/tampered-manifest.json" "$OTHER_SHA" <<'PY'
import json
import pathlib
import sys

path = pathlib.Path(sys.argv[1])
data = json.loads(path.read_text())
data["commit"] = sys.argv[2]
path.write_text(json.dumps(data, sort_keys=True, indent=2) + "\n")
PY
make_digest "$tmp/tampered-manifest.json" "$tmp/tampered-manifest.json.sha256"
expect_fail "validation rejects a modified manifest" 'not the expected commit' \
    python3 "$evidence" validate-run \
    --run-json "$tmp/dry-run.json" \
    --evidence "$tmp/tampered-manifest.json" --digest "$tmp/tampered-manifest.json.sha256" \
    --dist-dir "$tmp/dist" --releases-json "$tmp/no-stable.json" --repository "$REPO" \
    --expected-commit "$SHA" --expected-branch main \
    --bundle-file "$tmp/release-bundle.zip" --bundle-digest "$bundle_zip_digest" \
    --evidence-artifact-file "$tmp/release-evidence.zip" --evidence-artifact-digest "$evidence_zip_digest" \
    --now "$NOW"
printf 'corrupt\n' >>"$tmp/dist/mergespan-linux-amd64"
expect_fail "validation rejects modified asset bytes" 'asset digest mismatch' validation
make_dist "$tmp/dist"
# A complete history with a previous stable must still demand upgrade proof
# even in read-only validation; an empty history is the only SKIP.
VALIDATION_RELEASES=$tmp/previous-stable.json \
    expect_blocked "validation keeps the previous-stable upgrade gate" \
    'requires a real upgrade-evidence artifact' validation
python3 "$evidence" upgrade-write \
    --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" \
    --commit "$SHA" \
    --previous-stable v0.0.9 \
    --source-run-id 777 \
    --native-resume --worker-resume --i1 --i2 --i3 --i4 \
    --runtime-i1 --runtime-i2 \
    --now "$RECENT" \
    --output "$tmp/upgrade-i3-runtime.json" >/dev/null
VALIDATION_RELEASES=$tmp/previous-stable.json \
    expect_blocked "real runtime I1-I4 partial is never PROVEN" \
    'real runtime I1-I4 partial or BLOCKED' \
    validation --upgrade-evidence "$tmp/upgrade-i3-runtime.json"
expect_fail "real stable promotion refuses a dry-run proof" 'does not name an RC tag' \
    promote "$tmp/dry-evidence.json" "$tmp/dry-evidence.json.sha256" "$tmp/dry-run.json" "$tmp/dist" \
    --target-tag v0.1.0

# ---------------------------------------------------------------------------
# Wrong provenance: commit, event, source, workflow, run id, conclusion, age.
# ---------------------------------------------------------------------------
write_run "$tmp/wrong-event.json" 777 workflow_dispatch "$RC_TAG" "$SHA" "$RECENT"
expect_fail "RC evidence requires a tag-push run" 'event.*is not.*push' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/wrong-event.json" \
    --tag "$RC_TAG"
write_run "$tmp/wrong-workflow.json" 777 push "$RC_TAG" "$SHA" "$RECENT" \
    .github/workflows/other.yml
expect_fail "evidence from another workflow path is rejected" 'designated' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/wrong-workflow.json" \
    --tag "$RC_TAG"
write_run "$tmp/fork-run.json" 777 push "$RC_TAG" "$SHA" "$RECENT" \
    .github/workflows/release.yml other/repo
expect_fail "evidence from a fork source is rejected" 'same repository' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/fork-run.json" \
    --tag "$RC_TAG"
write_run "$tmp/wrong-sha.json" 777 push "$RC_TAG" "$OTHER_SHA" "$RECENT"
expect_fail "evidence for another commit is rejected" 'not the expected commit' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/wrong-sha.json" \
    --tag "$RC_TAG"
write_run "$tmp/wrong-id.json" 778 push "$RC_TAG" "$SHA" "$RECENT"
expect_fail "evidence from another run is rejected" 'does not match evidence run id' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/wrong-id.json" \
    --tag "$RC_TAG"
write_run "$tmp/wrong-attempt.json" 777 push "$RC_TAG" "$SHA" "$RECENT" \
    .github/workflows/release.yml "$REPO" success 2
expect_fail "evidence from another attempt is rejected" 'does not match evidence attempt' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/wrong-attempt.json" \
    --tag "$RC_TAG"
write_run "$tmp/failed-run.json" 777 push "$RC_TAG" "$SHA" "$RECENT" \
    .github/workflows/release.yml "$REPO" failure
expect_fail "a failed run is rejected" 'did not succeed' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/failed-run.json" \
    --tag "$RC_TAG"
write_evidence "$RC_TAG" "$tmp/wrong-commit.json" "$RECENT" "$OTHER_SHA" qualified
make_digest "$tmp/wrong-commit.json" "$tmp/wrong-commit.json.sha256"
expect_fail "evidence built for another commit is rejected" 'not the expected commit' \
    verify_evidence "$tmp/wrong-commit.json" "$tmp/wrong-commit.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG"
write_evidence "$RC_TAG" "$tmp/old-evidence.json" "$OLD" "$SHA" qualified
make_digest "$tmp/old-evidence.json" "$tmp/old-evidence.json.sha256"
write_run "$tmp/old-run.json" 777 push "$RC_TAG" "$SHA" "$OLD"
expect_fail "evidence older than the seven-day retention is rejected" 'Actions retention window' \
    verify_evidence "$tmp/old-evidence.json" "$tmp/old-evidence.json.sha256" "$tmp/old-run.json" \
    --tag "$RC_TAG"

# ---------------------------------------------------------------------------
# Digests, extra/missing/corrupt assets.
# ---------------------------------------------------------------------------
cp "$tmp/rc-evidence.json.sha256" "$tmp/bad-digest.sha256"
python3 - "$tmp/bad-digest.sha256" <<'PY'
import pathlib
import sys
path = pathlib.Path(sys.argv[1])
text = path.read_text()
path.write_text(("0" if text[0] != "0" else "1") + text[1:])
PY
expect_fail "a mismatched independent digest is rejected" 'evidence digest mismatch' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/bad-digest.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG"
printf 'extra\n' >"$tmp/dist/unexpected-extra"
expect_fail "an extra asset is rejected" 'extra=.*unexpected-extra' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --dist-dir "$tmp/dist"
rm -f "$tmp/dist/unexpected-extra"
printf 'corrupt\n' >>"$tmp/dist/mergespan-linux-amd64"
expect_fail "corrupt asset bytes are rejected" 'asset digest mismatch' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --dist-dir "$tmp/dist"
make_dist "$tmp/dist"
rm -f "$tmp/dist/mergespan-linux-arm64"
expect_fail "a missing asset is rejected" 'missing=.*mergespan-linux-arm64' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --dist-dir "$tmp/dist"
make_dist "$tmp/dist"
printf 'ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff  mergespan-linux-amd64\n' \
    >"$tmp/dist/mergespan-linux-amd64.sha256"
expect_fail "a bad per-asset checksum line is rejected on write" 'does not match the manifest digest' \
    write_evidence "$RC_TAG" "$tmp/badsum-evidence.json" "$RECENT" "$SHA" qualified
make_dist "$tmp/dist"

# ---------------------------------------------------------------------------
# Complete release query: never fail open.
# ---------------------------------------------------------------------------
write_releases "$tmp/query-error.json" '{"message":"HTTP 403: API rate limit exceeded"}'
expect_fail "a failed release query can never skip" 'release query failed' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --releases-json "$tmp/query-error.json"
write_releases "$tmp/flat.json" '[{"tag_name":"v0.0.9","draft":false,"prerelease":false}]'
expect_fail "a flat release array cannot prove completeness" 'paginated --slurp' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --releases-json "$tmp/flat.json"
write_releases "$tmp/empty.json" '[]'
expect_fail "an empty release document cannot prove completeness" 'no pages' \
    verify_evidence "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" \
    --tag "$RC_TAG" --releases-json "$tmp/empty.json"

# ---------------------------------------------------------------------------
# First release gate: only a complete query with no stable may skip RC/upgrade.
# ---------------------------------------------------------------------------
expect_pass "baseline reports the first stable release" \
    python3 "$evidence" baseline --releases-json "$tmp/no-stable.json" \
    --version "$VERSION" --tag v0.1.0
grep -q '^decision=SKIP(no previous stable)$' <<<"$last_output" ||
    fail "baseline: missing skip decision: $last_output"
expect_pass "drafts and prereleases are not a previous stable" \
    python3 "$evidence" baseline --releases-json "$tmp/drafts-only.json" \
    --version "$VERSION" --tag v0.1.0
grep -q '^decision=SKIP(no previous stable)$' <<<"$last_output" ||
    fail "baseline drafts: missing skip decision: $last_output"
expect_pass "baseline reports a previous stable release" \
    python3 "$evidence" baseline --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" --tag v0.1.0
grep -q '^decision=PROVE_UPGRADE$' <<<"$last_output" ||
    fail "baseline: missing upgrade decision: $last_output"
grep -q '^previous_stable=v0.0.9$' <<<"$last_output" ||
    fail "baseline: wrong previous stable: $last_output"
expect_fail "baseline fails closed on a query error" 'release query failed' \
    python3 "$evidence" baseline --releases-json "$tmp/query-error.json" \
    --version "$VERSION" --tag v0.1.0

# ---------------------------------------------------------------------------
# Upgrade gate: no real evidence means BLOCKED, never a pass.
# ---------------------------------------------------------------------------
upgrade_gate() {
    python3 "$evidence" upgrade-gate \
        --releases-json "$tmp/previous-stable.json" \
        --version "$VERSION" \
        --commit "$SHA" \
        --now "$NOW" \
        "$@"
}
expect_blocked "a previous stable without upgrade evidence is BLOCKED" \
    'requires a real upgrade-evidence artifact' upgrade_gate
python3 "$evidence" upgrade-write \
    --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" \
    --commit "$SHA" \
    --previous-stable v0.0.9 \
    --source-run-id 900 \
    --native-resume --worker-resume --i1 --i2 --i4 \
    --runtime-i1 --runtime-i2 --runtime-i3 --runtime-i4 \
    --now "$RECENT" \
    --output "$tmp/upgrade-incomplete.json" >/dev/null
expect_blocked "upgrade evidence without I3 is BLOCKED" 'A-suite proof missing: i3' \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-incomplete.json"
python3 "$evidence" upgrade-write \
    --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" \
    --commit "$SHA" \
    --previous-stable v0.0.9 \
    --source-run-id 900 \
    --native-resume --worker-resume --i1 --i2 --i3 --i4 \
    --runtime-i1 --runtime-i2 --runtime-i3 --runtime-i4 \
    --now "$RECENT" \
    --output "$tmp/upgrade-complete.json" >/dev/null
expect_pass "complete same-candidate upgrade evidence passes" \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-complete.json"
grep -q '^upgrade_decision=PROVEN$' <<<"$last_output" ||
    fail "upgrade: expected PROVEN: $last_output"
grep -q '^previous_stable=v0.0.9$' <<<"$last_output" ||
    fail "upgrade: wrong previous stable: $last_output"
python3 "$evidence" upgrade-write \
    --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" \
    --commit "$OTHER_SHA" \
    --previous-stable v0.0.9 \
    --source-run-id 900 \
    --native-resume --worker-resume --i1 --i2 --i3 --i4 \
    --runtime-i1 --runtime-i2 --runtime-i3 --runtime-i4 \
    --now "$RECENT" \
    --output "$tmp/upgrade-wrong-commit.json" >/dev/null
expect_fail "upgrade evidence for another candidate is rejected" 'not for the candidate commit' \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-wrong-commit.json"
python3 "$evidence" upgrade-write \
    --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" \
    --commit "$SHA" \
    --previous-stable v0.0.9 \
    --source-run-id 900 \
    --native-resume --worker-resume --i1 --i2 --i3 --i4 \
    --runtime-i1 --runtime-i2 --runtime-i3 --runtime-i4 \
    --now "$OLD" \
    --output "$tmp/upgrade-old.json" >/dev/null
expect_blocked "expired upgrade evidence is BLOCKED" 'retention window' \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-old.json"

# ---------------------------------------------------------------------------
# RC resolution for a stable tag: unique exact run or fail closed.
# ---------------------------------------------------------------------------
write_runs "$tmp/runs-one.json" "$tmp/rc-run.json"
expect_pass "resolve-rc finds the unique successful RC run" \
    resolve_rc "$tmp/runs-one.json" "$tmp/previous-stable.json"
grep -q '^rc_tag=v0.1.0-rc.1$' <<<"$last_output" ||
    fail "resolve-rc: wrong tag: $last_output"
grep -q '^rc_run_id=777$' <<<"$last_output" ||
    fail "resolve-rc: wrong run id: $last_output"
grep -q '^rc_run_attempt=1$' <<<"$last_output" ||
    fail "resolve-rc: wrong attempt: $last_output"

write_run "$tmp/rc-run-other.json" 778 push v0.1.0-rc.2 "$SHA" "$RECENT"
write_runs "$tmp/runs-two.json" "$tmp/rc-run.json" "$tmp/rc-run-other.json"
expect_blocked "two successful RC runs for one commit are ambiguous" 'ambiguous RC evidence' \
    resolve_rc "$tmp/runs-two.json" "$tmp/previous-stable.json"

write_run "$tmp/rc-run-draft.json" 779 push "$RC_TAG" "$SHA" "$RECENT"
write_runs "$tmp/runs-draft.json" "$tmp/rc-run-draft.json"
expect_fail "an unpublished RC tag is not eligible" 'not exactly one published prerelease' \
    resolve_rc "$tmp/runs-draft.json" "$tmp/no-stable.json"

write_run "$tmp/rc-run-old.json" 780 push "$RC_TAG" "$SHA" "$OLD"
write_runs "$tmp/runs-old.json" "$tmp/rc-run-old.json"
expect_blocked "an expired RC run is BLOCKED" 'retention window' \
    resolve_rc "$tmp/runs-old.json" "$tmp/previous-stable.json"

write_run "$tmp/rc-run-wrong-sha.json" 781 push "$RC_TAG" "$OTHER_SHA" "$RECENT"
write_runs "$tmp/runs-wrong-sha.json" "$tmp/rc-run-wrong-sha.json"
expect_blocked "an RC run for another commit is not eligible" 'no unique eligible' \
    resolve_rc "$tmp/runs-wrong-sha.json" "$tmp/previous-stable.json"

write_run "$tmp/rc-run-failed.json" 782 push "$RC_TAG" "$SHA" "$RECENT" \
    .github/workflows/release.yml "$REPO" failure
write_runs "$tmp/runs-failed.json" "$tmp/rc-run-failed.json"
expect_blocked "a failed RC run is not eligible" 'no unique eligible' \
    resolve_rc "$tmp/runs-failed.json" "$tmp/previous-stable.json"

# ---------------------------------------------------------------------------
# Promotion: legal reuse of the original RC assets, no rebuild.
# ---------------------------------------------------------------------------
expect_pass "stable release legally reuses the original same-commit RC assets" \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0
grep -q '^promotion_eligible=true$' <<<"$last_output" ||
    fail "promotion: not eligible: $last_output"
grep -q '^decision=PROMOTE_RC$' <<<"$last_output" ||
    fail "promotion: wrong decision: $last_output"
grep -q '^first_release=true$' <<<"$last_output" ||
    fail "promotion: no previous stable should be first release: $last_output"
grep -q '^target_tag=v0.1.0$' <<<"$last_output" ||
    fail "promotion: wrong target tag: $last_output"
grep -q '^version=0\.1\.0$' <<<"$last_output" ||
    fail "promotion: wrong version: $last_output"

python3 "$evidence" upgrade-write \
    --releases-json "$tmp/previous-stable.json" \
    --version "$VERSION" \
    --commit "$SHA" \
    --previous-stable v0.0.9 \
    --source-run-id 777 \
    --native-resume --worker-resume --i1 --i2 --i3 --i4 \
    --runtime-i1 --runtime-i2 --runtime-i3 --runtime-i4 \
    --now "$RECENT" \
    --output "$tmp/upgrade-candidate.json" >/dev/null
PROMOTE_RELEASES=$tmp/previous-stable.json
expect_pass "promotion allows upgrade evidence from the RC run it reuses" \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0 --upgrade-evidence "$tmp/upgrade-candidate.json"
expect_blocked "promotion rejects upgrade evidence from another run" \
    'not the expected release-candidate run' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0 --upgrade-evidence "$tmp/upgrade-complete.json"
unset PROMOTE_RELEASES

python3 - "$tmp/dist/mergespan-linux-amd64" <<'PY'
import pathlib
import sys
path = pathlib.Path(sys.argv[1])
path.write_bytes(path.read_bytes() + b"tampered")
PY
expect_fail "promotion rejects tampered asset bytes" 'asset digest mismatch' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist"
make_dist "$tmp/dist"

expect_fail "promotion rejects a stable tag from another version line" \
    'does not match RC version' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.2.0
PROMOTE_RELEASES=$tmp/published-stable.json
expect_fail "promotion rejects an already-published stable tag" 'already exists' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0
unset PROMOTE_RELEASES
expect_fail "promotion rejects dry-run evidence" 'does not name an RC tag' \
    promote "$tmp/dry-evidence.json" "$tmp/dry-evidence.json.sha256" "$tmp/dry-run.json" "$tmp/dist"

# ---------------------------------------------------------------------------
# Independent bundle digest (Actions artifact API).
# ---------------------------------------------------------------------------
python3 - "$tmp/dist" "$tmp/release-bundle.zip" "$tmp/bundle.digest" <<'PY'
import hashlib
import io
import pathlib
import sys
import zipfile

root = pathlib.Path(sys.argv[1])
buffer = io.BytesIO()
with zipfile.ZipFile(buffer, "w") as archive:
    for path in sorted(root.iterdir()):
        archive.write(path, path.name)
data = buffer.getvalue()
pathlib.Path(sys.argv[2]).write_bytes(data)
pathlib.Path(sys.argv[3]).write_text("sha256:" + hashlib.sha256(data).hexdigest() + "\n")
PY
bundle_digest=$(cat "$tmp/bundle.digest")
expect_pass "promotion checks the Actions artifact digest of the reused bundle" \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0 --bundle-file "$tmp/release-bundle.zip" --bundle-digest "$bundle_digest"
printf 'sha256:%064d\n' 0 >"$tmp/wrong-bundle.digest"
expect_fail "promotion rejects a bundle whose bytes differ from the artifact digest" \
    'does not match the Actions artifact digest' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0 \
    --bundle-file "$tmp/release-bundle.zip" --bundle-digest "$(cat "$tmp/wrong-bundle.digest")"

# ---------------------------------------------------------------------------
# Tagged workflow_dispatch: a validation source, never a release source.
# ---------------------------------------------------------------------------
python3 "$evidence" write \
    --repository "$REPO" --run-id 777 --run-attempt 1 --version "$VERSION" --commit "$SHA" \
    --tag "$RC_TAG" --dispatch-run --head-branch main \
    --long-tests --native-checkpoint --worker-checkpoint \
    --dist-dir "$tmp/dist" --output "$tmp/dispatch-tagged.json" \
    --generated-at "$RECENT" >/dev/null
make_digest "$tmp/dispatch-tagged.json" "$tmp/dispatch-tagged.json.sha256"
write_run "$tmp/dispatch-tagged-run.json" 777 workflow_dispatch main "$SHA" "$RECENT"
expect_pass "tagged dispatch evidence is accepted as a validation source" \
    python3 "$evidence" bundle \
    --evidence "$tmp/dispatch-tagged.json" --digest "$tmp/dispatch-tagged.json.sha256" \
    --tag "$RC_TAG" --version "$VERSION" --commit "$SHA" --now "$NOW"
expect_fail "publishing rejects tagged dispatch evidence" 'tag-push evidence' \
    python3 "$evidence" bundle \
    --evidence "$tmp/dispatch-tagged.json" --digest "$tmp/dispatch-tagged.json.sha256" \
    --tag "$RC_TAG" --version "$VERSION" --commit "$SHA" --now "$NOW" --require-push
expect_pass "tagged dispatch verify is explicitly validation-only" \
    verify_evidence "$tmp/dispatch-tagged.json" "$tmp/dispatch-tagged.json.sha256" \
    "$tmp/dispatch-tagged-run.json" --tag "$RC_TAG"
grep -q '^release_eligible=false$' <<<"$last_output" ||
    fail "tagged dispatch verify: release_eligible must be false: $last_output"
grep -q '^decision=DISPATCH_VALIDATION$' <<<"$last_output" ||
    fail "tagged dispatch verify: wrong decision: $last_output"
expect_fail "tagged dispatch evidence is not RC promotion evidence" 'not from a tag-push run' \
    promote "$tmp/dispatch-tagged.json" "$tmp/dispatch-tagged.json.sha256" \
    "$tmp/dispatch-tagged-run.json" "$tmp/dist" --target-tag v0.1.0
write_run "$tmp/dispatch-fake-push-run.json" 777 push "$RC_TAG" "$SHA" "$RECENT" \
    .github/workflows/release.yml "$REPO" success 1
expect_fail "a dispatch manifest cannot be paired with a tag-push run" \
    'RC evidence is not from a tag-push run' \
    promote "$tmp/dispatch-tagged.json" "$tmp/dispatch-tagged.json.sha256" \
    "$tmp/dispatch-fake-push-run.json" "$tmp/dist" --target-tag v0.1.0

# ---------------------------------------------------------------------------
# Same-run bundle verification (tag push cannot wait for its own conclusion).
# ---------------------------------------------------------------------------
bundle() {
    python3 "$evidence" bundle \
        --evidence "$tmp/rc-evidence.json" \
        --digest "$tmp/rc-evidence.json.sha256" \
        --version "$VERSION" \
        --commit "$SHA" \
        --now "$NOW" \
        "$@"
}
expect_pass "the current run can verify its RC bundle before finishing" \
    bundle --tag "$RC_TAG" --dist-dir "$tmp/dist"
expect_pass "publishing accepts a same-run RC tag-push bundle" \
    bundle --tag "$RC_TAG" --dist-dir "$tmp/dist" --require-push
grep -q '^bundle_verified=true$' <<<"$last_output" ||
    fail "bundle: missing bundle_verified: $last_output"
expect_pass "a dry-run dispatch verifies its own dry-run bundle" \
    python3 "$evidence" bundle \
    --evidence "$tmp/dry-evidence.json" \
    --digest "$tmp/dry-evidence.json.sha256" \
    --version "$VERSION" \
    --commit "$SHA" \
    --now "$NOW" \
    --mode dry-run
expect_fail "a release bundle cannot be checked without its tag" 'must be a dry run' \
    bundle --dist-dir "$tmp/dist"
write_evidence "$RC_TAG" "$tmp/unqualified-rc-bundle.json" "$RECENT" "$SHA"
make_digest "$tmp/unqualified-rc-bundle.json" "$tmp/unqualified-rc-bundle.json.sha256"
expect_blocked "the same-run RC check requires the qualification gates" \
    'lacks required qualification evidence' \
    python3 "$evidence" bundle \
    --evidence "$tmp/unqualified-rc-bundle.json" \
    --digest "$tmp/unqualified-rc-bundle.json.sha256" \
    --tag "$RC_TAG" --version "$VERSION" --commit "$SHA" --now "$NOW"
expect_fail "the same-run check is not a stable-release verifier" 'promotion subcommand' \
    python3 "$evidence" bundle \
    --evidence "$tmp/stable-evidence.json" \
    --digest "$tmp/stable-evidence.json.sha256" \
    --tag v0.1.0 --version "$VERSION" --commit "$SHA" --now "$NOW"
expect_fail "the same-run check rejects another commit" 'not for the expected commit' \
    python3 "$evidence" bundle \
    --evidence "$tmp/rc-evidence.json" \
    --digest "$tmp/rc-evidence.json.sha256" \
    --tag "$RC_TAG" \
    --version "$VERSION" \
    --commit "$OTHER_SHA" \
    --now "$NOW"

# ---------------------------------------------------------------------------
# Artifact digests: a file without its digest (or the reverse) is not proof.
# ---------------------------------------------------------------------------
expect_fail "a bundle file without its artifact digest is rejected" \
    'needs both --bundle-file and --bundle-digest' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0 --bundle-file "$tmp/release-bundle.zip"
expect_fail "an evidence artifact digest without its file is rejected" \
    'needs both --evidence-artifact-file and --evidence-artifact-digest' \
    promote "$tmp/rc-evidence.json" "$tmp/rc-evidence.json.sha256" "$tmp/rc-run.json" "$tmp/dist" \
    --target-tag v0.1.0 --evidence-artifact-digest "$bundle_digest"

# ---------------------------------------------------------------------------
# Upgrade evidence is bound to the exact candidate run that produced it.
# ---------------------------------------------------------------------------
expect_pass "upgrade evidence from the explicit candidate run passes" \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-complete.json" --source-run-id 900
expect_blocked "upgrade evidence from another run is BLOCKED" \
    'not the expected release-candidate run' \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-complete.json" --source-run-id 901
expect_blocked "upgrade evidence from another attempt is BLOCKED" \
    'not the expected release-candidate attempt' \
    upgrade_gate --upgrade-evidence "$tmp/upgrade-complete.json" \
    --source-run-id 900 --source-run-attempt 2

# A dispatch run must never mint a stable build manifest. Stable releases are
# promotion-only, so even a fully qualified dispatch manifest is rejected.
if python3 "$evidence" write \
    --repository "$REPO" --run-id 777 --run-attempt 1 --version "$VERSION" --commit "$SHA" \
    --tag v0.1.0 --dispatch-run --head-branch main \
    --long-tests --native-checkpoint --worker-checkpoint \
    --dist-dir "$tmp/dist" --output "$tmp/dispatch-stable.json" \
    --generated-at "$RECENT" >/dev/null 2>&1; then
    fail "dispatch: a stable dispatch manifest must not be written"
fi
[[ ! -e "$tmp/dispatch-stable.json" ]] ||
    fail "dispatch: a rejected stable dispatch left a manifest behind"
pass "a dispatch run cannot write stable build evidence"

printf 'all release-evidence tests passed\n'

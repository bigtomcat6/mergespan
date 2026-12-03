#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Exercise fetch-release-artifacts.sh with a fake `gh` on PATH. The fake never
# talks to GitHub and serves only the exact run/attempt/artifact responses the
# script asks for. Nothing is downloaded from, executed from, or written to a
# real repository.

set -euo pipefail

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fetcher="$script_dir/fetch-release-artifacts.sh"
tmp=$(mktemp -d "${RUNNER_TMP_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}}/mergespan-fetch-artifacts.XXXXXX")
if [[ ${KEEP_TMP:-0} == 1 ]]; then
    trap 'printf "kept: %s\n" "$tmp" >&2' EXIT
else
    trap 'rm -rf "$tmp"' EXIT
fi

REPO=acme/demo
SHA=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

fail() {
    printf 'FAIL: %s\n' "$*" >&2
    exit 1
}

pass() {
    printf 'ok: %s\n' "$*"
}

zip_bundle="$tmp/release-bundle.zip"
zip_evidence="$tmp/release-evidence.zip"
python3 - "$zip_bundle" "$zip_evidence" <<'PY'
import io
import pathlib
import sys
import zipfile

bundle, evidence = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
with zipfile.ZipFile(bundle, "w") as archive:
    archive.writestr("mergespan-linux-amd64", b"amd64")
with zipfile.ZipFile(evidence, "w") as archive:
    archive.writestr("release-evidence.json", b"{}")
PY
bundle_digest=$(sha256sum "$zip_bundle" | awk '{ print $1 }')
evidence_digest=$(sha256sum "$zip_evidence" | awk '{ print $1 }')

write_run() {
    local out=$1 id=$2 attempt=$3 status=${4:-completed} conclusion=${5:-success}
    cat >"$out" <<EOF
{
  "id": $id,
  "run_attempt": $attempt,
  "run_number": 1,
  "path": ".github/workflows/release.yml",
  "event": "push",
  "status": "$status",
  "conclusion": "$conclusion",
  "head_branch": "v0.1.0-rc.1",
  "head_sha": "$SHA",
  "created_at": "2026-12-02T11:00:00Z",
  "updated_at": "2026-12-02T11:10:00Z",
  "repository": { "full_name": "$REPO" },
  "head_repository": { "full_name": "$REPO" }
}
EOF
}

write_artifacts() {
    local out=$1
    shift
    {
        printf '[{"total_count":%d,"artifacts":[' "$#"
        local first=1 entry
        for entry in "$@"; do
            if [[ $first == 1 ]]; then first=0; else printf ','; fi
            cat "$entry" | tr -d '\n'
        done
        printf ']}]\n'
    } >"$out"
}

write_artifact_entry() {
    local out=$1 name=$2 digest=$3 expired=${4:-false} id=${5:-1}
    cat >"$out" <<EOF
{"id": $id, "name": "$name", "expired": $expired, "digest": "sha256:$digest"}
EOF
}

write_run "$tmp/run.json" 777 1
write_run "$tmp/run-old-attempt.json" 777 2
write_run "$tmp/run-failed.json" 777 1 completed failure
write_artifact_entry "$tmp/artifact-bundle.json" release-bundle "$bundle_digest" false 11
write_artifact_entry "$tmp/artifact-evidence.json" release-evidence "$evidence_digest" false 12
write_artifact_entry "$tmp/artifact-upgrade.json" upgrade-evidence "$evidence_digest" false 13
write_artifact_entry "$tmp/artifact-expired.json" release-evidence "$evidence_digest" true 14
write_artifact_entry "$tmp/artifact-other.json" unrelated-artifact "$evidence_digest" false 15

write_artifacts "$tmp/artifacts-ok.json" \
    "$tmp/artifact-bundle.json" "$tmp/artifact-evidence.json" "$tmp/artifact-upgrade.json"
write_artifacts "$tmp/artifacts-no-evidence.json" "$tmp/artifact-bundle.json"
write_artifacts "$tmp/artifacts-expired.json" \
    "$tmp/artifact-bundle.json" "$tmp/artifact-expired.json"
write_artifacts "$tmp/artifacts-duplicate.json" \
    "$tmp/artifact-bundle.json" "$tmp/artifact-evidence.json" "$tmp/artifact-evidence.json"

fake_dir="$tmp/bin"
mkdir -p "$fake_dir"
cat >"$fake_dir/gh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail

# Only the endpoints fetch-release-artifacts.sh needs; any other call fails so
# a changed script cannot silently pass this fixture.
state=${FAKE_STATE:?FAKE_STATE is required}
args=("$@")
if [[ ${args[0]:-} != api ]]; then
    printf 'fake gh: unsupported command: %s\n' "${args[*]}" >&2
    exit 1
fi
# gh api may be called as `gh api PATH`, `gh api PATH --jq EXPR`, or
# `gh api --paginate --slurp PATH`. Find the request path and the jq expression.
path=
jq=
index=1
while [[ $index -lt ${#args[@]} ]]; do
    case "${args[$index]}" in
        --jq) jq=${args[$((index + 1))]:-}; index=$((index + 2)) ;;
        --paginate | --slurp) index=$((index + 1)) ;;
        *) path=${args[$index]}; index=$((index + 1)) ;;
    esac
done
case "$path" in
    repos/acme/demo/actions/runs/777)
        [[ $jq == .run_attempt ]] || exit 1
        python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["run_attempt"])' \
            "$state/reported-run.json"
        ;;
    repos/acme/demo/actions/runs/777/attempts/1)
        cat "$state/run.json"
        ;;
    repos/acme/demo/actions/runs/777/artifacts\?per_page=100)
        cat "$state/artifacts.json"
        ;;
    repos/acme/demo/actions/artifacts/11/zip)
        cat "$state/release-bundle.zip"
        ;;
    repos/acme/demo/actions/artifacts/12/zip)
        cat "$state/release-evidence.zip"
        ;;
    repos/acme/demo/actions/artifacts/13/zip)
        cat "$state/release-evidence.zip"
        ;;
    *)
        printf 'fake gh: unexpected endpoint: %s\n' "$path" >&2
        exit 1
        ;;
esac
SH
chmod +x "$fake_dir/gh"

run_fetch() {
    local name=$1 dest=$2
    shift 2
    env PATH="$fake_dir:$PATH" \
        REPOSITORY="$REPO" \
        GH_TOKEN=fake \
        FAKE_STATE="$tmp/state" \
        RUN_ID=777 \
        RUN_ATTEMPT=1 \
        DEST="$dest" \
        bash "$fetcher" "$@"
}

prepare_state() {
    local run=$1 artifacts=$2 reported_attempt=${3:-1}
    rm -rf "$tmp/state"
    mkdir -p "$tmp/state"
    cp "$run" "$tmp/state/run.json"
    cp "$artifacts" "$tmp/state/artifacts.json"
    cp "$zip_bundle" "$tmp/state/release-bundle.zip"
    cp "$zip_evidence" "$tmp/state/release-evidence.zip"
    write_run "$tmp/state/reported-run.json" 777 "$reported_attempt"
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

expect_fail() {
    local name=$1 pattern=$2
    shift 2
    local status=0
    last_output=$("$@" 2>&1) || status=$?
    if [[ $status -eq 0 ]]; then
        fail "$name: command unexpectedly passed: $last_output"
    fi
    grep -q '^BLOCKED: ' <<<"$last_output" && {
        fail "$name: expected a hard error, got BLOCKED: $last_output"
    }
    grep -Eq "$pattern" <<<"$last_output" ||
        fail "$name: expected error matching $pattern, got: $last_output"
    pass "$name"
}

prepare_state "$tmp/run.json" "$tmp/artifacts-ok.json"
expect_pass "downloads both required artifacts for the exact attempt" \
    run_fetch ok "$tmp/ok"
grep -q '^release_bundle_digest=sha256:' <<<"$last_output" ||
    fail "fetch: bundle digest missing: $last_output"
grep -q '^release_evidence_digest=sha256:' <<<"$last_output" ||
    fail "fetch: evidence digest missing: $last_output"
grep -q '^upgrade_evidence_digest=sha256:' <<<"$last_output" ||
    fail "fetch: upgrade evidence digest should be reported: $last_output"
[[ -f $tmp/ok/release-bundle/mergespan-linux-amd64 ]] ||
    fail "fetch: bundle was not extracted"
[[ -f $tmp/ok/release-evidence/release-evidence.json ]] ||
    fail "fetch: evidence was not extracted"
python3 - "$tmp/ok/run.json" <<'PY' || fail "fetch: run metadata was not persisted"
import json
import sys
run = json.load(open(sys.argv[1], encoding="utf-8"))
assert run["id"] == 777 and run["run_attempt"] == 1
PY

prepare_state "$tmp/run.json" "$tmp/artifacts-no-evidence.json"
expect_blocked "a missing release-evidence artifact is BLOCKED" \
    'required artifact.*release-evidence' run_fetch missing "$tmp/missing"

prepare_state "$tmp/run.json" "$tmp/artifacts-expired.json"
expect_blocked "an expired artifact is BLOCKED" 'has expired' \
    run_fetch expired "$tmp/expired"

prepare_state "$tmp/run.json" "$tmp/artifacts-duplicate.json"
expect_blocked "duplicate artifacts for one attempt are BLOCKED" 'ambiguous duplicate' \
    run_fetch duplicate "$tmp/duplicate"

prepare_state "$tmp/run.json" "$tmp/artifacts-ok.json" 2
expect_blocked "an older attempt is BLOCKED rather than guessed" \
    'not requested attempt' run_fetch old-attempt "$tmp/old-attempt"

prepare_state "$tmp/run-failed.json" "$tmp/artifacts-ok.json"
expect_blocked "a failed run is BLOCKED" 'completed successful run' \
    run_fetch failed "$tmp/failed"

prepare_state "$tmp/run.json" "$tmp/artifacts-ok.json"
cp "$tmp/state/release-bundle.zip" "$tmp/state/bad.zip"
python3 - "$tmp/state/bad.zip" <<'PY'
import pathlib
import sys
path = pathlib.Path(sys.argv[1])
path.write_bytes(path.read_bytes() + b"tampered")
PY
cp "$tmp/state/bad.zip" "$tmp/state/release-bundle.zip"
expect_fail "tampered artifact bytes are rejected" 'do not match the Actions digest' \
    run_fetch tampered "$tmp/tampered"

printf 'all fetch-release-artifacts tests passed\n'

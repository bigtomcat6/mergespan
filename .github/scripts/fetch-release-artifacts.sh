#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Download the original release artifacts of one exact Actions run attempt and
# verify both the artifact archive SHA-256 reported by the Actions API and the
# extracted six-file bundle. Never executes anything from the artifact.
#
# Inputs (environment):
#   REPOSITORY   owner/repo. Required.
#   RUN_ID       numeric workflow run id. Required.
#   RUN_ATTEMPT  exact attempt number. Required. GitHub only exposes
#                unambiguous artifacts for the latest attempt; an older attempt
#                is BLOCKED rather than guessed.
#   DEST         output directory. Required.
#   GH_TOKEN     token with actions:read. Required.
#
# Outputs (stdout, also appended to GITHUB_OUTPUT when set):
#   release_bundle_dir, release_bundle_zip, release_bundle_digest,
#   release_evidence_dir, release_evidence_zip, release_evidence_digest,
#   upgrade_evidence_zip, upgrade_evidence_digest (when that artifact exists).
# release-bundle and release-evidence are required; upgrade-evidence is
# optional and its absence is caught by the transactional upgrade gate.
#
# Artifact archives are the independent GitHub-generated SHA evidence; the
# release page checksums are not a trust source.

set -euo pipefail

repository=${REPOSITORY:?REPOSITORY is required}
run_id=${RUN_ID:?RUN_ID is required}
run_attempt=${RUN_ATTEMPT:?RUN_ATTEMPT is required}
dest=${DEST:?DEST is required}
: "${GH_TOKEN:?GH_TOKEN is required}"
for tool in gh python3 sha256sum; do
    command -v "$tool" >/dev/null 2>&1 || {
        printf 'BLOCKED: %s is required\n' "$tool" >&2
        exit 2
    }
done
[[ $run_id =~ ^[1-9][0-9]*$ ]] || {
    printf 'error: RUN_ID is not a positive integer: %s\n' "$run_id" >&2
    exit 1
}
[[ $run_attempt =~ ^[1-9][0-9]*$ ]] || {
    printf 'error: RUN_ATTEMPT is not a positive integer: %s\n' "$run_attempt" >&2
    exit 1
}

mkdir -p "$dest"

latest_attempt=$(gh api "repos/$repository/actions/runs/$run_id" --jq '.run_attempt')
if [[ $latest_attempt != "$run_attempt" ]]; then
    printf 'BLOCKED: run %s is at attempt %s, not requested attempt %s; artifact bytes for an older attempt are ambiguous\n' \
        "$run_id" "$latest_attempt" "$run_attempt" >&2
    exit 2
fi

gh api "repos/$repository/actions/runs/$run_id/attempts/$run_attempt" >"$dest/run.json"
gh api --paginate --slurp \
    "repos/$repository/actions/runs/$run_id/artifacts?per_page=100" \
    >"$dest/artifacts.json"

# The run metadata must describe the exact attempt we are consuming, and that
# attempt must have succeeded. This stops a wrong run id or a failed attempt
# before any bytes are extracted.
python3 - "$dest/run.json" "$run_id" "$run_attempt" <<'PY'
import json
import sys


def blocked(message):
    print(f"BLOCKED: {message}", file=sys.stderr)
    raise SystemExit(2)


path, run_id, attempt = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
run = json.load(open(path, encoding="utf-8"))
if not isinstance(run, dict):
    blocked("run metadata is not an object")
if run.get("id") != run_id:
    blocked(f"run metadata is for id {run.get('id')!r}, not {run_id}")
if run.get("run_attempt") != attempt:
    blocked(f"run metadata is for attempt {run.get('run_attempt')!r}, not {attempt}")
if run.get("status") != "completed" or run.get("conclusion") != "success":
    blocked(
        "promotion needs a completed successful run, got "
        f"{run.get('status')!r}/{run.get('conclusion')!r}"
    )
PY

python3 - "$dest/artifacts.json" "$dest/artifacts.jsonl" <<'PY'
import json
import sys


def blocked(message):
    print(f"BLOCKED: {message}", file=sys.stderr)
    raise SystemExit(2)


source, output = sys.argv[1], sys.argv[2]
data = json.load(open(source, encoding="utf-8"))
if isinstance(data, dict):
    raise SystemExit(
        f"error: artifact query failed: {data.get('message', 'unknown error')}"
    )
if not isinstance(data, list) or not data:
    blocked("artifact query returned no pages")
wanted = {"release-bundle", "release-evidence", "upgrade-evidence"}
required = {"release-bundle", "release-evidence"}
found: dict[str, dict[str, object]] = {}
for page in data:
    if not isinstance(page, dict):
        raise SystemExit("error: artifact page is not an object")
    for artifact in page.get("artifacts", []):
        name = artifact.get("name")
        if name not in wanted:
            continue
        if artifact.get("expired") is True:
            blocked(f"artifact {name} has expired")
        if name in found:
            blocked(
                f"ambiguous duplicate artifact {name}; re-run attempts cannot be promoted"
            )
        found[name] = artifact
missing = required - set(found)
if missing:
    blocked(f"required artifact(s) missing or expired: {sorted(missing)}")
with open(output, "w", encoding="utf-8") as handle:
    for name, artifact in found.items():
        handle.write(
            json.dumps(
                {
                    "name": name,
                    "id": artifact["id"],
                    "digest": artifact.get("digest", ""),
                }
            )
            + "\n"
        )
PY

while IFS= read -r entry; do
    name=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["name"])' "$entry")
    artifact_id=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["id"])' "$entry")
    api_digest=$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["digest"])' "$entry")
    case "$name" in
        release-bundle | release-evidence | upgrade-evidence) ;;
        *) printf 'error: unexpected artifact %s\n' "$name" >&2; exit 1 ;;
    esac
    zip="$dest/$name.zip"
    gh api "repos/$repository/actions/artifacts/$artifact_id/zip" >"$zip"
    actual=$(sha256sum "$zip" | awk '{ print $1 }')
    expected=${api_digest#sha256:}
    if [[ ! $expected =~ ^[0-9a-f]{64}$ ]]; then
        printf 'error: Actions did not report a sha256 digest for artifact %s\n' "$name" >&2
        exit 1
    fi
    if [[ $actual != "$expected" ]]; then
        printf 'error: artifact %s bytes do not match the Actions digest (API %s, bytes %s)\n' \
            "$name" "$expected" "$actual" >&2
        exit 1
    fi
    python3 - "$zip" "$dest/$name" <<'PY'
import pathlib
import sys
import zipfile

archive, output = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
output.mkdir(parents=True, exist_ok=True)
root = output.resolve()
with zipfile.ZipFile(archive) as bundle:
    for info in bundle.infolist():
        if info.is_dir():
            continue
        target = (root / info.filename).resolve()
        if target != root and root not in target.parents:
            raise SystemExit(f"error: artifact member escapes destination: {info.filename}")
        if (info.external_attr >> 16) & 0o170000 == 0o120000:
            raise SystemExit(f"error: artifact member is a symlink: {info.filename}")
    bundle.extractall(root)
PY
    printf '%s_zip=%s\n' "${name//-/_}" "$zip"
    printf '%s_digest=sha256:%s\n' "${name//-/_}" "$actual"
    if [[ $name != upgrade-evidence ]]; then
        printf '%s_dir=%s\n' "${name//-/_}" "$dest/$name"
    fi
done <"$dest/artifacts.jsonl"

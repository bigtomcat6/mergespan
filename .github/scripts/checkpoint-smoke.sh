#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Same-checkpoint restart smoke for a native release binary.
#
# The binary is driven only through its loopback listener with a synthetic,
# correctly signed pull_request webhook. The test makes no GitHub write and
# needs no real App: a broken/fake App key is sufficient because the point is
# the durable SQLite boundary, not a GitHub response.
#
# Steps:
#   1. start the binary on 127.0.0.1 with a temporary data directory;
#   2. deliver a signed PR label webhook;
#   3. require the SQLite delivery receipt and a persisted checkpoint;
#   4. SIGTERM, restart the same binary on the same data directory;
#   5. replay the exact delivery and require one receipt plus a duplicate
#      attempt, proving the original delivery was deduplicated;
#   6. deliver one distinct signed delivery and require it to be processed and
#      to advance the checkpoint, proving the restarted process resumed.
#
# This proves restart/deduplication/continuation, not merge-queue invariants
# I1-I4. Do not report it as I1-I4 evidence. A real previous-version check also
# requires the previous release asset; this script accepts the binary path so
# the next segment can point it at that artifact.
#
# Usage:
#   NATIVE_BIN=target/debug/mergespan .github/scripts/checkpoint-smoke.sh
#   .github/scripts/checkpoint-smoke.sh --binary /path/to/mergespan-linux-amd64
#   # Previous artifact seeds; the RC binary reads the same data directory:
#   .github/scripts/checkpoint-smoke.sh --binary old/mergespan --next-binary rc/mergespan
#
# Environment:
#   NATIVE_BIN  Binary that seeds the checkpoint (same as --binary).
#   NEXT_BIN    Binary that reads it after restart (same as --next-binary).
#               Defaults to NATIVE_BIN.
#   DATA_DIR    Optional existing data directory. By default a temporary one.
#   KEEP_TMP=1  Keep the temporary directory and print its path.

set -euo pipefail

binary=${NATIVE_BIN:-}
next_binary=${NEXT_BIN:-}
data_dir=${DATA_DIR:-}
keep_tmp=${KEEP_TMP:-0}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)
            binary=${2:?--binary needs a path}
            shift 2
            ;;
        --next-binary)
            next_binary=${2:?--next-binary needs a path}
            shift 2
            ;;
        --data-dir)
            data_dir=${2:?--data-dir needs a path}
            shift 2
            ;;
        -h | --help)
            sed -n '2,38p' "$0"
            exit 0
            ;;
        *)
            printf 'error: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
done

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

[[ -n $binary ]] ||
    die "NATIVE_BIN or --binary is required; build it with: cargo build --locked -p mergespan-runtime-native"
[[ -n $next_binary ]] || next_binary=$binary
[[ -x $binary ]] || die "binary is not executable: $binary"
[[ -x $next_binary ]] || die "next binary is not executable: $next_binary"
for tool in python3 curl openssl; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool is required"
done

tmp=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/mergespan-checkpoint.XXXXXX")
service_pid=
listen=
created_data_dir=0

stop_service() {
    [[ -n ${service_pid:-} ]] || return 0
    kill -TERM "$service_pid" 2>/dev/null || true
    for _ in $(seq 1 100); do
        if ! kill -0 "$service_pid" 2>/dev/null; then
            wait "$service_pid" 2>/dev/null || true
            service_pid=
            return 0
        fi
        sleep 0.05
    done
    kill -KILL "$service_pid" 2>/dev/null || true
    wait "$service_pid" 2>/dev/null || true
    service_pid=
}

cleanup() {
    stop_service
    if [[ $keep_tmp == 1 ]]; then
        printf 'kept: %s\n' "$tmp" >&2
    else
        rm -rf "$tmp"
    fi
}
trap cleanup EXIT

pick_port() {
    python3 - <<'PY'
import socket
sock = socket.socket()
sock.bind(("127.0.0.1", 0))
print(sock.getsockname()[1])
sock.close()
PY
}

if [[ -n $data_dir ]]; then
    mkdir -p "$data_dir"
else
    data_dir="$tmp/data"
    mkdir -p "$data_dir"
    created_data_dir=1
fi
port=$(pick_port)
listen="127.0.0.1:$port"

key="$tmp/github-app-private-key"
secret_file="$tmp/webhook-secret"
openssl genrsa -out "$key" 2048 >/dev/null 2>&1 ||
    die "cannot generate the synthetic App key"
python3 - "$secret_file" <<'PY'
import pathlib
import secrets
import sys

pathlib.Path(sys.argv[1]).write_text(secrets.token_hex(32), encoding="utf-8")
PY

write_payload() {
    local out=$1 delivery=$2
    python3 - "$out" "$delivery" <<'PY'
import json
import pathlib
import sys

value = {
    "action": "labeled",
    "pull_request": {
        "number": 7,
        "state": "open",
        "draft": False,
        "merged": False,
        "head": {"sha": "b" * 40, "ref": "topic", "repo": {"id": 123}},
        "base": {"sha": "a" * 40, "ref": "main", "repo": {"id": 123}},
        "labels": [{"name": "queue"}],
        "user": {"login": "alice"},
        "updated_at": "2026-11-28T00:00:00Z",
    },
    "repository": {
        "id": 123,
        "full_name": "acme/demo",
        "name": "demo",
        "owner": {"login": "acme"},
        "default_branch": "main",
        "private": True,
    },
    "installation": {"id": 456},
    "sender": {"login": "alice"},
    "delivery_id": sys.argv[2],
}
pathlib.Path(sys.argv[1]).write_text(
    json.dumps(value, separators=(",", ":")), encoding="utf-8"
)
PY
}

sign_payload() {
    python3 - "$secret_file" "$1" <<'PY'
import hashlib
import hmac
import pathlib
import sys

secret = pathlib.Path(sys.argv[1]).read_bytes()
body = pathlib.Path(sys.argv[2]).read_bytes()
print("sha256=" + hmac.new(secret, body, hashlib.sha256).hexdigest())
PY
}

# Unique per invocation: the same data directory may be reused for a previous
# release's binary, and a fixed ID would look like a replay instead of a new
# delivery.
delivery="checkpoint-smoke-$(date +%s)-$$"
payload="$tmp/pull-request.json"
write_payload "$payload" "$delivery"
signature=$(sign_payload "$payload")

start_service() {
    local log=$1
    local binary=${2:-$binary}
    "$binary" \
        --app-id 42 \
        --data-dir "$data_dir" \
        --listen "$listen" \
        --app-private-key-file "$key" \
        --webhook-secret-file "$secret_file" \
        >"$log" 2>&1 &
    service_pid=$!
    for _ in $(seq 1 200); do
        local code=
        code=$(curl -sS -o /dev/null -w '%{http_code}' "http://$listen/health" 2>/dev/null || true)
        if [[ $code == 200 ]]; then
            return 0
        fi
        if ! kill -0 "$service_pid" 2>/dev/null; then
            sed -n '1,20p' "$log" >&2 || true
            die "service exited before becoming healthy"
        fi
        sleep 0.05
    done
    die "service did not become healthy"
}

send_delivery() {
    local out=$1 delivery=$2 signature=$3 payload=$4
    curl -sS -o "$out" -w '%{http_code}' \
        -X POST "http://$listen/webhook" \
        -H "X-GitHub-Event: pull_request" \
        -H "X-GitHub-Delivery: $delivery" \
        -H "X-Hub-Signature-256: $signature" \
        -H "Content-Type: application/json" \
        --data-binary "@$payload"
}

inspect_sqlite() {
    local phase=$1 id=${2:-$delivery}
    python3 - "$data_dir" "$id" "$phase" <<'PY'
import json
import pathlib
import sqlite3
import sys

data_dir = pathlib.Path(sys.argv[1])
delivery = sys.argv[2]
phase = sys.argv[3]
database = data_dir / "repos" / "repo-123.sqlite3"
if not database.exists():
    print(json.dumps({"ok": False, "error": f"missing {database}"}))
    sys.exit(0)
connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=2)
try:
    receipts = connection.execute(
        "SELECT COUNT(*) FROM delivery_receipts WHERE delivery_id = ?", (delivery,)
    ).fetchone()[0]
    attempts = [
        row[0]
        for row in connection.execute(
            "SELECT result FROM delivery_attempts WHERE delivery_id = ? ORDER BY id",
            (delivery,),
        )
    ]
    row = connection.execute(
        "SELECT generation, state_json FROM repository_state WHERE singleton = 1"
    ).fetchone()
finally:
    connection.close()
state = None
if row is not None:
    generation, state_json = row
    state = json.loads(state_json)
    pending = state.get("pending") or []
    coordinator = state.get("coordinator")
    outbox = (coordinator or {}).get("outbox") or {}
    hints = (coordinator or {}).get("hints") or {}
    persisted = bool(pending) or bool(outbox) or bool(hints) or coordinator is not None
else:
    generation = None
    persisted = False
print(
    json.dumps(
        {
            "ok": receipts == 1 and persisted,
            "phase": phase,
            "receipts": receipts,
            "attempts": attempts,
            "generation": generation,
            "persisted": persisted,
        }
    )
)
PY
}

start_service "$tmp/service-1.log" "$binary"
code=$(send_delivery "$tmp/response-1" "$delivery" "$signature" "$payload")
[[ $code == 202 ]] || die "first delivery returned HTTP $code, expected 202"
first=$(inspect_sqlite first)
python3 - "$first" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
if not value.get("ok"):
    raise SystemExit(f"first delivery did not leave a durable receipt/checkpoint: {value}")
if value["receipts"] != 1:
    raise SystemExit(f"expected one delivery receipt, got {value['receipts']}")
if value["attempts"] != ["processed"]:
    raise SystemExit(f"expected a processed delivery attempt, got {value['attempts']}")
print("ok: first delivery committed a receipt and persisted queue work")
PY
stop_service

start_service "$tmp/service-2.log" "$next_binary"
second=$(inspect_sqlite restart)
python3 - "$second" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
if not value.get("ok"):
    raise SystemExit(f"restart did not recover the persisted checkpoint: {value}")
if value["receipts"] != 1:
    raise SystemExit(f"restart changed the receipt count: {value}")
print("ok: restart kept the original receipt and persisted queue work")
PY
code=$(send_delivery "$tmp/response-2" "$delivery" "$signature" "$payload")
[[ $code == 202 ]] || die "duplicate delivery returned HTTP $code, expected 202"
after=$(inspect_sqlite duplicate)
python3 - "$after" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
if value["receipts"] != 1:
    raise SystemExit(f"duplicate delivery created a second receipt: {value}")
attempts = value["attempts"]
if "duplicate" not in attempts:
    raise SystemExit(f"duplicate delivery was not recorded as a duplicate attempt: {attempts}")
print("ok: exact delivery replay was deduplicated without a second receipt")
PY

# Continuation: after restart, a distinct verified delivery must still be
# accepted and checkpointed. Deduplication alone would also pass if the
# restarted process had silently stopped processing new hints.
continued_delivery="$delivery-next"
continuation_payload="$tmp/pull-request-next.json"
write_payload "$continuation_payload" "$continued_delivery"
continuation_signature=$(sign_payload "$continuation_payload")
code=$(send_delivery "$tmp/response-3" "$continued_delivery" "$continuation_signature" "$continuation_payload")
[[ $code == 202 ]] || die "post-restart delivery returned HTTP $code, expected 202"
continued=$(inspect_sqlite continued "$continued_delivery")
python3 - "$continued" "$after" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
before = json.loads(sys.argv[2])
if value["receipts"] != 1:
    raise SystemExit(f"post-restart delivery did not commit exactly one receipt: {value}")
if value["attempts"] != ["processed"]:
    raise SystemExit(f"post-restart delivery was not processed: {value}")
if value["generation"] is None or before["generation"] is None:
    raise SystemExit(f"missing checkpoint generation: {value}")
if value["generation"] <= before["generation"]:
    raise SystemExit(
        "post-restart delivery did not advance the checkpoint: "
        f"{before['generation']} -> {value['generation']}"
    )
print("ok: restarted binary resumed and checkpointed a new verified delivery")
PY
stop_service

printf 'checkpoint restart smoke passed: seed=%s next=%s\n' "$binary" "$next_binary"
printf 'not covered: merge-queue invariants I1-I4; report them separately\n'
if [[ $created_data_dir == 0 ]]; then
    printf 'data directory left in place: %s\n' "$data_dir"
fi

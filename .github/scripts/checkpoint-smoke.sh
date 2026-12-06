#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
#
# Same-checkpoint restart smoke for a native release binary.
#
# The binary is driven only through its loopback listener with a synthetic,
# correctly signed pull_request webhook. The App key is fake: no live App,
# hidden TLS trust, proxy override or insecure flag exists in the production
# binary. Any outbound attempt is pinned to https://api.github.com and fails
# authentication. The test therefore proves durable admission and real alarm
# retry progress, never an external merge. It makes no GitHub write.
#
# Steps (old→new continuation):
#   1. start the OLD binary (for example the published v0.1.0) on 127.0.0.1
#      with a temporary data directory;
#   2. deliver a signed PR #7 label "queue" webhook;
#   3. require persisted identity and pending work, and capture the legacy
#      receipt/attempt proof exactly as the OLD writer left it;
#   4. SIGTERM, restart the NEW binary on the SAME data directory;
#   5. replay the EXACT delivery and require NO second operation
#      (legacy evidence, pending work and coordinator preserved);
#   6. deliver one DISTINCT actionable input (PR #8 label "queue")
#      and require its pending work to be checkpointed and generation to advance,
#      without any new generic `processed` receipt/attempt (post #14).
#
# Candidate→candidate restart case (seed = next = same binary):
#   Runs the same sequence but without legacy evidence. The first delivery
#   produces no `delivery_receipts`/`delivery_attempts` rows (write-budget
#   format). The test still validates restart deduplication and continuation.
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
#   NEXT_BIN    Binary that reopens it after restart (same as --next-binary).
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
            sed -n '2,58p' "$0"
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
    local out=$1 delivery=$2 pr_number=$3
    python3 - "$out" "$delivery" "$pr_number" <<'PY'
import json
import pathlib
import sys

pr_number = int(sys.argv[3])
value = {
    "action": "labeled",
    "pull_request": {
        "number": pr_number,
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
write_payload "$payload" "$delivery" 7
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

# Wait until the persisted queue records an actual alarm attempt and the
# resulting checkpoint has settled. A retry/failure budget advanced by an
# invalid App credential is real work: the restarted runtime is doing more
# than reopening the file. Without that evidence this test fails closed
# instead of letting a background slice race the replay assertion.
wait_for_alarm_progress() {
    python3 - "$data_dir" <<'PY'
import json
import pathlib
import sqlite3
import sys
import time

database = pathlib.Path(sys.argv[1]) / "repos" / "repo-123.sqlite3"
last = None
stable = 0
for _ in range(200):
    try:
        connection = sqlite3.connect(f"file:{database}?mode=ro", uri=True, timeout=2)
        try:
            row = connection.execute(
                "SELECT generation, state_json FROM repository_state WHERE singleton = 1"
            ).fetchone()
        finally:
            connection.close()
    except sqlite3.Error:
        row = None
    if row is None:
        last = None
        stable = 0
        time.sleep(0.1)
        continue
    generation, state_json = row
    state = json.loads(state_json)
    attempted = bool(state.get("retry_at")) or bool(state.get("failures"))
    token = (generation, state_json)
    if not attempted:
        last = None
        stable = 0
    elif token == last:
        stable += 1
    else:
        stable = 0
        last = token
    if attempted and stable >= 3:
        print(f"alarm progressed: generation={generation} retry_at={state.get('retry_at', 0)} failures={state.get('failures', 0)}")
        sys.exit(0)
    time.sleep(0.1)
raise SystemExit("alarm did not attempt the persisted pending work within 20s")
PY
}

inspect_sqlite() {
    local phase=$1 id=${2:-$delivery}
    python3 - "$data_dir" "$id" "$phase" <<'PY'
import json
import hashlib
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
state_json = None
generation = None
persisted = False
pending = []
pending_numbers = []
retry_at = 0
failures = 0
coordinator = None
outbox_len = 0
hints_keys = []
if row is not None:
    generation, state_json = row
    state = json.loads(state_json)
    pending = state.get("pending") or []
    coordinator = state.get("coordinator")
    outbox = (coordinator or {}).get("outbox") or {}
    hints = (coordinator or {}).get("hints") or {}
    hints_keys = list(hints.keys())[:10]
    outbox_len = len(outbox)
    retry_at = state.get("retry_at", 0)
    failures = state.get("failures", 0)
    persisted = bool(pending) or bool(outbox) or bool(hints) or coordinator is not None
    # Extract PR numbers from pending signals
    for sig in pending:
        if isinstance(sig, dict):
            if "Pull" in sig:
                pending_numbers.append(sig["Pull"])
            elif "PullLabel" in sig:
                pl = sig["PullLabel"]
                if isinstance(pl, dict) and "number" in pl:
                    pending_numbers.append(pl["number"])
state_sha256 = hashlib.sha256(state_json.encode()).hexdigest() if state_json else ""
legacy_evidence = receipts == 1 and attempts == ["processed"]
print(
    json.dumps(
        {
            "ok": persisted,
            "phase": phase,
            "receipts": receipts,
            "attempts": attempts,
            "legacy_evidence": legacy_evidence,
            "generation": generation,
            "state_json": state_json,
            "state_sha256": state_sha256,
            "pending": pending,
            "pending_numbers": pending_numbers,
            "retry_at": retry_at,
            "failures": failures,
            "coordinator": coordinator,
            "outbox_len": outbox_len,
            "hints_keys": hints_keys,
        }
    )
)
PY
}

# ===== Phase 1: Seed with OLD binary =====
start_service "$tmp/service-seed.log" "$binary"
code=$(send_delivery "$tmp/response-seed" "$delivery" "$signature" "$payload")
[[ $code == 202 ]] || die "seed delivery returned HTTP $code, expected 202"
seed=$(inspect_sqlite seed)
python3 - "$seed" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
if not value.get("ok"):
    raise SystemExit(f"seed delivery did not leave a durable checkpoint: {value}")
if value["generation"] is None:
    raise SystemExit(f"seed checkpoint missing generation: {value}")
if value["legacy_evidence"]:
    if value["receipts"] != 1:
        raise SystemExit(f"old writer legacy: expected one delivery receipt, got {value['receipts']}")
    if value["attempts"] != ["processed"]:
        raise SystemExit(f"old writer legacy: expected a processed delivery attempt, got {value['attempts']}")
    print("ok: old writer left legacy receipt + processed attempt")
else:
    # write-budget seed: no receipts/attempts, but state persisted
    if value["receipts"] != 0:
        raise SystemExit(f"write-budget seed: expected zero receipts, got {value['receipts']}")
    if value["attempts"]:
        raise SystemExit(f"write-budget seed: expected zero attempts, got {value['attempts']}")
    print("ok: write-budget seed persisted checkpoint without legacy rows")
print(f"  generation={value['generation']} pending={value['pending_numbers']} state_sha={value['state_sha256'][:16]}")
PY
LEGACY_EVIDENCE=$(python3 -c "import json,sys; v=json.loads(sys.argv[1]); print(1 if v['legacy_evidence'] else 0)" "$seed")
stop_service

# ===== Phase 2: Restart with NEXT binary =====
start_service "$tmp/service-restart.log" "$next_binary"
wait_for_alarm_progress
restart=$(inspect_sqlite restart)
python3 - "$restart" "$seed" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
seed = json.loads(sys.argv[2])
if not value.get("ok"):
    raise SystemExit(f"restart did not recover the persisted checkpoint: {value}")
if seed["retry_at"] == 0 and seed["failures"] == 0:
    if value["retry_at"] == 0 and value["failures"] == 0:
        raise SystemExit(
            "restarted runtime did not attempt the pending work; only the file was reopened"
        )
    print("next runtime attempted the persisted pending work")
else:
    print("old writer had already scheduled the retry; restart preserved its alarm state")
if value["receipts"] != seed["receipts"]:
    raise SystemExit(f"restart changed receipt count: {seed['receipts']} -> {value['receipts']}")
if value["attempts"] != seed["attempts"]:
    raise SystemExit(f"restart changed attempts: {seed['attempts']} -> {value['attempts']}")
if value["pending_numbers"] != seed["pending_numbers"]:
    raise SystemExit(f"restart changed pending: {seed['pending_numbers']} -> {value['pending_numbers']}")
if value["generation"] is None or seed["generation"] is None or value["generation"] < seed["generation"]:
    raise SystemExit(f"restart regressed generation: {seed['generation']} -> {value['generation']}")
before_state = json.loads(seed["state_json"])
after_state = json.loads(value["state_json"])
if before_state.get("identity") != after_state.get("identity"):
    raise SystemExit("restart changed the persisted repository identity")
if before_state.get("pending") != after_state.get("pending"):
    raise SystemExit("restart changed persisted pending signals")
if before_state.get("coordinator") != after_state.get("coordinator"):
    raise SystemExit("restart changed the persisted coordinator")
# A real alarm slice may legitimately update only its retry/failure budget
# while the process is alive. Reopening the database must not rewrite any
# other durable field, and must never replace the fixture.
changed = {
    key
    for key in set(before_state) | set(after_state)
    if before_state.get(key) != after_state.get(key)
}
allowed = {
    "retry_at",
    "failures",
    "uninstalled_failures",
    "lifecycle_generation",
    "write_budget",
}
if changed - allowed:
    raise SystemExit(f"restart rewrote durable state outside the alarm budget: {sorted(changed)}")
print("ok: restart kept legacy evidence, identity, pending work and coordinator unchanged")
if changed:
    print(f"  alarm-only state keys updated during restart: {sorted(changed)}")
print(f"  generation={value['generation']} pending={value['pending_numbers']} state_sha={value['state_sha256'][:16]}")
PY

# ===== Phase 3: Replay EXACT original delivery (no second operation) =====
code=$(send_delivery "$tmp/response-replay" "$delivery" "$signature" "$payload")
[[ $code == 202 ]] || die "replay delivery returned HTTP $code, expected 202"
replay=$(inspect_sqlite replay "$delivery")
python3 - "$replay" "$restart" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
before = json.loads(sys.argv[2])
# A legacy receipt means the restarted writer may append one `duplicate`
# diagnostic row. That is dedupe evidence, not a second operation. Any other
# extra result, and any new receipt, would mean the delivery ran twice.
if value["receipts"] != before["receipts"]:
    raise SystemExit(f"replay created new receipt: {before['receipts']} -> {value['receipts']}")
prefix = len(before["attempts"])
if value["attempts"][:prefix] != before["attempts"]:
    raise SystemExit(f"replay changed the legacy attempt prefix: {before['attempts']} -> {value['attempts']}")
extra = value["attempts"][prefix:]
if any(result != "duplicate" for result in extra):
    raise SystemExit(f"replay appended a non-dedupe attempt: {extra}")
before_state = json.loads(before["state_json"])
after_state = json.loads(value["state_json"])
if before_state.get("identity") != after_state.get("identity"):
    raise SystemExit("replay changed the persisted repository identity")
if before_state.get("pending") != after_state.get("pending"):
    raise SystemExit("replay changed persisted pending signals")
if before_state.get("coordinator") != after_state.get("coordinator"):
    raise SystemExit("replay changed the persisted coordinator")
changed = {
    key
    for key in set(before_state) | set(after_state)
    if before_state.get(key) != after_state.get(key)
}
allowed = {
    "retry_at",
    "failures",
    "uninstalled_failures",
    "lifecycle_generation",
    "write_budget",
}
if changed - allowed:
    raise SystemExit(f"replay rewrote durable state outside the alarm budget: {sorted(changed)}")
if value["pending_numbers"] != before["pending_numbers"]:
    raise SystemExit(f"replay changed pending: {before['pending_numbers']} -> {value['pending_numbers']}")
if value["generation"] is None or before["generation"] is None or value["generation"] < before["generation"]:
    raise SystemExit(f"replay regressed generation: {before['generation']} -> {value['generation']}")
# The replay must not be the writer behind a new checkpoint generation. A
# background alarm may already have settle-write before we read `before`; it
# must not advance again unless it is the one observed alarm attempt.
if value["generation"] > before["generation"]:
    print(f"  note: generation advanced {before['generation']} -> {value['generation']} by an alarm retry, not by the replay")
print("ok: exact delivery replay deduplicated with NO second operation")
if extra:
    print(f"  legacy dedupe diagnostic preserved: {before['attempts']} -> {value['attempts']}")
else:
    print(f"  legacy evidence unchanged: {value['attempts']}")
if changed:
    print(f"  alarm-only state keys updated during replay: {sorted(changed)}")
print(f"  generation={value['generation']} pending={value['pending_numbers']} state_sha={value['state_sha256'][:16]}")
PY

# ===== Phase 4: Distinct actionable input (PR #8 queue label) =====
continued_delivery="$delivery-next-pr8"
continuation_payload="$tmp/pull-request-8.json"
write_payload "$continuation_payload" "$continued_delivery" 8
continuation_signature=$(sign_payload "$continuation_payload")
code=$(send_delivery "$tmp/response-continue" "$continued_delivery" "$continuation_signature" "$continuation_payload")
[[ $code == 202 ]] || die "post-restart distinct delivery returned HTTP $code, expected 202"
continued=$(inspect_sqlite continued "$continued_delivery")
original_after=$(inspect_sqlite original-after "$delivery")
python3 - "$continued" "$original_after" "$replay" "$LEGACY_EVIDENCE" <<'PY'
import json
import sys
value = json.loads(sys.argv[1])
original = json.loads(sys.argv[2])
before = json.loads(sys.argv[3])
legacy = sys.argv[4] == "1"
# No new generic receipt/attempt for the distinct delivery (post #14).
if value["receipts"] != 0:
    raise SystemExit(f"distinct delivery created a generic receipt: {value['receipts']}")
if value["attempts"]:
    raise SystemExit(f"distinct delivery created a generic attempt: {value['attempts']}")
# The original evidence must still be there, and a legacy receipt may gain at
# most a dedupe diagnostic. No new processed row is required.
if legacy:
    if original["receipts"] != 1:
        raise SystemExit(f"original legacy receipt disappeared: {original['receipts']}")
    prefix = len(before["attempts"])
    if original["attempts"][:prefix] != before["attempts"]:
        raise SystemExit(
            f"original legacy attempts changed: {before['attempts']} -> {original['attempts']}"
        )
    if any(result != "duplicate" for result in original["attempts"][prefix:]):
        raise SystemExit(f"original delivery gained a non-dedupe attempt: {original['attempts']}")
else:
    if original["receipts"] != 0 or original["attempts"]:
        raise SystemExit(f"write-budget seed gained legacy rows: {original}")
# Generation must advance.
if value["generation"] is None or before["generation"] is None:
    raise SystemExit(f"missing checkpoint generation: {value}")
if value["generation"] <= before["generation"]:
    raise SystemExit(
        f"distinct delivery did not advance checkpoint: "
        f"{before['generation']} -> {value['generation']}"
    )
# Pending must now include PR #8 and keep PR #7.
if 8 not in value["pending_numbers"]:
    raise SystemExit(f"distinct PR #8 not reflected in pending: {value['pending_numbers']}")
if 7 not in value["pending_numbers"]:
    raise SystemExit(f"original PR #7 lost from pending: {value['pending_numbers']}")
print("ok: restarted binary resumed and checkpointed distinct actionable input")
print(f"  generation={value['generation']} pending={value['pending_numbers']} state_sha={value['state_sha256'][:16]}")
print(f"  distinct delivery receipts={value['receipts']} attempts={value['attempts']} (post #14: none required)")
print(f"  original receipts={original['receipts']} attempts={original['attempts']}")
PY

stop_service

printf 'checkpoint restart smoke passed: seed=%s next=%s\n' "$binary" "$next_binary"
if [[ $LEGACY_EVIDENCE -eq 1 ]]; then
    printf 'legacy evidence captured: old writer receipt+attempt preserved through restart and continuation\n'
else
    printf 'write-budget seed: no legacy rows; continuation advanced checkpoint via state only\n'
fi
printf 'not covered: merge-queue invariants I1-I4; report them separately\n'
if [[ $created_data_dir == 0 ]]; then
    printf 'data directory left in place: %s\n' "$data_dir"
fi
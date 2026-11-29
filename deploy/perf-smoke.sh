#!/usr/bin/env bash
# SPDX-License-Identifier: 0BSD
#
# Cooperative native-runtime smoke/perf invocation for a separate Linux host.
#
# This script publishes nothing and needs no repository secrets:
#   * it uses a throwaway data directory,
#   * generates a synthetic local RSA key and webhook secret,
#   * starts the prebuilt static binary with those credentials,
#   * reports idle RSS, `/health` latency and a signed-webhook latency sample,
#   * shuts down with SIGTERM and measures drain time.
#
# Usage:
#   deploy/perf-smoke.sh /path/to/mergespan-linux-amd64 [samples]
#
# The GitHub API is never contacted: the process has no repository identity
# until a webhook arrives, and this script sends the same delivery id twice so
# the second is deduplicated before any outbound work would be scheduled.

set -euo pipefail

BINARY="${1:?usage: perf-smoke.sh <binary> [samples]}"
SAMPLES="${2:-20}"
PORT="${MERGESPAN_PERF_PORT:-18080}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/mergespan-perf.XXXXXX")"
DATA="$WORK/data"
CREDS="$WORK/creds"
mkdir -p "$DATA" "$CREDS"

cleanup() {
  if [ -n "${PID:-}" ] && kill -0 "$PID" 2>/dev/null; then
    kill -TERM "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

if command -v openssl >/dev/null 2>&1; then
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$CREDS/key.pem" 2>/dev/null
else
  echo "openssl is required to generate the synthetic key" >&2
  exit 1
fi
printf 'perf-smoke-synthetic-secret\n' > "$CREDS/secret"

"$BINARY" \
  --app-id 424242 \
  --data-dir "$DATA" \
  --listen "127.0.0.1:$PORT" \
  --app-private-key-file "$CREDS/key.pem" \
  --webhook-secret-file "$CREDS/secret" \
  > "$WORK/stdout.jsonl" 2> "$WORK/stderr.log" &
PID=$!

for _ in $(seq 1 100); do
  if curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then
    break
  fi
  sleep 0.05
done
curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null

RSS_KB="$(ps -o rss= -p "$PID" | tr -d ' ')"
echo "idle_rss_kb=$RSS_KB"
echo "source_revision=${MERGESPAN_REVISION:-unknown}"
echo "binary_bytes=$(stat -c%s "$BINARY" 2>/dev/null || stat -f%z "$BINARY")"
echo "binary_sha256=$(sha256sum "$BINARY" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 "$BINARY" | cut -d' ' -f1)"

percentiles() {
  sort -n "$1" | awk -v scale=1000000 '{
    a[NR]=$1
  } END {
    mean=0; for (i=1;i<=NR;i++) mean+=a[i];
    printf "mean_us=%.0f p95_us=%.0f max_us=%.0f\n", (mean/NR)*scale, a[int(NR*0.95 + 0.999)]*scale, a[NR]*scale
  }'
}

# Warm-up: the first delivery for a repository creates its WAL database and
# durable snapshot. Measure steady state, not schema creation.
WARM_BODY='{"action":"labeled","pull_request":{"number":8,"state":"open","draft":false,"merged":false,"head":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","ref":"warm","repo":{"id":1}},"base":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","ref":"main","repo":{"id":1}},"labels":[{"name":"queue"}]},"repository":{"id":1,"full_name":"perf/smoke","name":"smoke","owner":{"login":"perf"},"default_branch":"main","private":true},"installation":{"id":2}}'
WARM_SIG="sha256=$(printf '%s' "$WARM_BODY" | openssl dgst -sha256 -hmac "perf-smoke-synthetic-secret" -hex | sed 's/^.* //')"
for _ in 1 2 3; do
  curl -fsS -o /dev/null \
    -X POST "http://127.0.0.1:$PORT/webhook" \
    -H "x-hub-signature-256: $WARM_SIG" \
    -H "x-github-event: pull_request" \
    -H "x-github-delivery: perf-smoke-warmup" \
    -H 'content-type: application/json' \
    --data-binary "$WARM_BODY"
done
for _ in 1 2 3; do
  curl -fsS -o /dev/null "http://127.0.0.1:$PORT/health"
done

# `/health` latency, in microseconds.
for _ in $(seq 1 "$SAMPLES"); do
  curl -fsS -o /dev/null -w '%{time_total}\n' "http://127.0.0.1:$PORT/health"
done > "$WORK/health.times"
echo "health $(percentiles "$WORK/health.times")"

# Signed webhook latency. The payload mirrors a queue-label delivery; the
# fixed delivery id makes every later sample a durable duplicate, so at most
# the first accepted delivery can arm an outbound GitHub call (which fails
# harmlessly with the synthetic App ID).
BODY='{"action":"labeled","pull_request":{"number":9,"state":"open","draft":false,"merged":false,"head":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","ref":"perf","repo":{"id":1}},"base":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","ref":"main","repo":{"id":1}},"labels":[{"name":"queue"}]},"repository":{"id":1,"full_name":"perf/smoke","name":"smoke","owner":{"login":"perf"},"default_branch":"main","private":true},"installation":{"id":2}}'
SIGNATURE="sha256=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac "perf-smoke-synthetic-secret" -hex | sed 's/^.* //')"

for _ in $(seq 1 "$SAMPLES"); do
  curl -fsS -o /dev/null -w '%{time_total}\n' \
    -X POST "http://127.0.0.1:$PORT/webhook" \
    -H "x-hub-signature-256: $SIGNATURE" \
    -H "x-github-event: pull_request" \
    -H "x-github-delivery: perf-smoke-fixed" \
    -H 'content-type: application/json' \
    --data-binary "$BODY"
done > "$WORK/webhook.times"
echo "webhook $(percentiles "$WORK/webhook.times")"

start_ms="$(date +%s%3N)"
kill -TERM "$PID"
wait "$PID"
end_ms="$(date +%s%3N)"
echo "sigterm_drain_ms=$((end_ms - start_ms))"
db="$(find "$DATA" -type f -name '*.sqlite3' | head -1)"
if [ -n "$db" ]; then
  echo "sqlite_path=$db"
  echo "sqlite_bytes=$(stat -c%s "$db" 2>/dev/null || stat -f%z "$db")"
fi
echo "stdout_lines=$(wc -l < "$WORK/stdout.jsonl" | tr -d ' ')"
grep -c 'BEGIN' "$WORK/stdout.jsonl" >/dev/null 2>&1 && echo "WARNING: stdout contains PEM material" || true
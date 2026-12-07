#!/usr/bin/env bash
# evald backup/restore drill.
#
# A backup nobody has restored is a cron job producing files. This script performs the
# documented recovery end to end and asserts the property that actually matters:
#
#   A restore loses nothing that was ACK'd before the backup point.
#
# That is the durability claim (the WAL fsync is the ACK boundary) extended across a
# backup. It is deliberately stronger than "the process starts": a restored store that
# comes up and is quietly short a few thousand spans is the failure this exists to catch.
# The metrics store rides along: a minute of vLLM metrics taken before the backup, closed by
# the clean stop that precedes it, must come back row for row.
#
# It drills the documented procedure itself — docs/OPERATIONS.md § Backup & restore — not
# a parallel path. A drill that exercises its own special-case code is testing the drill.
#
# Usage:
#   ops/restore-drill.sh [path/to/evald]        # default: target/debug/evald
#
# Exit 0 = the drill passed and printed measured RTO. Non-zero = a real finding.

set -euo pipefail

BIN="${1:-target/debug/evald}"
SPANS_BEFORE="${SPANS_BEFORE:-2000}"   # ACK'd before the backup — these MUST survive
SPANS_AFTER="${SPANS_AFTER:-500}"      # ACK'd after it — these are the expected RPO loss

[ -x "$BIN" ] || { echo "no evald binary at $BIN (cargo build --bin evald)" >&2; exit 2; }
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

WORK="$(mktemp -d)"; DATA="$WORK/data"; BACKUP="$WORK/backup"
trap 'kill -9 "${SRV:-}" 2>/dev/null || true; rm -rf "$WORK"' EXIT

# An ephemeral port, and gRPC off: the drill must not collide with a real evald, or with
# another drill on the same box.
PORT="$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')"

# Every EVALD_* in the caller's environment, as `env -u` arguments.
#
# The drill starts a server from the flags below and then asserts what a restore loses. An
# inherited EVALD_* silently changes that server — EVALD_AUTH_TOKEN makes every ingest below
# a 401, so the drill would "pass" having stored nothing; EVALD_DATA_DIR points it at another
# store entirely — and the drill would be measuring something other than what it reports.
# Same class of bug as tests/crash_recovery.rs, which clears these for the same reason.
EVALD_ENV_RESET=()
while IFS= read -r k; do
  EVALD_ENV_RESET+=(-u "$k")
done < <(env | sed -n 's/^\(EVALD_[A-Za-z0-9_]*\)=.*/\1/p')
if [ "${#EVALD_ENV_RESET[@]}" -gt 0 ]; then
  echo "note: clearing ${EVALD_ENV_RESET[*]} from the drill server's environment"
fi

start() {
  env ${EVALD_ENV_RESET[@]+"${EVALD_ENV_RESET[@]}"} \
      "$BIN" serve --otlp-http "127.0.0.1:$PORT" --otlp-grpc "" --data-dir "$DATA" \
      --seal-threshold 500 --compact-interval-secs 1 >"$WORK/serve.log" 2>&1 &
  SRV=$!
  for _ in $(seq 1 120); do
    curl -sf "http://127.0.0.1:$PORT/readyz" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  echo "server never became ready; log:" >&2; tail -20 "$WORK/serve.log" >&2; exit 1
}

stop() { kill "${SRV:-}" 2>/dev/null || true; wait "${SRV:-}" 2>/dev/null || true; SRV=; }

# Ingest `n` spans with ids offset by `base`, counting only confirmed 200s — an ACK means
# WAL-fsynced, which is exactly the set the restore must not lose.
ingest() {
  local base="$1" n="$2"
  python3 - "$PORT" "$base" "$n" <<'PY'
import json, sys, urllib.request
port, base, n = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
acked = 0
for i in range(base, base + n):
    body = json.dumps({"resourceSpans":[{"scopeSpans":[{"spans":[{
        "traceId": f"{i:032x}", "spanId": f"{i:016x}", "name": "s", "kind": 1,
        "startTimeUnixNano": "1700000000000000000",
        "endTimeUnixNano": "1700000000500000000"}]}]}]}).encode()
    req = urllib.request.Request(f"http://127.0.0.1:{port}/v1/traces", body,
                                 {"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            if r.status == 200:
                acked += 1
    except Exception:
        pass   # a shed (429) or error is not an ACK, so it is simply not counted
print(acked)
PY
}

# Post one export of vLLM metrics stamped a second ago: a gauge and a counter. Prints the HTTP
# status. The clean stop that follows closes their minute into a block.
ingest_metrics() {
  python3 - "$PORT" <<'PY'
import json, sys, time, urllib.request
port = int(sys.argv[1])
now = str(time.time_ns() - 1_000_000_000)
point = lambda v: {"timeUnixNano": now, "asDouble": v,
                   "attributes": [{"key": "model_name", "value": {"stringValue": "drill"}}]}
body = json.dumps({"resourceMetrics": [{
    "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "vllm"}}]},
    "scopeMetrics": [{"metrics": [
        {"name": "vllm:num_requests_running", "gauge": {"dataPoints": [point(3)]}},
        {"name": "vllm:kv_cache_usage_perc", "gauge": {"dataPoints": [point(0.4)]}}]}]}]}).encode()
req = urllib.request.Request(f"http://127.0.0.1:{port}/v1/metrics", body,
                             {"Content-Type": "application/json"})
with urllib.request.urlopen(req, timeout=10) as r:
    print(r.status)
PY
}

count_metrics() {
  "$BIN" query "SELECT COUNT(*) AS n FROM metrics" --data-dir "$DATA" 2>/dev/null \
    | python3 -c "import json,sys; print(json.load(sys.stdin)[0]['n'])"
}

count_spans() {
  # `evald query` prints a bare JSON array of rows on stdout; its tracing goes to stderr.
  "$BIN" query "SELECT COUNT(DISTINCT span_id) AS n FROM spans" --data-dir "$DATA" 2>/dev/null \
    | python3 -c "import json,sys; print(json.load(sys.stdin)[0]['n'])"
}

echo "== evald restore drill =="
echo "binary:   $BIN"
echo "workdir:  $WORK"

# ---- 1. Ingest, then back up the documented way -------------------------------------
start
ACKED_BEFORE="$(ingest 1 "$SPANS_BEFORE")"
echo "ingested: $ACKED_BEFORE spans ACK'd before the backup"
[ "$ACKED_BEFORE" -gt 0 ] || { echo "nothing was ACK'd — the drill proves nothing" >&2; exit 1; }
[ "$(ingest_metrics)" = "200" ] || { echo "the metrics export was not ACK'd" >&2; exit 1; }

# Cold backup: OPERATIONS.md's option 1, `evald backup`. It refuses a store a running evald
# holds, so first prove that, then stop: stopping is what makes it consistent.
if "$BIN" backup --data-dir "$DATA" --to "$WORK/refused" >/dev/null 2>"$WORK/refused.err"; then
  echo "FAIL: evald backup copied a store a running evald holds" >&2; exit 1
fi
grep -q "a running evald holds the store" "$WORK/refused.err" \
  || { echo "FAIL: evald backup refused a held store, but not for holding it:" >&2; cat "$WORK/refused.err" >&2; exit 1; }
stop
METRICS_BEFORE="$(count_metrics)"
echo "metrics:  $METRICS_BEFORE row(s) in closed minutes at the backup"
[ "$METRICS_BEFORE" -gt 0 ] || { echo "FAIL: the clean stop closed no metrics minute" >&2; exit 1; }
BACKUP_START=$(date +%s.%N)
"$BIN" backup --data-dir "$DATA" --to "$BACKUP"
BACKUP_SECS=$(python3 -c "print(f'{$(date +%s.%N) - $BACKUP_START:.2f}')")
BACKUP_BYTES=$(du -sb "$BACKUP" | cut -f1)
echo "backup:   $BACKUP_BYTES bytes in ${BACKUP_SECS}s (evald backup)"

# ---- 2. Keep serving, so there is real post-backup data to lose ----------------------
start
ACKED_AFTER="$(ingest 1000000 "$SPANS_AFTER")"
echo "post-backup: $ACKED_AFTER spans ACK'd after the backup (expected RPO loss)"
stop
LIVE_TOTAL="$(count_spans)"
echo "live store before loss: $LIVE_TOTAL spans"

# ---- 3. Lose the data dir, restore, recover -----------------------------------------
rm -rf "$DATA"
RESTORE_START=$(date +%s.%N)
# Checks every file against the backup's manifest, writes the store, and opens it.
"$BIN" restore --from "$BACKUP" --data-dir "$DATA"
start                      # readiness is the end of recovery: WAL replay + orphan sweep
RTO_SECS=$(python3 -c "print(f'{$(date +%s.%N) - $RESTORE_START:.2f}')")
stop

RECOVERED="$(count_spans)"
echo "recovered: $RECOVERED spans"
METRICS_RECOVERED="$(count_metrics)"
echo "recovered: $METRICS_RECOVERED metric row(s)"

# ---- 4. Assert the property ----------------------------------------------------------
fail=0
if [ "$RECOVERED" -lt "$ACKED_BEFORE" ]; then
  echo "FAIL: $((ACKED_BEFORE - RECOVERED)) span(s) ACK'd BEFORE the backup did not survive the restore." >&2
  echo "      That is data loss inside the backup point, not an RPO window." >&2
  fail=1
fi
if [ "$RECOVERED" -gt "$LIVE_TOTAL" ]; then
  echo "FAIL: recovered ($RECOVERED) exceeds what the live store held ($LIVE_TOTAL) — spans were duplicated." >&2
  fail=1
fi
if [ "$METRICS_RECOVERED" -ne "$METRICS_BEFORE" ]; then
  echo "FAIL: the backup held $METRICS_BEFORE metric row(s); the restore has $METRICS_RECOVERED." >&2
  fail=1
fi
LOST=$((LIVE_TOTAL - RECOVERED))

cat <<EOF

== result ==
ACK'd before backup : $ACKED_BEFORE   (must all survive)
recovered           : $RECOVERED
lost                : $LOST   (post-backup writes — the RPO window, = backup age)
metric rows         : $METRICS_RECOVERED of $METRICS_BEFORE   (must all survive)
backup              : $BACKUP_BYTES bytes, ${BACKUP_SECS}s
RTO                 : ${RTO_SECS}s   (evald restore + open + WAL replay, to /readyz)
EOF

[ "$fail" -eq 0 ] || exit 1
echo
echo "PASS — nothing ACK'd before the backup was lost; loss is bounded by backup age."

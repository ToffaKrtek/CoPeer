#!/usr/bin/env bash
# Two-process real iroh QUIC network test (task 7.2), no UI.
#
# Two `copeer` headless CLI processes (COPEER_HEADLESS=1) on --no-mdns.
# A keeps one endpoint alive and reads the line protocol from COPEER_COMMANDS file
# (append-friendly so the script can sequence commands over time); B dials A with
# `--connect <id@host:port>` taken from A's `headless: endpoint ...` line.
# Flow:
#   1. A binds (endpoint line), creates session (sid line).
#   2. B1 joins sid, prints session_text (empty right after join).
#   3. A appends `insert sid 0 hi from a` — the real descriptor wire path
#      (apply_local_document_op -> op_json + Loro bytes onto the topic).
#   4. B2 re-joins (fresh manager) and must converge (topic snapshot relay over the
#      QUIC link) to the SAME text AND the SAME html export as A.
# Every CLI output line is prefixed `headless:`; the script asserts all of them.
#
# Exit 0 only if every assertion holds. Honest headless failure (no QUIC dial, no
# convergence within the poll window) = FAIL — the gap unit tests cannot cover.
set -euo pipefail

BIN="${COPEER_BIN:-./target/debug/copeer}"
POLL_TIMEOUT="${COPEER_TWO_NET_TIMEOUT:-12}"
TMP="${COPEER_TWO_NET_TMP:-$(mktemp -d)}"
A_LOG="$TMP/a.log"; B_LOG="$TMP/b.log"
A_DATA="$TMP/a-data"; B_DATA="$TMP/b-data"; CMDS="$TMP/a.cmds"
mkdir -p "$A_DATA" "$B_DATA"
: > "$CMDS"
A_PID=""
cleanup() { kill $A_PID 2>/dev/null || true; }
trap cleanup EXIT

die() { echo "two-process-net: FAIL $*"; exit 1; }

wait_line() { # <file> <prefix> <timeout-secs>
  local f="$1" prefix="$2" t="$3" slept=0
  while true; do
    grep -q "$prefix" "$f" 2>/dev/null && return 0
    sleep 1
    slept=$((slept + 1))
    [ "$slept" -ge "$t" ] && return 1
  done
}

# --- A: bind endpoint (file-fed CLI; process stays until killed) ------------
COPEER_HEADLESS=1 COPEER_DATA_DIR="$A_DATA" COPEER_COMMANDS="$CMDS" "$BIN" --no-mdns > "$A_LOG" 2>&1 &
A_PID=$!

wait_line "$A_LOG" "headless: endpoint " 10 || die "A never bound an endpoint"
ADDR=$(grep "headless: endpoint " "$A_LOG" | head -1 | sed 's/.*endpoint //')
[ -n "$ADDR" ] || die "empty endpoint from A: $(cat "$A_LOG")"
echo "two-process-net: A endpoint=$ADDR"

printf 'create demo\n' >> "$CMDS"
wait_line "$A_LOG" "headless: ok created " 5 || die "A never created a session: $(cat "$A_LOG")"
SID=$(grep "headless: ok created " "$A_LOG" | head -1 | sed 's/.*ok created //')
[ -n "$SID" ] || die "empty sid: $(cat "$A_LOG")"
echo "two-process-net: A sid=$SID"

# --- B1: dial A, join by id, read empty text (single-shot heredoc process) ---
B1_TEXT=""
B1_OUT=$(COPEER_HEADLESS=1 COPEER_DATA_DIR="$B_DATA" "$BIN" --no-mdns --connect "$ADDR" <<< "join $SID
text $SID
quit
" 2>&1) || true
echo "$B1_OUT" > "$B_LOG"
echo "two-process-net: B1 output tail:"; echo "$B1_OUT" | grep "headless:" | tail -3
grep -q "headless: ok joined" <<< "$B1_OUT" || die "B1 join failed (QUIC dial/snapshot): $(tail -3 <<< "$B1_OUT")"
B1_TEXT=$(grep "headless: ok text " <<< "$B1_OUT" | head -1 | sed 's/.*ok text //')
echo "two-process-net: B1 join text='$B1_TEXT'"

# --- A inserts text via the real descriptor wire path -----------------------
printf 'insert %s 0 hi from a\n' "$SID" >> "$CMDS"
wait_line "$A_LOG" "headless: ok inserted" 5 || die "A insert failed: $(tail -3 "$A_LOG")"
printf 'html %s\n' "$SID" >> "$CMDS"
sleep 2
A_HTML=$(grep "headless: ok html " "$A_LOG" | tail -1 | sed 's/.*ok html //')
echo "two-process-net: A html head: ${A_HTML:0:60}"

# --- B2: fresh manager re-joins; must converge over the QUIC topic link -----
CONVERGED=""
for i in $(seq 1 10); do
  B_OUT=$(COPEER_HEADLESS=1 COPEER_DATA_DIR="$B_DATA" "$BIN" --no-mdns --connect "$ADDR" <<< "join $SID
text $SID
html $SID
quit
" 2>&1) || true
  B_T=$(grep "headless: ok text " <<< "$B_OUT" | tail -1 | sed 's/.*ok text //')
  B_H=$(grep "headless: ok html " <<< "$B_OUT" | tail -1 | sed 's/.*ok html //')
  echo "two-process-net: poll $i B text='$B_T' html_head='${B_H:0:40}'"
  if [ "$B_T" = "hi from a" ] && [ -n "$B_H" ] && [ "$B_H" = "$A_HTML" ]; then CONVERGED=1; break; fi
  sleep 1
done
[ -n "$CONVERGED" ] || die "B did not converge within poll window"
echo "two-process-net: PASS A<->B QUIC convergence (session_text+html identical after cross-process sync)"
exit 0

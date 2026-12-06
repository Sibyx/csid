#!/usr/bin/env bash
# Acceptance tests for `scripts/csid-sync`.
#
# `csid-prune` deletes only what the bucket confirms (tests/prune.sh). That is
# safe only if everything that is no longer being written does reach the
# bucket. These tests pin the upload half of that contract against a synthetic
# spool and a stub rclone, so they need no bucket and no node:
#
#   1. A finished session ships and its marker records the key.
#   2. A never-closed session (`"status": "capturing"`, its process dead) ships
#      once it has been quiet for CSID_SYNC_STALE_MINUTES, and its sidecar is
#      left exactly as it was. Until 2026-10-15 it never shipped at all.
#   3. A directory changed within the quiet window is not shipped.
#   4. The live session named in the status file is not shipped, root or segment.
#  4b. A link session (capture_mode ap/sta) is filed under role=ap/sta; every
#      other session keeps the profile rule.
#   5. A shipped directory whose bucket copy does not match is copied again.
#   6. A shipped directory whose bucket copy matches is not copied again.
#   7. A shipped directory with no payload left costs no bucket call.
#   8. A malformed quiet-window knob is rejected before anything runs.
#   9. An upload is recorded on disk before rclone starts and cleared when it
#      returns, success or failure.
#  10. A directory whose uploads started and never returned (the process died
#      mid-copy, as a node reset does) is quarantined after
#      CSID_SYNC_MAX_INFLIGHT starts, stays unmarked, and is counted in the gauge.
#  11. Deleting the ledger file lets a quarantined directory ship again.
#  12. A malformed attempt limit is rejected before anything runs.
#  15. A segment directory with payload and no sidecar ships under its session's
#      key once quiet and not live; one with no session sidecar is named and
#      counted as skipped.
#
# Usage: tests/sync.sh   (bash 3.2+, jq)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SYNC="${HERE}/../scripts/csid-sync"
[[ -x "$SYNC" ]] || { echo "not executable: $SYNC" >&2; exit 1; }
command -v jq >/dev/null || { echo "jq is required" >&2; exit 1; }

fails=0
pass() { printf '  ok   %s\n' "$1"; }
fail() { printf '  FAIL %s\n' "$1" >&2; fails=$(( fails + 1 )); }

# The stamp is formatted in UTC and `touch -t` reads LOCAL time, so touch runs
# under TZ=UTC0 too. Without it every age was off by the UTC offset (2 h on a
# CEST laptop, enough to push a 5-minute file past the 120-minute window).
touch_ago() {
    local path="$1" mins="$2" stamp
    if stamp="$(date -u -d "@$(( $(date -u +%s) - mins * 60 ))" +%Y%m%d%H%M.%S 2>/dev/null)"; then
        TZ=UTC0 touch -t "$stamp" "$path"
    else
        stamp="$(date -u -r "$(( $(date -u +%s) - mins * 60 ))" +%Y%m%d%H%M.%S)"
        TZ=UTC0 touch -t "$stamp" "$path"
    fi
}

# A session directory: payload plus a sidecar with what v2_key reads.
make_dir() {
    local d="$1" status="$2" age="$3"
    mkdir -p "$d"
    printf '%*s' 1024 '' > "$d/capture.raw"
    printf '{"status": "%s", "started_at": "2026-10-14T02:01:45Z", "run_id": "r1", "experiment": "explore-lib-ref-night", "radio": {"band": "5", "channel": 48, "width": "HT20"}}\n' \
        "$status" > "$d/metadata.json"
    touch_ago "$d/capture.raw" "$age"
    touch_ago "$d/metadata.json" "$age"
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Stub rclone: log every call; `check` succeeds unless CHECK_FAILS=1.
STUB="$TMP/stub"; mkdir -p "$STUB"
cat > "$STUB/rclone" <<'STUBEOF'
#!/usr/bin/env bash
# Log `<verb> <basename of source> <destination>`, skipping flags and the value
# that follows `--exclude`, so flag order cannot move the paths.
verb="${1:-}"; shift || true
# `lsf` answers with the verdict markers the test put in LSF_OUT (csid-withhold.sh).
if [[ "$verb" == "lsf" ]]; then
    printf 'lsf\n' >> "$RCLONE_LOG"
    [[ "${LSF_FAILS:-0}" == "1" ]] && exit 1
    [[ -n "${LSF_OUT:-}" ]] && printf '%s\n' $LSF_OUT
    exit 0
fi
pos=(); skip=0
for a in "$@"; do
    if [[ $skip -eq 1 ]]; then skip=0; [[ "$a" != ".synced" ]] && echo "exclude $verb $a" >> "$RCLONE_LOG"; continue; fi
    if [[ "$a" == --exclude ]]; then skip=1; continue; fi
    if [[ "$a" == --bwlimit ]]; then skip=1; echo "bwlimit-flag" >> "$RCLONE_LOG"; continue; fi
    [[ "$a" == -* ]] && continue
    pos+=("$a")
done
printf '%s %s %s\n' "$verb" "$(basename "${pos[0]:-}")" "${pos[1]:-}" >> "$RCLONE_LOG"
if [[ "$verb" == "copy" ]]; then
    # What the attempt ledger says WHILE the copy runs.
    name="$(basename "${pos[0]:-}")"
    printf 'inflight %s %s\n' "$name" "$(cat "$CSID_SYNC_STATE_DIR/inflight/$name" 2>/dev/null || echo none)" >> "$RCLONE_LOG"
    # The quarantine gauge as it stands WHILE this copy runs (mid-pass).
    if [[ -n "${CSID_SYNC_TEXTFILE_DIR:-}" ]]; then
        printf 'gauge-during %s %s\n' "$name" "$(tail -n 1 "$CSID_SYNC_TEXTFILE_DIR/csid_sync.prom" 2>/dev/null || echo none)" >> "$RCLONE_LOG"
    fi
    # A node reset mid-upload: csid-sync dies and rclone never returns to it.
    if [[ "${KILL_ON_COPY:-0}" == "1" ]]; then kill -KILL "$PPID"; exit 137; fi
    if [[ "${COPY_FAILS:-0}" == "1" ]]; then exit 1; fi
fi
set -- "$verb"
if [[ "${1:-}" == "check" && "${CHECK_FAILS:-0}" == "1" ]]; then exit 1; fi
exit 0
STUBEOF
chmod +x "$STUB/rclone"

run_sync() {
    local spool="$1" log="$2"
    : > "$log"
    env PATH="$STUB:$PATH" RCLONE_LOG="$log" \
        CSID_SPOOL="$spool" CSID_HOSTNAME=monadXX \
        CSID_S3_BUCKET=monad-knowledge CSID_S3_ENDPOINT=https://example.invalid \
        CSID_S3_ACCESS_KEY=k CSID_S3_SECRET_KEY=s CSID_S3_PREFIX=captures/v2 \
        CSID_STATUS_PATH="${STATUS:-$TMP/no-status.json}" \
        CSID_SYNC_STALE_MINUTES="${STALE:-120}" \
        CSID_SYNC_STATE_DIR="${spool}.state" \
        CSID_SYNC_MAX_INFLIGHT="${MAX_INFLIGHT:-2}" \
        CSID_SYNC_TEXTFILE_DIR="${TEXTFILE:-}" \
        CSID_SYNC_BWLIMIT="${BWLIMIT:-}" CSID_SYNC_BWLIMIT_PERCENT="${BWLIMIT_PERCENT:-100}" \
        CHECK_FAILS="${CHECK_FAILS:-0}" \
        COPY_FAILS="${COPY_FAILS:-0}" KILL_ON_COPY="${KILL_ON_COPY:-0}" \
        CSID_WITHHOLD="${WITHHOLD:-0}" CSID_WITHHOLD_WAIT_HOURS="${WAIT_HOURS:-3}" \
        LSF_OUT="${LSF_OUT:-}" LSF_FAILS="${LSF_FAILS:-0}" \
        bash "$SYNC" >"${OUT:-/dev/null}" 2>&1
}

copied() { grep -q "^copy $1 " "$2"; }

echo "tests 1-4: what ships"
S="$TMP/a"; mkdir -p "$S"
make_dir "$S/done_20261014-020145-seg0001" complete 10
make_dir "$S/dead_20261012-200151" capturing 600
make_dir "$S/fresh_20261015-120000" capturing 5
make_dir "$S/live_20261015-132218" capturing 600
make_dir "$S/live_20261015-132218-seg0001" capturing 600
echo '{"session_id": "live_20261015-132218"}' > "$TMP/status.json"
before="$(cat "$S/dead_20261012-200151/metadata.json")"
STATUS="$TMP/status.json" OUT="$TMP/a.out" run_sync "$S" "$TMP/a.log"

if copied done_20261014-020145-seg0001 "$TMP/a.log"; then pass "finished session shipped"; else fail "finished session not shipped"; fi
# The lake reads upload windows from the journal (IP-183): start and end lines both.
if grep -Eq '^csid-sync: shipping done_20261014-020145-seg0001 -> ' "$TMP/a.out" \
        && grep -Eq '^csid-sync: shipped done_20261014-020145-seg0001 in [0-9]+ s$' "$TMP/a.out"; then
    pass "upload start and end are logged"
else
    fail "upload start or end line missing"
fi
if grep -q '^key=captures/v2/dt=2026-10-14/band=5/channel=48/width=HT20/role=observer/host=monadXX/run=r1/session=done_20261014-020145/segment=0001/$' \
        "$S/done_20261014-020145-seg0001/.synced" 2>/dev/null; then
    pass "marker records the v2 key"
else
    fail "marker key wrong or missing"
fi
if copied dead_20261012-200151 "$TMP/a.log"; then pass "never-closed quiet session shipped"; else fail "never-closed quiet session not shipped"; fi
if [[ -f "$S/dead_20261012-200151/.synced" ]]; then pass "never-closed session marked"; else fail "never-closed session not marked"; fi
if [[ "$(cat "$S/dead_20261012-200151/metadata.json")" == "$before" ]]; then
    pass "never-closed sidecar left unedited"
else
    fail "never-closed sidecar was edited"
fi
if copied fresh_20261015-120000 "$TMP/a.log"; then fail "recently changed directory shipped"; else pass "recently changed directory waits"; fi
if copied live_20261015-132218 "$TMP/a.log"; then fail "live root shipped"; else pass "live root not shipped"; fi
if copied live_20261015-132218-seg0001 "$TMP/a.log"; then fail "live segment shipped"; else pass "live session's open segment not shipped"; fi

echo "test 4b: a link session is filed under its capture mode"
# The same table as monad-knowledge tests/csi/test_v2_role_parity.py: change both.
S="$TMP/link"; mkdir -p "$S"
for spec in "ap:explore-lib-link-ap-149-star:ap" "sta:explore-lib-link-sta-149-star:sta" \
            "inject:explore-lib-ref-block-tx:observer" "inject:illum-walk-48:illuminator" ":explore-lib-ref-night:observer"; do
    IFS=: read -r mode profile want <<< "$spec"
    d="$S/${want}_${mode:-none}_20261203-140000"
    make_dir "$d" complete 10
    jq --arg m "$mode" --arg p "$profile" '.experiment = $p | if $m == "" then . else .capture_mode = $m end' \
        "$d/metadata.json" > "$d/metadata.tmp" && mv "$d/metadata.tmp" "$d/metadata.json"
    touch_ago "$d/metadata.json" 10
done
run_sync "$S" "$TMP/link.log"
for spec in "ap:ap" "sta:sta" "observer:inject" "illuminator:inject" "observer:none"; do
    IFS=: read -r want mode <<< "$spec"
    name="${want}_${mode}_20261203-140000"
    if grep -q "/role=${want}/host=monadXX/run=r1/session=${name}/\$" "$S/$name/.synced" 2>/dev/null; then
        pass "capture_mode '${mode}' files under role=${want}"
    else
        fail "capture_mode '${mode}' not under role=${want} ($(grep '^key=' "$S/$name/.synced" 2>/dev/null))"
    fi
done

echo "test 5: a bucket that does not match is shipped again"
S="$TMP/b"; mkdir -p "$S"
make_dir "$S/marked_20261014-020145-seg0002" complete 600
printf 'synced_at=2026-10-14T03:00:00+00:00\nkey=captures/v2/x/session=marked_20261014-020145/segment=0002/\n' \
    > "$S/marked_20261014-020145-seg0002/.synced"
CHECK_FAILS=1 run_sync "$S" "$TMP/b.log"
if copied marked_20261014-020145-seg0002 "$TMP/b.log"; then pass "mismatch re-shipped"; else fail "mismatch not re-shipped"; fi
if grep -q '^copy marked_20261014-020145-seg0002 s3:monad-knowledge/captures/v2/x/session=marked_20261014-020145/segment=0002/$' "$TMP/b.log"; then
    pass "re-shipped to the key in the marker"
else
    fail "re-ship went elsewhere ($(tr '\n' ' ' < "$TMP/b.log"))"
fi

echo "test 6: a matching bucket is left alone"
CHECK_FAILS=0 run_sync "$S" "$TMP/c.log"
if copied marked_20261014-020145-seg0002 "$TMP/c.log"; then fail "matching directory copied again"; else pass "matching directory not copied"; fi

echo "test 7: a stripped directory costs no bucket call"
S="$TMP/d"; mkdir -p "$S/stripped_20261001-000000-seg0001"
echo '{"status": "complete", "started_at": "2026-10-01T00:00:00Z"}' > "$S/stripped_20261001-000000-seg0001/metadata.json"
printf 'synced_at=x\nkey=captures/v2/y/\n' > "$S/stripped_20261001-000000-seg0001/.synced"
run_sync "$S" "$TMP/d.log"
if [[ ! -s "$TMP/d.log" ]]; then pass "no payload: no rclone call"; else fail "no payload: rclone called ($(tr '\n' ' ' < "$TMP/d.log"))"; fi

echo "test 8: a malformed quiet window is rejected"
set +e
STALE=soon run_sync "$TMP/d" "$TMP/e.log"
rc=$?
set -e
if [[ $rc -eq 2 ]]; then pass "bad CSID_SYNC_STALE_MINUTES exits 2"; else fail "bad knob should exit 2 (got $rc)"; fi

echo "test 9: every upload is recorded before it starts and cleared when it returns"
S="$TMP/f"; mkdir -p "$S"
make_dir "$S/ok_20261014-020145" complete 10
run_sync "$S" "$TMP/f.log"
if grep -q '^inflight ok_20261014-020145 1$' "$TMP/f.log"; then pass "ledger reads 1 while the copy runs"; else fail "ledger not written before the copy ($(tr '\n' ' ' < "$TMP/f.log"))"; fi
if [[ ! -e "$S.state/inflight/ok_20261014-020145" ]]; then pass "ledger cleared after a successful copy"; else fail "ledger left after a successful copy"; fi
S="$TMP/g"; mkdir -p "$S"
make_dir "$S/flaky_20261014-020145" complete 10
set +e
COPY_FAILS=1 run_sync "$S" "$TMP/g.log"
set -e
if [[ ! -e "$S.state/inflight/flaky_20261014-020145" ]]; then pass "a copy that fails and returns does not count"; else fail "a returned failure was counted as a reset"; fi

echo "test 10: a directory whose upload never returns is quarantined"
S="$TMP/h"; mkdir -p "$S" "$TMP/textfile"
make_dir "$S/poison_20260818-195932" capturing 600
# In a subshell with stderr closed: the shell reports the SIGKILL as a job
# message otherwise, and that kill is the scenario, not a fault.
( KILL_ON_COPY=1 run_sync "$S" "$TMP/h1.log" ) 2>/dev/null || true
( KILL_ON_COPY=1 run_sync "$S" "$TMP/h2.log" ) 2>/dev/null || true
if grep -q '^inflight poison_20260818-195932 2$' "$TMP/h2.log"; then pass "second start counted"; else fail "second start not counted ($(tr '\n' ' ' < "$TMP/h2.log"))"; fi
# A second, healthy directory sorts after the poisoned one, so the pass is
# still uploading when the gauge must already say 1.
make_dir "$S/zz_after_20261014-020145" complete 10
TEXTFILE="$TMP/textfile" run_sync "$S" "$TMP/h3.log"
if copied poison_20260818-195932 "$TMP/h3.log"; then fail "quarantined directory copied a third time"; else pass "third pass does not start the copy"; fi
if grep -q '^gauge-during zz_after_20261014-020145 csid_sync_quarantined_dirs{host="monadXX"} 1$' "$TMP/h3.log"; then
    pass "gauge reads 1 while the pass is still uploading"
else
    fail "gauge not written mid-pass ($(grep gauge-during "$TMP/h3.log" | tr '\n' ' '))"
fi
if [[ ! -f "$S/poison_20260818-195932/.synced" ]]; then pass "quarantined directory stays unmarked (prune keeps it)"; else fail "quarantined directory was marked shipped"; fi
if grep -q '^csid_sync_quarantined_dirs{host="monadXX"} 1$' "$TMP/textfile/csid_sync.prom" 2>/dev/null; then
    pass "gauge counts the quarantined directory"
else
    fail "gauge missing or wrong ($(cat "$TMP/textfile/csid_sync.prom" 2>/dev/null))"
fi

echo "test 11: deleting the ledger file releases the quarantine"
rm -f "$S.state/inflight/poison_20260818-195932"
TEXTFILE="$TMP/textfile" run_sync "$S" "$TMP/h4.log"
if copied poison_20260818-195932 "$TMP/h4.log"; then pass "released directory ships"; else fail "released directory did not ship"; fi
if grep -q '^csid_sync_quarantined_dirs{host="monadXX"} 0$' "$TMP/textfile/csid_sync.prom" 2>/dev/null; then pass "gauge back to 0"; else fail "gauge not reset"; fi

echo "test 12: a malformed attempt limit is rejected"
set +e
MAX_INFLIGHT=0 run_sync "$TMP/d" "$TMP/i.log"
rc=$?
set -e
if [[ $rc -eq 2 ]]; then pass "bad CSID_SYNC_MAX_INFLIGHT exits 2"; else fail "bad attempt limit should exit 2 (got $rc)"; fi

echo "test 13: the upload bandwidth limit and its per-upload trial arm (IP-183 Phase 5)"
S="$TMP/bw"; mkdir -p "$S"
make_dir "$S/bw_20261014-020145-seg0001" complete 10
BWLIMIT=1M BWLIMIT_PERCENT=100 OUT="$TMP/bw1.out" run_sync "$S" "$TMP/bw1.log"
if grep -q '^bwlimit-flag$' "$TMP/bw1.log" && grep -q '^copy bw_20261014-020145-seg0001 ' "$TMP/bw1.log"; then
    pass "limit at 100 %: rclone gets --bwlimit and the paths stay in place"
else
    fail "limit at 100 %: --bwlimit missing or paths moved"
fi
if grep -Eq '^csid-sync: shipping bw_20261014-020145-seg0001 -> .* \(bwlimit 1M\)$' "$TMP/bw1.out"; then
    pass "the start line names the limited arm"
else
    fail "start line does not name the limited arm"
fi
S="$TMP/bw0"; mkdir -p "$S"
make_dir "$S/bw_20261014-020145-seg0002" complete 10
BWLIMIT=1M BWLIMIT_PERCENT=0 OUT="$TMP/bw0.out" run_sync "$S" "$TMP/bw0.log"
if ! grep -q '^bwlimit-flag$' "$TMP/bw0.log" && grep -Eq ' \(bwlimit off\)$' "$TMP/bw0.out"; then
    pass "limit at 0 %: no --bwlimit, and the start line names the unlimited arm"
else
    fail "limit at 0 %: wrong flag or wrong arm label"
fi
if ! grep -q 'bwlimit' "$TMP/a.out"; then pass "no limit set: no flag and no suffix"; else fail "suffix without a limit"; fi
set +e
BWLIMIT=fast run_sync "$S" "$TMP/bw2.log"; rc1=$?
BWLIMIT=1M BWLIMIT_PERCENT=101 run_sync "$S" "$TMP/bw3.log"; rc2=$?
set -e
if [[ $rc1 -eq 2 && $rc2 -eq 2 ]]; then pass "malformed limit or share exits 2"; else fail "malformed limit/share should exit 2 (got $rc1, $rc2)"; fi

echo "test 14: withheld files (csid-withhold.sh)"
# A closed segment with a container beside its raw stream and a time log.
make_withheld() {
    local d="$1"
    make_dir "$d" complete 10
    printf 'container' > "$d/capture.csiq.zst"
    for i in $(seq 1 200); do printf '{"t": %d}\n' "$i"; done > "$d/time_transfer.jsonl"
}
excluded() { grep -q "^exclude $1 /$2$" "$3"; }

S="$TMP/w1"; mkdir -p "$S"; make_withheld "$S/w_20261014-020145-seg0001"
D="$S/w_20261014-020145-seg0001"
WITHHOLD=1 OUT="$TMP/w1.out" run_sync "$S" "$TMP/w1.log"
want="$(sha256sum "$D/capture.raw" | cut -d' ' -f1)  $(wc -c < "$D/capture.raw" | tr -d ' ')"
if [[ "$(cat "$D/capture.raw.sha256" 2>/dev/null)" == "$want" ]]; then pass "raw claim names its sha256 and length"; else fail "raw claim missing or wrong"; fi
if zstd -q -dc "$D/time_transfer.jsonl.zst" 2>/dev/null | cmp -s - "$D/time_transfer.jsonl" && [[ -f "$D/time_transfer.jsonl.sha256" ]]; then
    pass "time log compressed, round trip exact, claimed"
else
    fail "time log not compressed or not claimed"
fi
if excluded copy capture.raw "$TMP/w1.log" && excluded copy time_transfer.jsonl "$TMP/w1.log"; then
    pass "a waiting withheld file is not uploaded"
else
    fail "withheld files were uploaded"
fi
if copied w_20261014-020145-seg0001 "$TMP/w1.log" && [[ -f "$D/.synced" ]]; then pass "the rest of the directory ships and is marked"; else fail "directory not shipped"; fi

# Next pass, still waiting: the bucket check leaves the withheld files out, so no re-ship.
WITHHOLD=1 run_sync "$S" "$TMP/w2.log"
if excluded check capture.raw "$TMP/w2.log" && ! grep -q '^copy ' "$TMP/w2.log"; then pass "waiting: checked without the withheld file, no re-ship"; else fail "waiting file triggered a re-ship"; fi

# Rejected: the withheld file must reach the bucket.
WITHHOLD=1 LSF_OUT="capture.raw.rejected" CHECK_FAILS=1 run_sync "$S" "$TMP/w3.log"
if grep -q '^copy w_20261014-020145-seg0001 ' "$TMP/w3.log" && ! excluded copy capture.raw "$TMP/w3.log"; then
    pass "rejected: the raw stream is uploaded"
else
    fail "rejected raw stream was not uploaded"
fi
if excluded copy time_transfer.jsonl "$TMP/w3.log"; then pass "rejected raw does not release the waiting time log"; else fail "time log released by another file's verdict"; fi

# Past its wait with no verdict: uploaded as before.
touch_ago "$D/capture.raw.sha256" 400
touch_ago "$D/time_transfer.jsonl.sha256" 400
WITHHOLD=1 WAIT_HOURS=3 CHECK_FAILS=1 run_sync "$S" "$TMP/w4.log"
if grep -q '^copy w_20261014-020145-seg0001 ' "$TMP/w4.log" && ! grep -q '^exclude copy ' "$TMP/w4.log"; then
    pass "past the wait: everything is uploaded"
else
    fail "a file past its wait was still withheld"
fi

# An unreachable bucket inside the wait: still waiting, nothing forced up.
S="$TMP/w5"; mkdir -p "$S"; make_withheld "$S/w_20261015-020145-seg0001"
WITHHOLD=1 LSF_FAILS=1 run_sync "$S" "$TMP/w5.log"
if excluded copy capture.raw "$TMP/w5.log"; then pass "unreachable bucket inside the wait: still withheld"; else fail "unreachable bucket changed the verdict"; fi

# A raw stream with no container beside it is never withheld.
S="$TMP/w6"; mkdir -p "$S"; make_dir "$S/nocont_20261014-020145" complete 10
WITHHOLD=1 run_sync "$S" "$TMP/w6.log"
if [[ ! -f "$S/nocont_20261014-020145/capture.raw.sha256" ]] && ! excluded copy capture.raw "$TMP/w6.log"; then
    pass "no container: raw is not withheld"
else
    fail "raw withheld without a container to rebuild it"
fi

# Off by default: nothing claimed, nothing excluded, no extra bucket call.
S="$TMP/w7"; mkdir -p "$S"; make_withheld "$S/w_20261016-020145-seg0001"
run_sync "$S" "$TMP/w7.log"
if [[ ! -f "$S/w_20261016-020145-seg0001/capture.raw.sha256" ]] && ! grep -q '^exclude \|^lsf' "$TMP/w7.log"; then
    pass "disabled: behaviour unchanged"
else
    fail "disabled withhold still claimed or excluded"
fi
set +e
WITHHOLD=1 WAIT_HOURS=x run_sync "$S" "$TMP/w8.log"; rc=$?
set -e
if [[ $rc -eq 2 ]]; then pass "bad CSID_WITHHOLD_WAIT_HOURS exits 2"; else fail "bad wait should exit 2 (got $rc)"; fi

echo "test 15: orphaned segments (payload, no sidecar) ship under their session's key"
# monad09, 2026-12-06: raw-only `-segNNNN` directories from the October reboot
# loop never shipped and never showed in a count.
make_orphan() {
    local d="$1" age="$2"
    mkdir -p "$d"
    printf '%*s' 1024 '' > "$d/capture.raw"
    touch_ago "$d/capture.raw" "$age"
}
S="$TMP/o"; mkdir -p "$S"
make_dir "$S/orph_20261028-115748" capturing 6000
make_orphan "$S/orph_20261028-115748-seg0002" 6000
make_orphan "$S/lone_20261028-120000-seg0001" 6000
make_orphan "$S/young_20261028-115748-seg0003" 5
make_dir "$S/young_20261028-115748" complete 6000
make_dir "$S/livebase_20261206-180000" capturing 600
make_orphan "$S/livebase_20261206-180000-seg0004" 600
make_orphan "$S/notaseg_20261028-115748" 6000
echo '{"session_id": "livebase_20261206-180000"}' > "$TMP/status-o.json"
STATUS="$TMP/status-o.json" OUT="$TMP/o.out" run_sync "$S" "$TMP/o.log"
if grep -q '^key=captures/v2/dt=2026-10-14/band=5/channel=48/width=HT20/role=observer/host=monadXX/run=r1/session=orph_20261028-115748/segment=0002/$' \
        "$S/orph_20261028-115748-seg0002/.synced" 2>/dev/null; then
    pass "orphan ships under its session's key, as segment 0002, and is marked"
else
    fail "orphan not shipped or wrong key ($(grep '^key=' "$S/orph_20261028-115748-seg0002/.synced" 2>/dev/null))"
fi
if [[ ! -f "$S/orph_20261028-115748-seg0002/metadata.json" ]]; then pass "no sidecar is invented for the orphan"; else fail "a sidecar was written into the orphan"; fi
if copied lone_20261028-120000-seg0001 "$TMP/o.log"; then fail "orphan with no session sidecar shipped"; else pass "orphan with no session sidecar is not shipped"; fi
if grep -q '^csid-sync: SKIP lone_20261028-120000-seg0001 ' "$TMP/o.out"; then pass "it is named and counted as skipped"; else fail "the lone orphan was skipped silently"; fi
if copied young_20261028-115748-seg0003 "$TMP/o.log"; then fail "recently written orphan shipped"; else pass "recently written orphan waits"; fi
if copied livebase_20261206-180000-seg0004 "$TMP/o.log"; then fail "orphan of the live session shipped"; else pass "orphan of the live session is not shipped"; fi
if copied notaseg_20261028-115748 "$TMP/o.log"; then fail "a non-segment directory without a sidecar shipped"; else pass "a non-segment directory without a sidecar is left alone"; fi
if grep -Eq '^csid-sync: [0-9]+ shipped \([0-9]+ never-closed, 1 orphaned segments\)' "$TMP/o.out"; then pass "the summary counts the orphan"; else fail "summary does not count the orphan ($(tail -n 1 "$TMP/o.out"))"; fi

echo
if [[ $fails -eq 0 ]]; then
    echo "csid-sync: all invariants hold"
else
    echo "csid-sync: $fails assertion(s) failed" >&2
    exit 1
fi

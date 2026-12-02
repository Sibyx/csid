#!/usr/bin/env bash
# Acceptance tests for `scripts/csid-prune`.
#
# This script deletes measurements. It is the only thing in the tree that does,
# and until 2026-08-18 it had no test at all — which is how it came to keep
# `capture.csiq` forever while its own header said the spool would be reclaimed.
#
# The invariants below are the ones whose violation loses data. They are asserted
# against a synthetic spool, so the tests need no bucket and no node:
#
#   1. A verified, out-of-grace session is stripped of ALL payload, not a
#      hardcoded list of two names.
#   2. `metadata.json` and `.synced` always survive — the on-node index.
#   3. A session with NO `.synced` marker is never touched, at any pressure.
#      This is the session root of a run in progress, and on 2026-08-17 it held
#      the only copy of 14.5 GB of time transfer.
#   4. A session inside its grace window is not stripped without pressure.
#   5. Under pressure, grace is ignored — oldest ship first.
#   6. When the bucket does not confirm a directory, it is skipped, not stripped.
#   7. An unreachable floor exits non-zero and still deletes nothing unverified.
#
# Usage: tests/prune.sh   (bash 3.2+, no dependencies)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
PRUNE="${HERE}/../scripts/csid-prune"
[[ -x "$PRUNE" ]] || { echo "not executable: $PRUNE" >&2; exit 1; }

fails=0
pass() { printf '  ok   %s\n' "$1"; }
fail() { printf '  FAIL %s\n' "$1" >&2; fails=$(( fails + 1 )); }

check_exists() {
    if [[ -e "$1" ]]; then pass "$2"; else fail "$2 (missing: $1)"; fi
}
check_gone() {
    if [[ -e "$1" ]]; then fail "$2 (still present: $1)"; else pass "$2"; fi
}

# A spool with three shipped sessions of differing age and one unshipped root.
make_spool() {
    local s="$1"
    rm -rf "$s"; mkdir -p "$s"

    local d
    for d in old-seg0001 mid-seg0002 new-seg0003; do
        mkdir -p "$s/$d"
        printf '%*s' 4096 '' > "$s/$d/capture.raw"
        printf '%*s' 2048 '' > "$s/$d/capture.csiq"
        # A future artefact type. Invariant 1 says it goes without being named.
        printf '%*s' 512 '' > "$s/$d/ble_rssi.parquet"
        echo '{"status":"complete"}' > "$s/$d/metadata.json"
        echo shipped > "$s/$d/.synced"
    done

    # The session root of a run that never closed: no marker, and the only copy
    # of its time transfer.
    mkdir -p "$s/root-session"
    printf '%*s' 8192 '' > "$s/root-session/time_transfer.jsonl"
    printf '%*s' 1024 '' > "$s/root-session/ble_scan.jsonl"
    echo '{"status":"capturing"}' > "$s/root-session/metadata.json"

    # Ship times: old = 3 days ago, mid = 2 hours ago, new = now.
    touch_ago "$s/old-seg0001/.synced" 4320
    touch_ago "$s/mid-seg0002/.synced" 120
}

# Portable "set mtime N minutes ago" — GNU and BSD `touch` disagree on flags.
# The stamp is formatted in UTC and `touch -t` reads LOCAL time, so touch runs
# under TZ=UTC0 too. Without it every age was off by the UTC offset (2 h on a
# CEST laptop, enough to push a 5-minute file past a 120-minute window).
touch_ago() {
    local path="$1" mins="$2" stamp
    if stamp="$(date -u -d "@$(( $(date -u +%s) - mins * 60 ))" +%Y%m%d%H%M.%S 2>/dev/null)"; then
        TZ=UTC0 touch -t "$stamp" "$path"
    else
        stamp="$(date -u -r "$(( $(date -u +%s) - mins * 60 ))" +%Y%m%d%H%M.%S)"
        TZ=UTC0 touch -t "$stamp" "$path"
    fi
}

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Verification is exercised separately in test 6; the rest run with it off so the
# suite needs no bucket.
run_prune() {
    env CSID_SPOOL="$1" \
        CSID_PRUNE_GRACE_DAYS="${GRACE:-1}" \
        CSID_PRUNE_MIN_FREE_GB="${FLOOR:-0}" \
        CSID_PRUNE_VERIFY="${VERIFY:-0}" \
        bash "$PRUNE"
}

echo "test 1+2+3+4: grace pass strips all payload, keeps the index, spares the unshipped root"
S="$TMP/a"; make_spool "$S"
GRACE=1 FLOOR=0 VERIFY=0 run_prune "$S" >/dev/null
check_gone   "$S/old-seg0001/capture.raw" "out-of-grace: capture.raw stripped"
check_gone   "$S/old-seg0001/capture.csiq" "out-of-grace: capture.csiq stripped (the 2026-08-18 bug)"
check_gone   "$S/old-seg0001/ble_rssi.parquet" "out-of-grace: unnamed future artefact stripped"
check_exists "$S/old-seg0001/metadata.json"          "out-of-grace: metadata.json kept"
check_exists "$S/old-seg0001/.synced"                "out-of-grace: .synced kept"
check_exists "$S/mid-seg0002/capture.raw"            "in-grace: not stripped without pressure"
check_exists "$S/new-seg0003/capture.raw"            "just-shipped: not stripped without pressure"
check_exists "$S/root-session/time_transfer.jsonl"   "unshipped root: time_transfer.jsonl survives"
check_exists "$S/root-session/ble_scan.jsonl"        "unshipped root: ble_scan.jsonl survives"

echo "test 5+7: an unreachable floor ignores grace, exits non-zero, and spares the unshipped root"
S="$TMP/b"; make_spool "$S"
set +e
GRACE=1 FLOOR=999999 VERIFY=0 run_prune "$S" >/dev/null 2>&1
rc=$?
set -e
if [[ $rc -ne 0 ]]; then pass "unreachable floor exits non-zero"; else fail "unreachable floor should exit non-zero (got $rc)"; fi
check_gone   "$S/mid-seg0002/capture.raw" "pressure: in-grace session stripped"
check_gone   "$S/new-seg0003/capture.raw" "pressure: just-shipped session stripped"
check_exists "$S/root-session/time_transfer.jsonl"   "pressure: unshipped root STILL survives"
check_exists "$S/root-session/ble_scan.jsonl"        "pressure: unshipped root ble_scan.jsonl STILL survives"
check_exists "$S/new-seg0003/metadata.json"          "pressure: index still kept"

echo "test 6: verification failure skips rather than strips"
S="$TMP/c"; make_spool "$S"
# Point at a bucket that cannot answer. Verification must fail, and failure must
# mean "keep the bytes".
set +e
env CSID_SPOOL="$S" CSID_PRUNE_GRACE_DAYS=1 CSID_PRUNE_MIN_FREE_GB=0 \
    CSID_PRUNE_VERIFY=1 \
    CSID_S3_BUCKET=nonexistent-bucket \
    CSID_S3_ENDPOINT=http://127.0.0.1:1 \
    CSID_S3_ACCESS_KEY=nope CSID_S3_SECRET_KEY=nope \
    bash "$PRUNE" >/dev/null 2>&1
set -e
check_exists "$S/old-seg0001/capture.raw"  "unconfirmed by the bucket: capture.raw kept"
check_exists "$S/old-seg0001/capture.csiq" "unconfirmed by the bucket: capture.csiq kept"

echo "test 8: no credentials means no deletion"
S="$TMP/d"; make_spool "$S"
set +e
env CSID_SPOOL="$S" CSID_PRUNE_GRACE_DAYS=1 CSID_PRUNE_MIN_FREE_GB=0 \
    CSID_PRUNE_VERIFY=1 bash "$PRUNE" >/dev/null 2>&1
set -e
check_exists "$S/old-seg0001/capture.raw" "no credentials: nothing deleted"

echo "test 9: idempotent, and an empty spool is not an error"
S="$TMP/e"; make_spool "$S"
GRACE=1 FLOOR=0 VERIFY=0 run_prune "$S" >/dev/null
GRACE=1 FLOOR=0 VERIFY=0 run_prune "$S" >/dev/null
pass "second pass over the same spool succeeds"
S="$TMP/f"; rm -rf "$S"; mkdir -p "$S"
GRACE=1 FLOOR=0 VERIFY=0 run_prune "$S" >/dev/null
pass "empty spool succeeds"

echo "test 10: malformed knobs are rejected before anything is touched"
S="$TMP/g"; make_spool "$S"
set +e
env CSID_SPOOL="$S" CSID_PRUNE_GRACE_DAYS=notanumber CSID_PRUNE_VERIFY=0 bash "$PRUNE" >/dev/null 2>&1
rc=$?
set -e
if [[ $rc -eq 2 ]]; then pass "bad grace rejected with exit 2"; else fail "bad grace should exit 2 (got $rc)"; fi
check_exists "$S/old-seg0001/capture.raw" "bad knob: nothing deleted"

echo "test 11: the bucket path comes from the marker, and falls back to the frozen legacy layout"
#
# THE REGRESSION THIS PINS. Until 2026-09-14 this script re-derived the remote
# as `${CSID_S3_PREFIX}/<host>/<session>/`. csid-sync moved to a faceted key
# under the same prefix and nothing moved here, so prune checked a path that
# had never existed, confirmed nothing, and held every byte on eight nodes.
#
# A stub rclone records the remote it is asked to check, so the assertion is on
# the path itself rather than on a deletion — no bucket, no credentials, no
# network.
S="$TMP/h"; rm -rf "$S"; mkdir -p "$S"
for d in keyed-seg0001 legacy-seg0001; do
    mkdir -p "$S/$d"
    echo payload > "$S/$d/capture.raw"
    printf '{"status": "complete"}\n' > "$S/$d/metadata.json"
done
printf 'synced_at=2026-09-14T00:00:00+00:00\nkey=captures/v2/dt=2026-09-12/host=monadXX/session=keyed-seg0001/\n' \
    > "$S/keyed-seg0001/.synced"
printf '2026-08-28T00:00:00+00:00\n' > "$S/legacy-seg0001/.synced"
touch_ago "$S/keyed-seg0001/.synced" 4320
touch_ago "$S/legacy-seg0001/.synced" 4320

STUB="$TMP/stub"; mkdir -p "$STUB"
cat > "$STUB/rclone" <<'STUBEOF'
#!/usr/bin/env bash
# `rclone check <local> <remote> ...` — record the remote, then succeed.
if [[ "${1:-}" == "check" ]]; then printf '%s\n' "${3:-}" >> "$RCLONE_LOG"; fi
exit 0
STUBEOF
chmod +x "$STUB/rclone"
: > "$TMP/rclone.log"

env PATH="$STUB:$PATH" RCLONE_LOG="$TMP/rclone.log" \
    CSID_SPOOL="$S" CSID_HOSTNAME=monadXX \
    CSID_PRUNE_GRACE_DAYS=1 CSID_PRUNE_MIN_FREE_GB=0 CSID_PRUNE_VERIFY=1 \
    CSID_S3_BUCKET=monad-knowledge \
    CSID_S3_ENDPOINT=https://example.invalid \
    CSID_S3_ACCESS_KEY=k CSID_S3_SECRET_KEY=s \
    CSID_S3_PREFIX=captures/v2 \
    bash "$PRUNE" >/dev/null 2>&1

want_keyed='s3:monad-knowledge/captures/v2/dt=2026-09-12/host=monadXX/session=keyed-seg0001/'
want_legacy='s3:monad-knowledge/datasets/ax210-csi-captures/monadXX/legacy-seg0001/'
if grep -qxF "$want_keyed" "$TMP/rclone.log"; then
    pass "marker key= is used verbatim as the remote"
else
    fail "marker key= ignored (log: $(tr '\n' ' ' < "$TMP/rclone.log"))"
fi
if grep -qxF "$want_legacy" "$TMP/rclone.log"; then
    pass "keyless marker falls back to the frozen pre-v2 flat path"
else
    fail "legacy fallback wrong (log: $(tr '\n' ' ' < "$TMP/rclone.log"))"
fi
# The bug in one assertion: CSID_S3_PREFIX must never be glued to <host>/<session>/.
if grep -q 'captures/v2/monadXX/' "$TMP/rclone.log"; then
    fail "regression: CSID_S3_PREFIX re-glued to the flat host/session shape"
else
    pass "CSID_S3_PREFIX is never glued to the flat host/session shape"
fi

echo "test 12: an already-stripped session costs no bucket call"
#
# Pass 1 walks every marked directory, including the ~95% that earlier passes
# already emptied. Verifying those first meant one live listing each, fourteen
# hundred per run on monad05, every fifteen minutes — enough of a burst to draw
# throttling, which this script then misreported as an unconfirmed session.
# Nothing to reclaim must mean nothing to ask.
S="$TMP/i"; rm -rf "$S"; mkdir -p "$S/stripped-seg0001"
printf '{"status": "complete"}\n' > "$S/stripped-seg0001/metadata.json"
printf 'synced_at=2026-09-14T00:00:00+00:00\nkey=captures/v2/session=stripped-seg0001/\n' \
    > "$S/stripped-seg0001/.synced"
touch_ago "$S/stripped-seg0001/.synced" 4320
: > "$TMP/rclone2.log"

env PATH="$STUB:$PATH" RCLONE_LOG="$TMP/rclone2.log" \
    CSID_SPOOL="$S" CSID_HOSTNAME=monadXX \
    CSID_PRUNE_GRACE_DAYS=1 CSID_PRUNE_MIN_FREE_GB=0 CSID_PRUNE_VERIFY=1 \
    CSID_S3_BUCKET=monad-knowledge \
    CSID_S3_ENDPOINT=https://example.invalid \
    CSID_S3_ACCESS_KEY=k CSID_S3_SECRET_KEY=s \
    bash "$PRUNE" >/dev/null 2>&1

if [[ ! -s "$TMP/rclone2.log" ]]; then
    pass "no payload: the bucket is never contacted"
else
    fail "no payload: bucket contacted anyway ($(tr '\n' ' ' < "$TMP/rclone2.log"))"
fi
check_exists "$S/stripped-seg0001/metadata.json" "no payload: index still kept"
check_exists "$S/stripped-seg0001/.synced"       "no payload: marker still kept"

echo "test 13: a withheld file is stripped only once the bucket ACCEPTED its rebuild (csid-withhold.sh)"
# A stub whose `check` passes only when every local file, minus the excluded
# ones, is in REMOTE_FILES: the bucket holds everything except capture.raw.
STUBW="$TMP/stubw"; mkdir -p "$STUBW"
cat > "$STUBW/rclone" <<'STUBEOF'
#!/usr/bin/env bash
verb="$1"; shift
if [[ "$verb" == "lsf" ]]; then
    [[ "${LSF_FAILS:-0}" == "1" ]] && exit 1
    [[ -n "${LSF_OUT:-}" ]] && printf '%s\n' $LSF_OUT
    exit 0
fi
local_dir=""; excl=" "; skip=0
for a in "$@"; do
    if [[ $skip -eq 1 ]]; then skip=0; excl="$excl${a#/} "; continue; fi
    [[ "$a" == --exclude ]] && { skip=1; continue; }
    [[ "$a" == -* ]] && continue
    [[ -z "$local_dir" ]] && local_dir="$a"
done
for f in "$local_dir"/* "$local_dir"/.[!.]*; do
    [[ -f "$f" ]] || continue
    n="$(basename "$f")"
    [[ "$excl" == *" $n "* ]] && continue
    [[ " $REMOTE_FILES " == *" $n "* ]] || exit 1
done
exit 0
STUBEOF
chmod +x "$STUBW/rclone"

make_withheld_dir() {
    local d="$1"
    rm -rf "$d"; mkdir -p "$d"
    printf '%*s' 4096 '' > "$d/capture.raw"
    printf '%s  4096\n' "$(printf '%*s' 4096 '' | sha256sum | cut -d' ' -f1)" > "$d/capture.raw.sha256"
    printf '%*s' 2048 '' > "$d/capture.csiq.zst"
    echo '{"status":"complete"}' > "$d/metadata.json"
    printf 'synced_at=2026-12-01T00:00:00+00:00\nkey=captures/v2/session=w/segment=0001/\n' > "$d/.synced"
    touch_ago "$d/.synced" 4320
}
run_prune_w() {
    env PATH="$STUBW:$PATH" CSID_SPOOL="$1" CSID_HOSTNAME=monadXX \
        CSID_PRUNE_GRACE_DAYS=1 CSID_PRUNE_MIN_FREE_GB="${FLOOR:-0}" CSID_PRUNE_VERIFY=1 \
        CSID_S3_BUCKET=monad-knowledge CSID_S3_ENDPOINT=https://example.invalid \
        CSID_S3_ACCESS_KEY=k CSID_S3_SECRET_KEY=s \
        CSID_WITHHOLD="${WITHHOLD:-1}" LSF_OUT="${LSF_OUT:-}" LSF_FAILS="${LSF_FAILS:-0}" \
        REMOTE_FILES="metadata.json capture.raw.sha256 capture.csiq.zst" \
        bash "$PRUNE" >/dev/null 2>&1
}

S="$TMP/w"; make_withheld_dir "$S/w-seg0001"
LSF_OUT="capture.raw.accepted" run_prune_w "$S"
check_gone   "$S/w-seg0001/capture.raw"      "accepted: raw stripped although the bucket has no copy"
check_gone   "$S/w-seg0001/capture.csiq.zst" "accepted: the rest stripped as usual"
check_exists "$S/w-seg0001/metadata.json"    "accepted: index kept"

make_withheld_dir "$S/w-seg0001"
run_prune_w "$S"
check_exists "$S/w-seg0001/capture.raw" "no verdict yet: raw kept"

make_withheld_dir "$S/w-seg0001"
LSF_OUT="capture.raw.rejected" run_prune_w "$S"
check_exists "$S/w-seg0001/capture.raw" "rejected: raw kept until it is uploaded"

make_withheld_dir "$S/w-seg0001"
LSF_OUT="capture.raw.accepted" LSF_FAILS=1 run_prune_w "$S"
check_exists "$S/w-seg0001/capture.raw" "bucket unreachable: nothing counts as accepted"

make_withheld_dir "$S/w-seg0001"
printf 'more' >> "$S/w-seg0001/capture.raw"
LSF_OUT="capture.raw.accepted" run_prune_w "$S"
check_exists "$S/w-seg0001/capture.raw" "raw changed after its claim: the acceptance does not cover it"

make_withheld_dir "$S/w-seg0001"
LSF_OUT="capture.raw.accepted" WITHHOLD=0 run_prune_w "$S"
check_exists "$S/w-seg0001/capture.raw" "withhold switched off: an acceptance alone strips nothing"

make_withheld_dir "$S/w-seg0001"
set +e
FLOOR=999999 run_prune_w "$S"; rc=$?
set -e
check_exists "$S/w-seg0001/capture.raw" "pressure: a waiting raw is never stripped"
if [[ $rc -ne 0 ]]; then pass "pressure with a waiting raw: unreachable floor still exits non-zero"; else fail "floor not reported"; fi

echo
if [[ $fails -eq 0 ]]; then
    echo "csid-prune: all invariants hold"
else
    echo "csid-prune: $fails assertion(s) failed" >&2
    exit 1
fi

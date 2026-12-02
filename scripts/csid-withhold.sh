# shellcheck shell=bash
# csid-withhold.sh — sourced by csid-sync and csid-prune. The ONE definition of
# which files a node may keep out of the bucket, and when it may strip them.
#
# ── WHY ──────────────────────────────────────────────────────────────────────
#
# Two files dominate what the fleet uploads, and both are rebuildable from
# something it uploads anyway:
#
#   capture.raw          the driver stream. A container that carries VENDOR_HDR
#                        holds every record's header and CSI bytes verbatim, so
#                        the raw file is rebuilt from it byte for byte. 4.0 TB in
#                        November 2026, about half of all uploads.
#   time_transfer.jsonl  the crash-durable time log. Ships as .zst instead, about
#                        15x smaller. 1.1 TB in November 2026.
#
# ── THE CONTRACT ─────────────────────────────────────────────────────────────
#
# A withheld file leaves the node only by one of two doors:
#
#   1. ACCEPTED. The node writes `<file>.sha256` (sha256sum + byte length) and
#      ships it with the basis. The control host (monad-knowledge `bucket
#      accept`) rebuilds the bytes from the shipped basis and writes
#      `<file>.accepted` only when the digest and the length match. csid-prune
#      strips the file ONLY once that marker is in the bucket. Two independent
#      implementations must agree before a byte exists only as its rebuild.
#   2. UPLOADED, as before. On `<file>.rejected`, or when no verdict arrives
#      within CSID_WITHHOLD_WAIT_HOURS, csid-sync stops excluding the file, its
#      bucket check fails, and the ordinary re-ship copies it up.
#
# There is no third door: nothing here deletes, and csid-prune's own check is
# what decides. A control host that is down for a day costs disk for
# CSID_WITHHOLD_WAIT_HOURS, then everything ships as it always did.
#
# Configuration (from /etc/csid/sync.env):
#   CSID_WITHHOLD             1 to withhold; anything else ships everything (default 0)
#   CSID_WITHHOLD_WAIT_HOURS  how long a withheld file waits for a verdict (default 3;
#                             the role's defaults say why 3 and not more)

WITHHOLD_ENABLED="${CSID_WITHHOLD:-0}"
WITHHOLD_WAIT_HOURS="${CSID_WITHHOLD_WAIT_HOURS:-3}"
if ! [[ "$WITHHOLD_WAIT_HOURS" =~ ^[0-9]+$ ]]; then
    echo "csid-withhold: CSID_WITHHOLD_WAIT_HOURS must be a non-negative integer (got '$WITHHOLD_WAIT_HOURS')" >&2
    exit 2
fi
WITHHOLD_FILES="capture.raw time_transfer.jsonl"

# A claim is valid while the file it describes is still the size it names.
withhold_claim_valid() {
    local f="$1" size claimed
    [[ -f "$f" && -f "$f.sha256" ]] || return 1
    size="$(wc -c < "$f" | tr -d ' ')"
    claimed="$(awk 'NR==1 {print $2}' "$f.sha256" 2>/dev/null)"
    [[ -n "$claimed" && "$claimed" == "$size" ]]
}

withhold_write_claim() {
    local f="$1" sum size
    sum="$(nice -n 19 sha256sum "$f" | cut -d' ' -f1)" || return 1
    size="$(wc -c < "$f" | tr -d ' ')"
    [[ ${#sum} -eq 64 ]] || return 1
    printf '%s  %s\n' "$sum" "$size" > "$f.sha256.part" && mv -f "$f.sha256.part" "$f.sha256"
}

# Make the claims for one CLOSED directory (csid-sync calls this only for a
# directory it is about to ship, never the live session). Idempotent.
withhold_prepare() {
    local dir="${1%/}" f
    [[ "$WITHHOLD_ENABLED" == "1" ]] || return 0

    f="$dir/capture.raw"
    if [[ -s "$f" && ! -f "$f.sha256" ]] && { [[ -f "$dir/capture.csiq.zst" ]] || [[ -f "$dir/capture.csiq" ]]; }; then
        withhold_write_claim "$f" || rm -f "$f.sha256" "$f.sha256.part"
    fi

    f="$dir/time_transfer.jsonl"
    if [[ -s "$f" && ! -f "$f.sha256" ]] && command -v zstd >/dev/null 2>&1; then
        # Round trip checked HERE before the claim exists; the control host
        # checks it again against the claim before anything is stripped.
        if nice -n 19 zstd -q -10 -f -o "$f.zst.part" "$f" \
                && zstd -q -dc "$f.zst.part" | cmp -s - "$f" \
                && mv -f "$f.zst.part" "$f.zst"; then
            withhold_write_claim "$f" || rm -f "$f.sha256" "$f.sha256.part"
        else
            rm -f "$f.zst.part"
        fi
    fi
    return 0
}

# The verdict markers the bucket holds for one destination, one name per line.
# Non-zero when the bucket could not be asked.
withhold_verdicts() {
    rclone lsf "$1" --files-only --include '*.accepted' --include '*.rejected' \
        --retries 1 --low-level-retries 1 --contimeout 5s --timeout 20s 2>/dev/null
}

# What csid-sync keeps out of its upload AND out of its bucket check, one name
# per line: a withheld file that is accepted, or still waiting for a verdict.
# A rejected one, or one past its wait, is NOT listed, so it ships.
withhold_excludes_sync() {
    local dir="${1%/}" dest="$2" verdicts asked=1 name
    [[ "$WITHHOLD_ENABLED" == "1" ]] || return 0
    verdicts="$(withhold_verdicts "$dest")" || asked=0
    for name in $WITHHOLD_FILES; do
        withhold_claim_valid "$dir/$name" || continue
        if [[ $asked -eq 1 ]] && grep -qx "$name.rejected" <<< "$verdicts"; then
            continue
        fi
        if [[ $asked -eq 1 ]] && grep -qx "$name.accepted" <<< "$verdicts"; then
            echo "$name"
            continue
        fi
        if [[ -n "$(find "$dir/$name.sha256" -mmin "-$(( WITHHOLD_WAIT_HOURS * 60 ))" -print -quit 2>/dev/null)" ]]; then
            echo "$name"
        fi
    done
    return 0
}

# What csid-prune may strip without a bucket copy, one name per line: a withheld
# file the bucket has ACCEPTED, and nothing else. An unreachable bucket accepts
# nothing.
withhold_excludes_prune() {
    local dir="${1%/}" remote="$2" verdicts name
    [[ "$WITHHOLD_ENABLED" == "1" ]] || return 0
    verdicts="$(withhold_verdicts "$remote")" || return 0
    for name in $WITHHOLD_FILES; do
        withhold_claim_valid "$dir/$name" || continue
        if grep -qx "$name.accepted" <<< "$verdicts"; then
            echo "$name"
        fi
    done
    return 0
}

# rclone filter flags for a list of names, anchored at the directory root so
# `capture.raw` never matches `capture.raw.sha256`.
withhold_exclude_args() {
    local name
    while IFS= read -r name; do
        [[ -n "$name" ]] && printf -- '--exclude\n/%s\n' "$name"
    done
    return 0
}

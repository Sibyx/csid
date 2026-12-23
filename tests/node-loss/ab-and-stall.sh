#!/bin/bash
# Radio tests of csid's loss counters on an idle node. Run as root in tmux:
#   sudo bash ab-and-stall.sh ab      old and new csid in turn, twice each
#   sudo bash ab-and-stall.sh stall   new csid, stopped for 90 s to force an overflow
# The two parts are independent, so two nodes can run them at the same time.
#   sudo bash ab-and-stall.sh rx T    retention test, receiver (T = start, epoch s)
#   sudo bash ab-and-stall.sh tx T    retention test, transmitter, on another node
set -u
T=/var/tmp/csid-loss
OLD=/usr/local/bin/csid
NEW=$T/bin/csid

if pgrep -a -x csid | awk '$3 == "run"' | grep -q .; then
    echo "a capture holds the radio, stopping here"
    exit 1
fi

case "${1:-}" in
ab)
    for round in 1 2; do
        "$OLD" run loss-test --config $T/config-old.toml --experiments $T --duration 90s
        echo "round $round old rc=$?"
        "$NEW" run loss-test --config $T/config-new.toml --experiments $T --duration 90s
        echo "round $round new rc=$?"
    done
    ;;
stall)
    "$NEW" run loss-test --config $T/config-new.toml --experiments $T --duration 150s &
    pid=$!
    sleep 30
    kill -STOP $pid
    echo "stopped $pid at $(date +%T)"
    sleep 90
    kill -CONT $pid
    echo "continued at $(date +%T)"
    wait $pid
    echo "stall rc=$?"
    ;;
rx | tx)
    # Numbered frames from one node (tx), received by another (rx). Both get the
    # same start time in epoch seconds, about a minute ahead: 250 frames/s first,
    # then 1000. The receiver opens before and closes after each transmission.
    at() { sleep $(($1 - $(date +%s))); }
    start=${2:?epoch seconds}
    if [ "$1" = rx ]; then
        at "$start"
        "$NEW" run loss-test --config $T/config-new.toml --experiments $T --duration 100s
        echo "rx 250 rc=$?"
        at $((start + 115))
        "$NEW" run loss-test --config $T/config-new.toml --experiments $T --duration 100s
        echo "rx 1000 rc=$?"
    else
        at $((start + 12))
        "$NEW" run inject-250 --config $T/config-new.toml --experiments $T --duration 75s
        echo "tx 250 rc=$?"
        at $((start + 127))
        "$NEW" run inject-1000 --config $T/config-new.toml --experiments $T --duration 75s
        echo "tx 1000 rc=$?"
    fi
    ;;
*)
    echo "usage: $0 ab|stall|rx <epoch>|tx <epoch>"
    exit 2
    ;;
esac
echo ALL-DONE

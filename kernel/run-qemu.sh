#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Boot the test kernel, run csi-test as init, and judge the result.
#
# usage: run-qemu.sh <Image> <initrd.gz> <log>
#   TEST_ARGS=csi_test=control   traffic and interface changes without CSI,
#                                also valid on a kernel without the patch
#
# Exit 0 only if every check passed and the kernel printed no new complaint.
set -u
case "$(uname -s)" in Darwin) accel=hvf ;; *) accel=kvm ;; esac

# perl, because macOS has no timeout(1)
perl -e 'alarm shift; exec @ARGV' "${TEST_TIMEOUT:-120}" \
	qemu-system-aarch64 -M virt,gic-version=3 -accel "$accel" -cpu host -smp 4 -m 1G \
	-nographic -no-reboot -nic none -kernel "$1" -initrd "$2" \
	-append "console=ttyAMA0 loglevel=7 panic=-1 ${TEST_ARGS:-}" >"$3" 2>&1

grep -a '^PASS\|^FAIL\|^RESULT\|^     ' "$3"

# mac80211_hwsim hands frames to a radio that is being stopped. Linux 7.0
# without the patch prints this warning too (control run), so it is counted
# apart. Everything else is a failure.
known=$(grep -ac 'WARNING: net/mac80211/rx.c:.* at ieee80211_rx_list' "$3")
new=$(grep -aE 'WARNING:|BUG:|KASAN|possible (circular|recursive)|inconsistent lock|INFO: |Kernel panic|Unable to handle|suspicious RCU|invalid context' "$3" |
	grep -avc 'WARNING: net/mac80211/rx.c:.* at ieee80211_rx_list')
echo "kernel complaints: $new new, $known known (hwsim stop race)"
[ "$new" = 0 ] && grep -aqE '^RESULT [0-9]+ passed, 0 failed' "$3"

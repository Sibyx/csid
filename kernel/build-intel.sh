#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Compile the Intel hook. It is a compile check only: no module is linked or
# installed, and nothing here was run on a radio.
#
# usage: build-intel.sh <tree that build-and-test.sh has patched>
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tree=$1

patch -d "$tree" -p1 <"$here/0002-wifi-iwlwifi-mvm-report-CSI-through-cfg80211.patch"
(cd "$tree" && scripts/kconfig/merge_config.sh -m .config "$here/intel.config" >/dev/null)
make -C "$tree" olddefconfig >/dev/null
grep -q '^CONFIG_IWLMVM=m' "$tree/.config"
make -C "$tree" -j"$(nproc)" drivers/net/wireless/intel/iwlwifi/
ls -l "$tree/drivers/net/wireless/intel/iwlwifi/mvm/csi.o" \
	"$tree/drivers/net/wireless/intel/iwlwifi/mvm/iwlmvm.o"

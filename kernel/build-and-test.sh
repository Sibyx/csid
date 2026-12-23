#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Build a small arm64 kernel with the CSI patch and the test initramfs.
#
# usage: build-and-test.sh <clean Linux 7.0 tree> <output directory>
#
# Runs on arm64 Linux with the usual kernel build packages, cpio and libc6-dev.
# It patches the tree that you name. Run run-qemu.sh on the result, on Linux or
# on a Mac.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tree=$1
out=$2

patch -d "$tree" -p1 <"$here/0001-wifi-cfg80211-add-a-CSI-interface.patch"
make -C "$tree" allnoconfig >/dev/null
(cd "$tree" && scripts/kconfig/merge_config.sh -m .config "$here/test.config" >/dev/null)
make -C "$tree" olddefconfig >/dev/null
make -C "$tree" -j"$(nproc)" Image
make -C "$tree" scripts_unifdef # headers_install.sh needs it

mkdir -p "$out/uapi/linux" "$out/initramfs"
(cd "$tree" && sh scripts/headers_install.sh include/uapi/linux/nl80211.h "$out/uapi/linux/nl80211.h")
gcc -static -O1 -g -Wall -Wextra -Wno-missing-field-initializers -Wno-sign-compare \
	-I"$out/uapi" -o "$out/initramfs/init" "$here/csi-test.c"
(cd "$out/initramfs" && echo init | cpio -o -H newc 2>/dev/null | gzip >"$out/initrd.gz")
cp "$tree/arch/arm64/boot/Image" "$out/Image"

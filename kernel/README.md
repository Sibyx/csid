# Prototype of a kernel interface for CSI

Two patches for Linux 7.0 and a test. The design is in
[docs/kernel-interface.md](../docs/kernel-interface.md). csid does not use this
interface yet, and nothing here is part of the csid build.

> **Warning.** Do not install these patches on a fleet node. The command and
> attribute numbers are placeholders, and a mainline kernel can give them another
> meaning. The Intel patch has never run on a radio.

| File | Purpose |
|---|---|
| `0001-…-add-a-CSI-interface.patch` | cfg80211 and mac80211, with `mac80211_hwsim` as the first driver |
| `0002-…-report-CSI-through-cfg80211.patch` | hook for Intel `iwlmvm`, **compiled only** |
| `csi-test.c` | the test, and the smallest example of a reader |
| `test.config` | kernel options: arm64, with lock, memory and sleep checks |
| `build-and-test.sh` | builds the kernel and the test image on arm64 Linux |
| `run-qemu.sh` | boots them and judges the result, on Linux or a Mac |
| `intel.config`, `build-intel.sh` | the compile check of the Intel hook |

## Run the test

```bash
# On arm64 Linux, or in an arm64 container. The tree must be a clean Linux 7.0.
sh kernel/build-and-test.sh /path/to/linux-7.0 /path/to/output

# On Linux with KVM, or on a Mac with Apple silicon.
sh kernel/run-qemu.sh /path/to/output/Image /path/to/output/initrd.gz test.log
```

Expect `RESULT 29 passed, 0 failed` and `0 new` kernel complaints. The run takes
less than a minute.

To compile the Intel hook, give the same tree to the second script. It must end
with the sizes of `csi.o` and `iwlmvm.o`, without a compiler warning.

```bash
sh kernel/build-intel.sh /path/to/linux-7.0
```

## What the test shows

Two simulated radios share a channel. The first sends frames, the second reports
CSI. Each synthetic sample states its own position, so the reader finds a wrong
order or a cut record.

| Case | Result on 2026-12-22 |
|---|---|
| 500 frames | 500 correct records, no gap |
| The driver drops every 10th capture | 50 gaps, 50 counted as `incomplete` |
| The driver delivers a wrong length | 25 refused, 25 gaps, 25 counted |
| 4,001 frames into a 256 KiB socket buffer | 3,546 gaps, 3,546 counted as `receiver_full` |
| Second reader, no `CAP_NET_ADMIN`, unknown filter | refused |
| Socket closed, interface down, driver stops | the session ends, and a new one starts |
| 15 s of starts, closes, interface changes and faults at once | no wrong record |

The kernel checks (lockdep, KASAN, sleep in atomic context) reported nothing new.
`mac80211_hwsim` has an old race: it hands frames to a radio that is being stopped,
and `net/mac80211/rx.c` warns. Linux 7.0 without the patch prints the same warning
in the control run (`TEST_ARGS=csi_test=control`), so `run-qemu.sh` counts it apart.

## What it does not show

- The rate that a real radio can sustain through this path.
- The Intel hook on hardware. The header offsets in it come from our own captures.
- A channel. The samples are synthetic.

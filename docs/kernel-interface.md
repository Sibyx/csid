# A common kernel interface for CSI (draft 1)

Status: **design draft. No code exists, and it was not sent to any mailing list.**
All command and attribute names below are proposals.

## Problem

Each driver that delivers CSI on Linux has its own control path and record format.

| Driver | Control | Delivery | Where it exists |
|---|---|---|---|
| Intel `iwlwifi` | debugfs files | nl80211 vendor event to one process | Intel's own tree, marked `[NOUPSTREAM]` |
| Qualcomm `ath11k` | debugfs files | debugfs relay file | mainline since 7.0 |

The nl80211 header of Linux 7.4 has no CSI command. A web search on 2026-12-22
found no earlier proposal for one. That search cannot prove that none exists.

Three problems follow:

1. A tool needs new code for each radio.
2. debugfs is not a stable interface, and some distributions build without it.
   Debian 13 builds `iwlwifi` without `CONFIG_IWLWIFI_DEBUGFS`.
3. Loss is invisible. The Intel path has six places that drop a record, and none
   has a counter (section "What the Intel code does today").

## Precedent

nl80211 already has a measurement interface with the right shape: peer
measurement (`NL80211_CMD_PEER_MEASUREMENT_START`, `_RESULT`, `_COMPLETE`).

- A request returns a cookie.
- Results go only to the socket that asked.
- Closing the socket cancels the measurement.
- Its documentation tells applications to provide a large enough socket buffer.

This draft copies those four rules. It adds what a continuous stream needs:
record numbers and loss counters.

## Proposal

### Commands

| Command | Direction | Purpose |
|---|---|---|
| `CSI_START` | tool to kernel | open a session with a filter, returns a cookie |
| `CSI_RESULT` | kernel to tool | one record |
| `CSI_STATS` | tool to kernel | read the counters of a session |
| `CSI_COMPLETE` | kernel to tool | the session ended, with the final counters |

There is no stop command. Closing the socket ends the session, as in peer
measurement. A crashed tool therefore cannot leave a capture running.

### Capabilities

The driver declares, in the wiphy information:

- the trigger: any received frame, or ACK frames of listed peers
- the filters it supports: address, frame type, rate, minimum interval
- the largest bandwidth, chain count and stream count
- the sample format
- the radio clock: rate and width in bits
- the largest number of sessions and of peers

The trigger must be explicit. Intel reports CSI for received frames in monitor
mode. `ath11k` captures for at most ten listed peers. A common interface that
hides this difference would mislead its users.

### Record

A record carries the fields of the [common record profile](record-profile.md).
Three rules apply:

1. A field that the hardware does not report is absent.
2. The driver header can be attached verbatim, for fields with no common name.
3. Each record has `seq`, a 64-bit number that the common layer assigns.

### Loss counters

The common layer assigns `seq` when the driver reports a capture, before any step
that can fail. A gap in `seq` is then a loss inside the host.

| Counter | Meaning |
|---|---|
| `reported` | captures that the radio started to deliver |
| `incomplete` | a chunk was missing, late or malformed |
| `no_memory` | the message could not be allocated |
| `receiver_full` | the socket of the tool had no space |
| `delivered` | records accepted by the socket |

`reported` equals the sum of the other four. The driver can only count what the
firmware announces. Frames that the radio did not decode stay invisible, so a
numbered transmitter is still needed for those (`csid retention`).

### Driver side

Two driver operations (`start_csi`, `abort_csi`), and three calls into the common
layer: begin a record, deliver it, or drop it with a reason.

## What the Intel code does today

From `mvm/csi.c` of Intel's tree (master, 2026-10-23). This is a reading of the
code. The iax and FeitCSI drivers contain the same logic.

The first two events are known from practice. The fleet's driver printed the
warning of the second one 237,000 times on monad08 in the seven days to
2026-12-20 (commit message of iax patch 0026).

Patch 0026 of our iax tree counts the first three events, and it keeps the record
that follows a broken one. It does not cover the other rows. It does not raise the
chunk limit, so it makes the loss visible but does not prevent it.

**The limit looks one too small.** The constant is 16 chunks and the array has 17
slots, one for the header. The check rejects slot 16, which is the 16th chunk. A
report with exactly 16 chunks would fit and is dropped. This is a reading of the
code. How many chunks the failing reports have is not known.

| Event | Result |
|---|---|
| A report has more chunks than the limit | the chunk is ignored, the collected ones stay and damage the next record |
| A chunk arrives while its slot is still full | kernel warning, all collected chunks freed, the new chunk lost |
| A chunk has a wrong length, or the header or first chunk is missing | record dropped |
| The report version is unknown | kernel warning, chunk ignored |
| No tool is registered | silent return |
| No memory, or the message is too small | silent return |
| The socket is full | the send result is not checked |
| A **middle** chunk is missing | the record is **sent without its tail**, no warning |

The last row is worse than a drop, because the record looks valid. A reader must
compare the data length with the tone, chain and stream counts of the header.
`csiq::raw` does not do this yet.

## Open questions

| Question | Proposed answer |
|---|---|
| Is netlink fast enough? | Yes for a first version. VesperCSI reports 99.982 % retention at 1,000 records/s over netlink. A shared-memory ring can follow if a benchmark shows a limit. |
| More than one reader? | Not in version 1. A user daemon can distribute the stream, as csid does. |
| Who may start a session? | A process with `CAP_NET_ADMIN`. CSI can reveal the presence of people, so an unprivileged reader is not acceptable. |
| Which driver goes first? | Open, see below. |

## The main obstacle

This is our judgement, not a maintainer's statement. A new nl80211 interface needs
a driver in mainline that uses it. Intel keeps its CSI code out of mainline, so a
proposal that rests on `iwlwifi` alone is weak. `ath11k` is in mainline and already
captures, but we own no such hardware.

`mac80211_hwsim`, the simulated radio, can exercise the interface without
hardware. It helps with tests. It probably does not replace a real driver.

## Order of work

1. Extend patch 0026 to all loss counters, and expose them in debugfs. This needs
   no agreement with anyone, and it tests the counter design.
2. Build the common layer as a patch on one kernel, with `mac80211_hwsim` and the
   Intel port as the two drivers.
3. Get an `ath11k` device, or a partner who has one.
4. Ask on `linux-wireless` with a short design message, before a full patch series.
   The authors of the `ath11k` capture and the Intel maintainers must be on it.

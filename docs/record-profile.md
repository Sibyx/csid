# Common CSI record profile (draft 1)

Several tools read CSI from the same radios and save it in different files. This
profile says what one CSI record must mean, so that an analysis can use a file
from any of them. It defines meaning, not a new file format: CSIQ v1
([CSIQ-format-v1.md](CSIQ-format-v1.md)) is one encoding of it.

## Rules

1. A field that the source does not have is **absent**. It is never zero, and it
   is never guessed.
2. Every timestamp names its clock (below). Two timestamps with different clock
   names are not comparable without a stated mapping.
3. The bytes that the driver delivered are kept (`vendor_hdr`), so a later reader
   can recover a field that this profile does not name.
4. A tool reports what it lost. A file without loss counters says nothing about
   completeness.

## Fields

| Field | Unit and meaning | Level | CSIQ v1 |
|---|---|---|---|
| `csi` | complex samples, order given by `layout` | required | `0x10` |
| `n_rx`, `n_tx`, `n_tone` | receive chains, transmit streams, subcarriers | required | `0x06`–`0x08` |
| `t_radio` | radio counter at reception, with rate and wrap | required | `0x01` |
| `t_host` | host time at delivery, with clock name | recommended | `0x03` |
| `tx_addr` | transmitter address as the radio reported it | recommended | `0x09` |
| `rssi` | dBm per receive chain, absent when not measured | recommended | `0x0C` |
| `bandwidth` | bandwidth of the **frame** | recommended | `0x11` |
| `monitor_width` | bandwidth of the **receiver** | recommended | `0x0B` |
| `rate` | modulation, MCS, streams | recommended | `0x05` |
| `channel` | channel of the receiver | recommended | `0x0A` |
| `vendor_hdr` | driver header, verbatim | recommended | `0x14` |
| `tone_index` | subcarrier index of each tone | open | none |
| `gain` | receiver gain (AGC) | open | none |

CSIQ v1 writes `channel = 0` and `unix_ts_ns = 0` where this profile says
"absent". A reader of an imported file must treat those zeros as absent.

`tone_index` and `gain` are open. The Intel header names neither field in the
layout that these tools use. A tool that knows them must be able to say so.

## Clocks

| Name | Meaning | Rate and wrap |
|---|---|---|
| `intel_ftm` | baseband counter | 320 MHz, 32 bit, wraps every 13.42 s |
| `intel_us` | firmware microsecond counter | 1 MHz, 32 bit, wraps every 71.6 min |
| `intel_if_us` | firmware timer of the interface | 1 MHz, 64 bit, zero moves with the interface |
| `host_realtime` | `CLOCK_REALTIME` at delivery | steps when NTP corrects it |
| `host_monotonic` | `CLOCK_MONOTONIC` at delivery | no steps, zero at boot |

A new radio adds a row here. MediaTek and Qualcomm rows are missing on purpose:
their counters were not measured by this project.

## Mapping of the Intel tools

The three tools save the same 272-byte driver header. They differ in framing and
in the host clock.

| | csid (iax) | VesperCSI | FeitCSI |
|---|---|---|---|
| Framing | big-endian message, header and CSI lengths | none, size from header offset 0 | none, size from header offset 0 |
| `t_host` | offset 208, u64, ns, `host_realtime` | offset 12, u64, µs, `host_realtime` | absent (the write is commented out) |
| `channel` | offset 216 | absent | absent |
| `t_radio` | offset 8, u32, `intel_ftm` | same | same |
| `n_rx`, `n_tx`, `n_tone` | offsets 46, 47, 52 | same | same |
| `rssi` | offsets 60 and 64, positive magnitude | same | same |
| `tx_addr` | offset 68 | same | same |
| `rate`, `bandwidth` | offset 92, `rate_n_flags` v2 | same | same |
| Loss counters | sidecar `summary.loss` | none in the file | none in the file |

The VesperCSI and FeitCSI columns come from their source code
(`types.h`, `csi.c`; `Csi.h`, `Csi.cpp`), read on 2026-12-22. `csid import` reads
both layouts. It was tested on synthetic files only.

## Qualcomm ath11k

Linux 7.0 contains a CSI capture for some ath11k chips (`cfr.c`, a relay file in
debugfs). Its header maps to the profile as follows. This is a reading of the
header file, and no capture was made.

| Profile | `struct cfr_metadata` |
|---|---|
| `tx_addr` | `peer_addr` |
| `bandwidth`, `monitor_width` | `capture_bw`, `channel_bw` |
| `n_rx`, `n_tx` | `num_rx_chain`, `sts_count` |
| `t_radio` | `timestamp` or `rx_start_ts` (units not verified) |
| `rssi` | `chain_rssi[8]` |
| `gain` | `agc_gain[8]` |
| `t_host` | absent |

It also has a phase per chain and a carrier-offset value, which the Intel header
does not name. A second chip vendor therefore needs `gain` and a place for
vendor extensions. That is the reason to agree on meaning before an encoding.

## Conformance

A reader conforms when it passes the layout tests in
`crates/csiq/src/foreign.rs` and `crates/csiq/src/raw.rs`: same field values, no
invented clock or channel, and an error for a broken stream. A shared set of real
files from each tool does not exist yet.

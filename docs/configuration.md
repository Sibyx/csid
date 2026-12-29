# Configuration

`csid` is configured entirely through TOML. There are two files:

| File | Scope |
|---|---|
| `/etc/csid/config.toml` | node-global: spool, sync, telemetry, driver ABI |
| `/etc/csid/experiments/<name>.toml` | one per experiment: radio, capture, stream, export |

`csid run <name>` resolves `<name>` to `/etc/csid/experiments/<name>.toml`, or
accepts a path directly. Both locations are overridable with `--config` and
`--experiments`.

**Validate before you deploy.** `csid validate <name>` parses the config,
resolves the band/channel/width to concrete frequencies, and reports exactly
what would be tuned — without touching the radio. Add `--probe` to also check
that the interface and debugfs knobs are present. Unknown keys are a hard error,
so a typo cannot silently disable a setting.

## Node-global: `/etc/csid/config.toml`

```toml
[node]
# Session spool root; one subdirectory per session.
spool = "/var/lib/csid"
# Override the reported hostname (defaults to the system hostname).
# hostname = "monad05"

[sync]
enabled          = true
remote           = "hetzner"                        # rclone remote name
bucket           = "monad-knowledge"
prefix           = "datasets/ax210-csi-captures"    # → <prefix>/<host>/<session_id>/
prune_after_days = 7                                # delete capture.raw this long after a verified sync

[otel]
enabled  = false
endpoint = "http://localhost:4317"                  # node-local Grafana Alloy

[driver]
# Driver ABI coupling — see docs/architecture.md. Defaults target iax (fflq).
vendor_oui       = 0x001735   # INTEL_OUI
csi_event_subcmd = 0x24       # IWL_MVM_VENDOR_CMD_CSI_EVENT
attr_csi_hdr     = 0x4d       # IWL_MVM_VENDOR_ATTR_CSI_HDR
attr_csi_data    = 0x4e       # IWL_MVM_VENDOR_ATTR_CSI_DATA
```

`[sync]` is descriptive: the shipping itself is done by the `csid-sync` unit
(rclone), which reads the same values. `csid` records them in the sidecar so a
session says where it was meant to land.

## Per-experiment: `/etc/csid/experiments/<name>.toml`

```toml
# Optional; defaults to the file stem. Appears in the session id.
experiment = "exp-c1"
# Free-form operator note recorded in the sidecar.
tag = "living room, blinds closed"

[radio]
interface   = "wlp1s0"        # the AX210 netdev
monitor     = "wlp1s0mon0"    # monitor iface (created if absent)
channel     = 36
# band is REQUIRED for 6 GHz (channel numbering overlaps 2.4 GHz);
# inferred for 2.4 and 5 GHz.
# band      = "6"
width       = "80MHz"         # NOHT | HT20 | HT40- | HT40+ | 80MHz | 160MHz
interval_us = 0               # 0 = unthrottled; otherwise a rate cap
mac_filter  = []              # source-MAC allowlist; empty = all

[capture]
mode     = "passive"          # "passive" | "inject" (paced illumination, see [inject]) | "sta" (associated, see [sta]) | "ap" (own access point, see [ap])
duration = "30m"              # omit to run until stopped

# Frame census — who is on the air, from the raw 802.11 header, per minute.
# Off unless enabled. See the field reference for why src_mac cannot do this.
# [census]
# enabled          = true
# top_n            = 32
# max_transmitters = 4096

# Channel survey on the MANAGEMENT radio at open and close. Off unless enabled.
# [survey]
# enabled   = true
# interface = "wlan0"
# timeout_s = 20
# max_bss   = 64

# Only read when capture.mode = "sta". Defaults shown.
# [sta]
# require_assoc = true
# ssid          = ""
# bssid         = ""

# Only read when capture.mode = "inject". Defaults shown.
# [inject]
# rate_hz      = 25                    # absolute-deadline paced; missed slots skipped, never bunched
# frame_bytes  = 200                   # 802.11 MPDU size
# src_mac      = "ef:be:ad:de:ad:de"   # the analysis sentinel receivers filter on
# dst_mac      = "ff:ff:ff:ff:ff:ff"   # broadcast = unACKed; loss stays measurable
# bitrate_mbps = 6                     # legacy OFDM only (6/9/12/18/24/36/48/54)

# BLE co-capture: writes ble_rssi.parquet beside capture.csiq, on this node's
# clock. Off unless enabled. Defaults shown.
# [ble]
# enabled          = true
# adapter          = "hci0"
# required         = false   # true = a scanner that will not start fails the session
# scan_interval_ms = 100     # 2.5..10240; window == interval means always listening
# scan_window_ms   = 100
# hash_bytes       = 8       # bytes of the per-session digest kept (16 hex chars)
# restart_after_s  = 30      # no advertisement for this long => restart the scanner
# backoff_s        = 5
# gap_alert_s      = 5       # longer observation gaps are counted in the sidecar
# flush_every      = 256     # durable-log flush cadence (also flushed on a 2 s timer)

[stream]
enabled     = true
transport   = "unix"          # "unix" (default) | "udp"
unix_socket = "/run/csid/live.sock"
# targets   = ["10.0.0.5:5555"]   # required when transport = "udp"
max_queue   = 4096            # bounded; overflow drops + counts, never blocks capture

[export]
on_close = true               # also write capture.csiq when the session ends
```

## Field reference

### `[radio]`

| Key | Type | Notes |
|---|---|---|
| `interface` | string | Required. The AX210 netdev. |
| `monitor` | string | Monitor interface; created and brought up if missing. |
| `channel` | int | 802.11 channel number. |
| `band` | `"2.4"` \| `"5"` \| `"6"` | **Required for 6 GHz.** Inferred otherwise. |
| `width` | enum | Validated against the band: 2.4 GHz permits NOHT/HT20/HT40±only. |
| `interval_us` | int | Rate cap. `0` = unthrottled (~608 Hz ceiling on a busy 20 MHz channel); `10000` → ~88 Hz; `100000` → ~9.8 Hz. |
| `mac_filter` | string[] | `csi_addresses` debugfs knob. Empty clears the filter. |
| `frame_types` | string[] | 0.5.0. Frame types the firmware collects CSI for, by name: `assoc-req`, `assoc-resp`, `probe-req`, `probe-resp`, `beacon`, `disassoc`, `auth`, `deauth`, `action`, `action-noack`, `trigger`, `bf-report-poll`, `ndpa`, `block-ack-req`, `block-ack`, `ps-poll`, `rts`, `cts`, `ack`, `data`, `null`, `qos-data`, `qos-null`. Bit `(subtype << 2) \| type` of the 64-bit `csi_frame_types`, as the driver header describes it. **The mapping is not confirmed on hardware** (see below). Empty = every type. |
| `phy_filter` | string | 0.5.0. `cck`, `legacy`, `ht`, `vht`, `he` or `eht`: collect only frames of that PHY (`rate_n_flags` bits 10..8, version 2 layout). Empty = every PHY. |
| `width_filter` | int | 0.5.0. `20`, `40`, `80` or `160`: collect only frames of that width (`rate_n_flags` bits 13..11). Absent = every width. |

From 0.5.0 csid writes `csi_frame_types` and `csi_rate_n_flags_mask`/`_val` on
**every** session, open values included, and puts them back to open on every exit,
error paths included: the driver keeps them between sessions, and csid 0.4.1 never
writes them. The selection in force is in the sidecar `filter` block; an unfiltered
session keeps the `no-filter` fingerprint.

On hardware, 2026-12-02 (monad02 access point, monad03 station, ch149):

| Filter | Result |
|---|---|
| `width_filter = 80` alone, access point | 3,636 of 3,637 records HE80 996-tone from the station; one 52-tone record from the receiver fill address passed |
| `phy_filter = "he"` with `frame_types = ["qos-data"]`, station | every 52-tone legacy record removed, HE records kept |
| `frame_types = ["beacon"]` alone, station | HE data records from the access point fell from about 100 Hz to 6.2 Hz but did not vanish; legacy records 0.85 Hz against a 10 Hz beacon rate. **Not the named type only.** |

`phy_filter` and `width_filter` select as documented. `frame_types` selects
something, but not exactly the named types; treat it as unconfirmed.

Wide widths (80/160 MHz) require a centre frequency. `csid` derives it from the
built-in channel-group tables and **rejects a channel that is not a member of a
valid group**, so an impossible capture fails at `validate` time. Run
`csid caps` to print the tables.

### `[capture]`

| Key | Type | Notes |
|---|---|---|
| `mode` | string | `passive` (ambient traffic), `inject` (passive capture **plus** the paced monitor-mode injector configured under `[inject]`), `sta` (associated client, `[sta]`) or `ap` (this node's own access point, `[ap]`). The sidecar records it as `capture_mode` from 0.5.0. |
| `duration` | duration | Human format: `30s`, `10m`, `4h`. Omit to run until stopped. systemd's `RuntimeMaxSec` remains the outer bound. |
| `max_queue_mb` | int | Default 256, must be > 0. Memory the queue to the disk writer may hold. It fills only while the card does not accept writes. When it is full, new records are dropped and counted in `summary.loss.queue_dropped`. |

### `[inject]` (only read when `capture.mode = "inject"`)

Transmits paced 802.11 data frames on the monitor interface — the campaign's
illumination source. Replaces the hostapd soft-AP arm, whose multicast queue
released frames in beacon-aligned bunches (measured 2026-07-27: inter-arrival
p50 15.3 ms at a commanded 40 ms, CV 2.6); injection leaves only CSMA between
the pacing loop and the air. Works on any band the radio can tune, including
5 GHz with the fleet's default driver (`lar_disable=1`), where the iax firmware
asserts on an access-point start. (With patch 0024 and `lar_disable=0` a 5 GHz
access point does run, see `[ap]`; injection on a channel the firmware then
keeps NO-IR is refused by mac80211, so a capture node keeps the default.) The payload carries a
sequence number and TX wallclock stamp, and the close-time sidecar records
`summary.inject = {sent, errors, skipped}`, so the receiver-side delivery
fraction is `receiver records ÷ sent`.

| Key | Type | Notes |
|---|---|---|
| `rate_hz` | int | 1..=1000. Absolute-deadline paced; missed slots are skipped, never bunched. |
| `frame_bytes` | int | 64..=1500. 802.11 MPDU size (radiotap not counted). |
| `src_mac` | string | Source MAC — the analysis sentinel receivers filter on. |
| `dst_mac` | string | Broadcast by default (unACKed, loss visible). |
| `bitrate_mbps` | int | Legacy OFDM only (6/9/12/18/24/36/48/54), via the radiotap RATE field, so receivers see the 52-tone `legacy_ofdm` class on both bands. CCK rates are rejected — they carry no CSI. |
| `seq_in_mac` | bool | Default `false`. **Retention test only.** Writes the frame's sequence number into the last three bytes of `src_mac` (addr2; addr3 keeps the fixed address), so each CSI record names the frame it came from. Needs a locally administered unicast `src_mac`, such as `02:4d:4e:00:00:00`. Every frame then looks like a new transmitter to the census, the burst metric, csiscope and time transfer, so never set it on an illuminator whose data will be analysed. |

A retention test: set `seq_in_mac` on one node, capture passively on another, then
run on the receiver's files, in capture order:

```sh
csid retention <segment>/capture.csiq.zst --prefix 02:4d:4e --sent <summary.inject.sent>
```

It prints the retained share, the duplicates, the longest gap and the gap lengths.
Without `--sent`, loss before the first and after the last received frame is not
visible. `sender unknown` counts records whose address the firmware replaced by its
fill: a `lost` close to that number is not evidence of loss.

### `[ble]` — BLE co-capture

Runs a **passive** LE scan on the same node, for the whole session, stamping
each received advertisement with the same `unix_ts_ns` clock the CSI records
carry. That shared clock is the entire point: the calibration analysis joins
BLE observations onto CSI analysis windows with no offset to estimate.

Two artefacts land in the session directory and ship with it:

| File | Role |
|---|---|
| `ble_scan.jsonl` | Durable, append-only, crash-safe — the BLE analogue of `capture.raw`. Pruned by `csid-prune` after a verified sync. |
| `ble_rssi.parquet` | The contract artefact the analysis side reads. Written at session close from the log. |

`ble_rssi.parquet` columns, in order — **this is a schema contract**
(`ble-rssi/4`; a rename is a version bump. `/2` added the three `lab_*`
columns, `/3` added `company_id`, `/4` added `oui`):

| Column | Parquet type | Notes |
|---|---|---|
| `unix_ts_ns` | INT64, required | Host wallclock, same source as the CSI record stamp. |
| `host` | STRING, required | Capturing node. |
| `session_id` | STRING, required | csid session id — sessions concatenate without bookkeeping. |
| `adapter` | STRING, required | e.g. `hci0`. |
| `device_hash` | STRING, required | `hex(SHA-256(salt ‖ addr_type ‖ addr)[:hash_bytes])`. |
| `addr_kind` | STRING, required | `public` · `random_static` · `rpa_resolvable` · `rpa_non_resolvable` · `random_reserved` · `public_identity` · `random_identity` · `unknown`. |
| `pdu_type` | STRING, required | `adv_ind` · `adv_direct_ind` · `adv_scan_ind` · `adv_nonconn_ind` · `scan_rsp` · `unknown`. |
| `rssi_dbm` | INT32, **optional** | Null encodes the controller's "RSSI unavailable" sentinel rather than writing 127 dBm. |
| `lab_uuid` | STRING, optional | Canonical UUID of a matched lab identity frame; null for every bystander. |
| `lab_participant_key` | INT32, optional | Bytes 12–13 of the lab UUID. |
| `lab_session_key` | INT32, optional | Bytes 14–15 of the lab UUID. |
| `company_id` | INT32, optional | Bluetooth SIG company identifier opening the first Manufacturer Specific Data structure (AD 0xFF), e.g. 76 = Apple, 6 = Microsoft. Null when there is none. The manufacturer payload after it is not read. |
| `oui` | STRING, optional | IEEE OUI (`aa:bb:cc`, the top 24 bits) of a public address (`addr_type` 0x00, or 0x02 for a resolved public identity). Null for every random address, which has no OUI. The device-specific 24 bits are not stored. |

The advertising **channel index** (37/38/39) is not a column: the HCI
Advertising Report does not carry it on any Bluetooth version.

**Addresses are never stored.** A 32-byte salt is drawn from the OS CSPRNG at
session open, held only in memory, and discarded at close — it is not in the
sidecar, the log, or the parquet. So a pseudonym is stable within a session
(per-device RSSI series work) and unlinkable across sessions (cross-session
tracking is impossible by construction). Because phones use rotating private
addresses, **distinct `device_hash` values are an upper bound on devices, not a
device count** — use `addr_kind` to bound the stable-identity population.

**The continuous archive (`csid ble-continuous`) salts differently.** Its
segments are aligned to the wall clock (`index = floor(unix_s / segment_s)`),
and every node derives the salt of a segment from that UTC day's fleet key:

```text
salt           = HMAC-SHA256(day_key(d), "csid-ble-fleet-salt/1" ‖ segment_s_be64 ‖ index_be64)
day_key(d + 1) = SHA-256("csid-ble-fleet-ratchet/1" ‖ day_key(d))
```

So inside one segment an address has the same pseudonym on every node, and
per-device RSSI can be compared across nodes. Across segments the salt
changes, and without the day's key the pseudonyms stay unlinkable. Each node
holds only today's key, in a root-only file (`--fleet-key`, default
`/etc/csid/ble-fleet.key`, mode `0400`):

```text
csid-ble-fleet-key/2
day <utc day number>
key <64 hex characters>
```

At the first segment of a new UTC day the node moves the chain forward and
rewrites the file atomically before it uses the new key. The step is one-way,
so a finished day's salts cannot be derived again by anyone who did not keep a
copy of that day's key. That includes the one-time seed every node starts
from: delete it once the fleet is enrolled. A frame whose day is before the
file's day (the node booted in the past, before chrony stepped it) gets a
random salt and a `hash_scope = "segment"` seal. A jump of more than 366 days
is treated as a broken clock and leaves the file alone. The scanner refuses to
start without the file, or when group or others can read it. The segment
length must divide a day, so no segment spans two keys.

The seal (`ble-continuous/2`) records `hash_scope = "fleet-segment"`, the
segment index, `key_day` and a public `key_id` fingerprint of the day's key,
so a reader can check that all nodes of a segment used one key. Segments
sealed as `ble-continuous/1` carry a random salt per node and must never be
joined across nodes.

The scan is always passive; there is no knob to make it active. An active
scanner would transmit `SCAN_REQ` from this node, identifying it to the room
*and* injecting 2.4 GHz energy into the band the CSI capture is measuring.

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | Default `false`. |
| `adapter` | string | `hci<N>`. |
| `required` | bool | `false` (default): a scanner that will not start is logged, recorded as `summary.ble.status = "failed"`, and the CSI capture continues. `true`: the session fails at setup — use this for calibration sessions where a capture without BLE anchors is worthless. |
| `scan_interval_ms` | float | 2.5–10240 ms. |
| `scan_window_ms` | float | ≤ `scan_interval_ms`. Equal values = continuously listening. |
| `hash_bytes` | int | 4–32. Default 8 → 16 hex characters. |
| `restart_after_s` | float | Silence budget before the scanner is torn down and re-opened. Backs off exponentially (to 16×) across consecutive restarts that yield nothing, so a genuinely empty room does not churn the adapter all night. |
| `backoff_s` | float | Delay between restart attempts. |
| `gap_alert_s` | float | Observation gaps longer than this are counted into `summary.ble.gaps_over_alert`. |
| `flush_every` | int | Durable-log flush cadence in records (also flushed every 2 s). |

Health is reported three ways, because the readiness audit's finding was that
silent degradation is the real risk:

- `systemctl status` gains a `· ble <n> obs, <x> Hz` suffix, so a scanner that
  stopped producing is visible without opening the spool;
- the journal logs `ble scanning` every 10 s with the rate, restart count and
  worst gap;
- `summary.ble` in `metadata.json` grades the channel `ok` / `degraded`
  (restarted, errored, gapped, or short rows) / `failed` (no observations at
  all), alongside the raw counters.

**`bluetoothd` shares the adapter.** `csid` uses an `HCI_CHANNEL_RAW` socket, so
a running `bluetooth.service` performing its own discovery will change the scan
parameters underneath it. On a capture node, mask the service or leave the
adapter unmanaged. `csid doctor` reports whether a passive scan starts cleanly.

### `[timesync]` — time transfer over the illumination stream

Records the transmit stamp both of this lab's transmitters already put inside
their payloads, beside this node's own receive stamp. That turns illumination
into a time-transfer channel: `csid fleet skew` differences two nodes' receive
stamps for the *same* transmitted frame, so the transmit instant cancels exactly
and the inter-node skew estimate is **not** bounded by the round-trip time that
bounds `csid fleet clock`. Full argument: [time-transfer.md](time-transfer.md).

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | Off by default. Opens one extra `AF_PACKET` socket and one extra thread on the monitor interface. |
| `required` | bool | Fail the session at setup if the receiver cannot start. Set it on profiles whose analysis **pools nodes** — a capture with no measurable inter-node skew cannot be certified against gate G4b's 250 ms budget. |
| `flush_every` | int | Durable-log flush interval in rows (also flushed on a 2 s timer). |
| `ftm_tolerance_us` | int | How near a CSI record must be to a received frame to be credited with its `ftm`. Default 2000 µs, far below the 40 ms inter-frame spacing at 25 Hz, so a pairing is unambiguous. Validation rejects anything above 20 000 µs. |
| `one_way_floor_us` | int | Upper bound on the minimum one-way delay. Widens the reported phone-offset interval; **never** changes the fit. Default 5000 µs, from this fleet's measured 10.6 ms management RTT with `wlan0` power-save off. |

Artefacts: `time_transfer.jsonl` (durable) and `time_transfer.parquet` (schema
`time-transfer/1`, the contract `monad_knowledge.csi.timesync` reads).
`summary.timesync` in `metadata.json` grades the channel `ok` / `degraded` /
`failed` and carries the diagnosis counters — in particular `protected_frames`,
which is large with `rows_app` zero when the experiment SSID is **not open**: a
monitor-mode receiver cannot read an encrypted payload, so the phone's stamps
are invisible from the air (`collectord` still sees them, as a real UDP peer).

`rx_stamp_source` is the field to read first. `userspace` means `SO_TIMESTAMPNS`
was refused and every receive stamp carries the scheduler's wake-up jitter —
the same order as the skew being measured. Such a session must not be pooled
with `kernel`-stamped ones.

### `[census]` — frame census: who is on the air

The CSI record's own source address (header offset 68) is written by the
**firmware**, and on this hardware it reads as the fill `ef:be:ad:de:ad:de`
for most of a session: csid 0.2.0 captures show the eduroam BSSIDs for the
first ten to twelve minutes after open and never again, on every host checked,
while the frame rate holds (2026-09-04). The driver holds the real `addr2` on
a side channel and its author left the copy disabled because the CSI
completion is not frame-aligned with the MPDU path. So a transmitter census
must be read from the frame itself, in user space. This is that census.

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | Off by default. One `AF_PACKET` socket and one thread on the monitor interface, shared code with `[timesync]`. Not available with `capture.mode = "sta"` or `"ap"`. |
| `top_n` | int | Busiest transmitters and beaconing BSSIDs named in `summary.census`. Default 32. |
| `max_transmitters` | int | Distinct transmitters tracked for the session total; beyond it `distinct_capped` is set rather than the table growing without bound on a channel full of randomised addresses. Default 4096. |
| `record_bfi` | bool | 0.7.0, default off. Write every VHT/HE compressed beamforming report the census labels, whole (radiotap + MPDU), to `bfi.bin` (magic `CSIDBFI1`; per record: kernel ns, kind 1 VHT / 2 HE, length, frame). Needs `enabled`. Counts in `summary.census.bfi_recorded`/`bfi_dropped`/`bfi_bytes` (`bfi_bytes` includes the 8-byte magic: it is the file size). NDP announcements are neither written nor counted. |
| `bfi_max_mb` | int | 0.7.0, default 1024. Size cap of `bfi.bin` in MiB (1–16384); reports past it are counted as dropped, not written. |

Artefact: `frame_census.jsonl` (schema `frame-census/1`), one line per
`(minute, transmitter, bssid, kind, subtype, sounding)` with `frames` and
`protected` counts. Nothing per frame is kept and no payload is decoded.
`summary.census` carries the totals and three counters that matter for
beamforming-feedback sensing: `ndpa` (NDP announcements, the sounding
trigger), `vht_bfi` and `he_bfi` (compressed beamforming reports, which the
VHT and HE action categories send in the clear). `ndpa` without `*_bfi` means
the access points sound and nobody answers unprotected.

While the census runs, each closed minute is also summarised to
`/run/csid/census-minutes.json` (`csid-census-minutes/1`, the last five
minutes): counts and the session's channel, no address. `csiscope
--uplink-minutes` puts each new minute on the stream heartbeat.

### `[survey]` — channel survey on the management radio

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | Off by default. At session open and again at close, run `iw dev <interface> link` and `iw dev <interface> scan` and record both in the sidecar under `survey.at_open` / `survey.at_close`. |
| `interface` | string | The **management** radio (default `wlan0`). Validation refuses the capture interface or the monitor: a scan retunes the interface it runs on. |
| `timeout_s` | int | Wall-clock bound on one `iw` call. Default 20. |
| `max_bss` | int | BSS entries kept per survey, strongest first. `bss_total` says how many were heard. Default 64. |

A survey never fails a session: a scan that could not run lands in the
document as `error`, beside whatever was still readable. An access point that
changed channel during the session shows as a different frequency at close.
`csid survey --interface wlan0 [--json]` prints one on demand.

### `[sta]` — associated capture (only read when `capture.mode = "sta"`)

CSI from the frames an access point sends **this** node while it is a client
of that access point (IP-139 C6). No monitor interface is created and no tune
is commanded: the link owns the channel and the width, both are read off the
association (`iw link`, `iw info`) and the sidecar marks
`radio.observed = true` with the `bssid` and `ssid` that owned them.
`[radio].channel` and `[radio].width` are required by the schema and **not
read** in this mode unless csid associates itself (`manage = true`), where
`channel` pins the frequency. `[timesync]` and `[census]` are refused, because
both need the monitor interface.

| Key | Type | Notes |
|---|---|---|
| `require_assoc` | bool | Default `true`: an interface that is not associated fails the session at setup. `false` waits up to a minute for the supplicant, then fails. An empty capture that looks like a quiet channel is the failure this refuses. |
| `ssid` | string | Refuse a link to any other SSID. Empty accepts whatever is associated. Required with `manage`. |
| `bssid` | string | Refuse a link to any other BSSID. Empty accepts whatever is associated. |
| `manage` | bool | 0.5.0. Default `false`: the supplicant is the operator's. `true`: csid runs its own `wpa_supplicant` on `[radio].interface` (WPA2-PSK, `scan_freq`/`freq_list` pinned to `[radio].channel`), waits up to 45 s for `CTRL-EVENT-CONNECTED`, and stops it at close. |
| `passphrase` | string | 0.5.0. WPA2 passphrase, 8..=63 ASCII. Never written to the sidecar. |
| `power_save` | bool | 0.5.0. Default `false`. In one pair of whole-session counts (monad03 to monad02, 2026-12-02) the access point recorded 408 CSI records for 2,014 station datagrams with power save on, and 2,146 for 2,013 with it off. That is consistent with power save batching the station's frames into fewer PPDUs; n = 1. |

### `[ap]` — access-point capture (only read when `capture.mode = "ap"`)

0.5.0. CSI from the frames the stations of **this** node's own access point
send it. No monitor interface is created; the channel and width are read off
the access point (`iw info` on `[ap].interface`) and the sidecar marks
`radio.observed = true` with its BSSID and SSID. `[timesync]` and `[census]` are
refused.

**Driver prerequisite.** The AX210 runs a 5 GHz access point only with the iax
driver built with monad-knowledge patch 0024 and loaded with
`options iwlwifi lar_disable=0`. The fleet's capture default (`lar_disable=1`,
the upstream IAX bypass) leaves the regulatory domain to the kernel, the
firmware keeps every 5 GHz channel closed to an access point, and the session
fails at the warm-up with the reason. `csid regdom` shows the state.

**What `manage = true` does, in this order, and why.** Measured on monad02,
2026-12-02, firmware 78:

1. Brings `[radio].interface` up and keeps it up. The firmware restarts when the
   last interface of the radio goes down.
2. Creates `[ap].interface` (type AP) on the same radio. `hostapd` on the station
   interface itself cycles it; with a scan-learned country the channel is NO-IR
   again before the first beacon.
3. Warms the regulatory state up until the channel may initiate radiation. After
   a firmware start every 5 GHz channel is NO-IR. `scan` scans on the station
   interface (one scan sufficed); `country` sends the country with the vendor
   command; `none` only checks. For SK both opened channels 149-165 and left
   36-48 NO-IR (`IR-CONCURRENT`) and 52-144 radar. A vendor-set country is
   replayed by the driver after a firmware restart, until reboot; a
   scan-learned one is not.
4. Runs `hostapd` (WPA2-PSK) and waits for the beacon, then reads the access
   point back.

All of it is undone at close, and on every error path.

| Key | Type | Notes |
|---|---|---|
| `manage` | bool | Default `false`: observe an access point that already beacons on `interface`. |
| `interface` | string | Default `ap0`. Must differ from `[radio].interface`. |
| `ssid` | string | Required with `manage`. In observe mode, refuses an access point with any other SSID. |
| `passphrase` | string | WPA2, 8..=63 ASCII. Never written to the sidecar. |
| `phy` | string | Default `he`. `ht`, `vht` or `he`: the highest generation offered. |
| `regulatory` | string | Default `scan`. `scan`, `country` or `none`. |
| `country` | string | Two capitals, required with `regulatory = "country"`. |
| `warmup_timeout_s` | int | Default 45, 5..=300. |
| `ftm_responder` | bool | Default `false`. `ftm_responder=1` in hostapd: answer 802.11mc FTM ranging requests. On 2026-12-02 a monad03 AX210 ranged to the monad02 access point (`iw dev wlp1s0 measurement ftm_request`, request line `<bssid> bw=80 cf=5745 cf1=5775 asap ftms_per_burst=8`): status SUCCESS, raw RTT 151,911 and 154,700 ps at 8.27 m surveyed, so uncalibrated by about 98 ns. csid does not run the initiator. |
| `dhcp_range` | string | 0.7.0, default empty (no DHCP). `"start,end[,netmask][,lease]"`, e.g. `"10.149.0.100,10.149.0.200,255.255.255.0,10m"`. Runs `dnsmasq` on `interface` for the session, after `[link].address` is set, and stops it at close. The pool must lie inside `[link].address`'s subnet and must not contain that address. DHCP only: no DNS (`--port=0`), and an empty router and DNS option, so a client gets an address and no default route over this network (a phone keeps mobile data as its way out; not yet tested on a phone). `--quiet-dhcp`: no transaction is logged. Needs `dnsmasq` on the node, with the packaged `dnsmasq.service` disabled. |

**At close** an access point session writes two tables before it stops
`hostapd`:

- `summary.link_stations`: the last `iw dev <ap> station dump` row of every
  station of the session (MAC, connected and inactive time, packets, retries,
  failures, last and average signal, both bitrates verbatim), from the 10 s poll
  below and a last poll at close. `last_seen_unix` is the poll that read the
  row, so its counters are up to 10 s older than the station's departure. After
  a reassociation they cover the last association only. The field is absent when
  `iw` never answered, and an empty list means that no poll listed a station.
  Before 0.13.0 this was one reading at close, without `last_seen_unix`: a
  station that left earlier is missing there, and a failed `iw` is an empty list.
- `summary.dhcp_leases` (with `dhcp_range`): every lease dnsmasq held (MAC, IP,
  expiry in Unix seconds, absent for an infinite lease). The client's hostname
  is in dnsmasq's lease file and is deliberately not kept: on a phone it is
  often the owner's name. A lease that expired before close is not listed.
  dnsmasq's own log (errors only) is copied to `dnsmasq.log` in the session
  root.

**During the session** (0.8.0) an access point session polls both tables every
10 s and keeps `summary.link_clients`: one record per MAC that was ever
associated or leased, with the last leased IP, the first and last poll that saw
it associated (`first_assoc_unix`, `last_assoc_unix`), `assoc_polls` (times
10 s is about its time associated), `associations` (absent at the previous
poll, or a `connected time` that fell), the first and last poll that saw its
lease, and the largest `rx packets`. Use it, not `summary.dhcp_leases`, to
join a client that left early to its frames. A poll whose `iw` call fails counts
as no reading (0.13.0), not as a departure. No hostname is read. Times are the
node clock in Unix seconds.

The dnsmasq child binds UDP 67, so `csid@.service` carries
`CAP_NET_BIND_SERVICE` in its capability bounding set (0.8.0). A unit from 0.7.0
lacks it, and a `dhcp_range` session under that unit fails when dnsmasq starts.

`[radio].channel` and `[radio].width` set the access point (HT20, HT40±, 80MHz
on 5 GHz; 160 MHz is refused). An 80 MHz HE access point on ch149 centres on
5775 MHz (`vht_oper_centr_freq_seg0_idx = 155`).

### `[link]` — address, traffic and power of an associated capture

0.5.0. Read in `sta` and `ap` mode, refused in the others.

| Key | Type | Notes |
|---|---|---|
| `address` | string | IPv4 CIDR put on the link interface for the session (`ap0` in `ap` mode). Removed at close. From 0.7.0 the session is refused when this subnet overlaps an address on any other interface: the link's route would shadow that interface's, and on the management interface the node would drop off the network. |
| `peer` | string | IPv4 address of the other end. |
| `traffic_hz` | int | UDP datagrams per second to `peer`:9, 0..=2000. Absolute-deadline pacing, missed slots skipped. The socket is bound to `address`, so the stream cannot leave through the management radio. Totals in `summary.link_traffic`. |
| `payload_bytes` | int | Default 200, 16..=1400. |
| `tx_power_dbm` | int | Fixed transmit power, 0..=30. The AX210 firmware lists 22 dBm for every 5 GHz channel; the kernel database allows 13 dBm in SK on 5725-5875 MHz. Set it on both ends. Read back into `link.tx_power_dbm`. |
| `fixed_rate` | int | 0.10.0. Fixed transmit rate towards every peer, as a `rate_n_flags` version 2 word (TOML accepts hex: `0x15400` = HE, 80 MHz, MCS 0, one stream, antenna A, LDPC). Written to the driver's per-peer `fixed_rate` file once per association and released (`0`) at close. A refused write is counted in `summary.link_rates`, never fatal. Each end fixes only the frames it sends, so set it on both ends. Absent = the firmware's rate scaling. Asked value in `link.fixed_rate_set`. |

**The rate log (0.10.0).** Every associated session writes `link-rates.jsonl` in
the session directory: every 10 s, one line per peer with the signal, the
`tx bitrate` and `rx bitrate` of `iw station dump`, the retry counters and the
driver's `rs_data` (`rs_fixed_rate`, `rs_last_tx`). A station logs its access
point; an access point logs every station. `summary.link_rates` counts the lines
and the polls per rate wording for each peer, and the journal gets a
`link rate changed` line when a peer's wording changes. This is the record of
which width a link sounded at, which the capture's tone counts show only
afterwards.

**What the paced stream gives.** An idle link carries beacons and little else.
With a stream on both ends (monad02 access point, monad03 station, ch149 80 MHz
HE, 2026-12-02), each end recorded about one CSI record per datagram: 102.1 Hz
at the access point for 100 Hz sent, 203.2 Hz for 200 Hz. The rate control
chooses the PPDU width per frame and it varied between runs: 996-tone HE80
records at 93 Hz in one, 242/484-tone HE20/HE40 in the next. Records are 2×1,
or 2×2 when the sender used two streams. The width is not commanded in 0.5.0.

**Pinning the rate does not help on this link.** The driver exposes a per-station
`fixed_rate` file (`/sys/kernel/debug/ieee80211/phyN/netdev:<if>/stations/<mac>/fixed_rate`,
a `rate_n_flags` version 2 word). Pinning HE 80 MHz two streams on both ends, at MCS 3
(`0x1D413`) and then MCS 0 (`0x1D410`), cut delivery from about 102 Hz to 2–4 Hz on both
ends at −80 dBm, and the traffic thread skipped about 2,700 slots. csid 0.5.0 therefore
leaves the rate to rate control and does not expose the knob.

From 0.10.0 the knob is `[link].fixed_rate`, off by default. The two-stream result
above stands. The one-stream word (`0x15400`) is not measured yet, and neither is a
link stronger than −80 dBm. Read `summary.link_rates` and the record rate of a short
session before a long arm uses it.

The transmit power and the power-save state set for a session are put back at close
(`txpower auto`, and the power-save state found before the session).

A profile pair that ran on 2026-12-02:

```toml
# access point (monad02)
[radio]
interface = "wlp1s0"
channel   = 149
width     = "80MHz"
[capture]
mode = "ap"
[ap]
manage     = true
ssid       = "monad-ap-test"
passphrase = "<8..63 characters>"
regulatory = "country"
country    = "SK"
[link]
address      = "192.168.77.1/24"
peer         = "192.168.77.2"
traffic_hz   = 100
tx_power_dbm = 13

# station (monad03)
[radio]
interface = "wlp1s0"
channel   = 149
width     = "80MHz"
[capture]
mode = "sta"
[sta]
manage     = true
ssid       = "monad-ap-test"
passphrase = "<same>"
[link]
address      = "192.168.77.2/24"
peer         = "192.168.77.1"
traffic_hz   = 100
tx_power_dbm = 13
```

### `[stream]`

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | Off by default. |
| `transport` | string | `unix` is the hardened v1 path. `udp` requires `targets`. |
| `unix_socket` | path | `csid` *sends* here; a consumer binds it (`csid stream` does). |
| `targets` | string[] | `host:port` list for `udp`. |
| `max_queue` | int | Bounded queue depth. Larger tolerates longer consumer stalls at the cost of memory; overflow always drops rather than blocks. |

### `[burst]` — live burst statistic for the zone map

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | Off by default. Feeds the live thread even when `[stream]` is off. |
| `textfile_dir` | path | node_exporter textfile directory (default `/var/lib/node_exporter/textfile_collector`); the file is `csid_burst.prom`, replaced atomically once a minute. |
| `window_s` | float | Window length, default 2.0 (the decoder's motion window). |
| `min_frames` | int | Injector frames a window needs before its RSSI SD counts, default 100 (the decoder's `MOTION_MIN_PACKETS`). |

Series: `csid_burst_inj_rssi_sd_db{quantile="0.75"|"0.9"}` (dB), `csid_burst_windows`, `csid_burst_minute_start_seconds`. A minute with no qualifying window writes `csid_burst_windows 0` and no quantile samples.

`systemd/csid@.service` runs with `ProtectSystem=strict`, and its `ReadWritePaths=` does not name `textfile_dir`. Add the directory in a drop-in (`ReadWritePaths=-<textfile_dir>`), or every write fails read-only and csid logs one warning per session. The monad-knowledge fleet role does this in `fleet-policy.conf.j2`.

### `[export]`

| Key | Type | Notes |
|---|---|---|
| `on_close` | bool | Write `capture.csiq` at session end. You can always run `csid export <session>` later — the raw capture is retained until pruned. |

## Session output

```text
/var/lib/csid/<host>_<experiment>_<YYYYmmdd-HHMMSS>/
├── capture.raw      # lossless driver-native bytes (source of truth)
├── capture.csiq        # self-describing container (if export.on_close)
├── ble_scan.jsonl      # BLE durable log        (if [ble].enabled)
├── ble_rssi.parquet    # BLE interchange        (if [ble].enabled)
├── time_transfer.jsonl # time-transfer log      (if [timesync].enabled)
├── time_transfer.parquet # time-transfer interchange
├── markers.jsonl       # block boundaries       (if `csid marker` was used)
├── sensing.csv         # sensing ledger         (if [sensing].enabled)
├── sensing-labels.csv  # CSI record → setup/instance labels (if [sensing].enabled)
└── metadata.json       # the sidecar — full provenance
```

## Environment variables

| Variable | Effect |
|---|---|
| `CSID_LOG` | `tracing` filter, e.g. `debug`, `csid::engine=trace`. Overrides `-v`. |
| `NOTIFY_SOCKET` | Set by systemd; enables `sd_notify`. Absent → no-op. |
| `WATCHDOG_USEC` | Set by systemd `WatchdogSec=`; `csid` pings at a third of it. |
| `JOURNAL_STREAM` | Set by systemd; selects structured journald logging over stderr. |

## 802.11bf-shaped sensing: `[sensing]`

Only read with `capture.mode = "ap"` or `"sta"`, on a link with `[link].address` and
`[link].peer`. Off unless `enabled = true`.

IEEE 802.11bf splits a measurement into a setup, paced measurement instances and a
termination. One station is the initiator, the other the responder, and each setup
and each instance has an ID. csid keeps that structure and carries it in UDP datagrams
on the link: a setup request (the parameters), a setup response, one SI2SR sounding
per instance, one SR2SI sounding back (with `exchange = "both"`), and the termination.
The standard's NDP sounding, its NDPA and its SIFS timing live in firmware and are not
reachable from the host, so each sounding here is an ordinary QoS data frame whose PHY
and width the link's rate control picks. It is 802.11bf-shaped, not compliant.

Either end may initiate. The access point as initiator resembles the standard's
trigger-based case, the station as initiator its non-trigger-based case. Run one
session on each end, the access point first. The initiator repeats its setup request
until the responder answers, so the order of the two session starts is otherwise
free.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `false` | Run a setup on this session's link. |
| `role` | string | `"responder"` | `initiator` or `responder`. |
| `exchange` | string | `"both"` | Initiator only. `si2sr`: initiator → responder soundings. `both`: the responder sounds back after each instance. The responder learns it from the setup. |
| `rate_hz` | int | `100` | Initiator only. Instances per second, 1–500. |
| `payload_bytes` | int | `200` | UDP payload of each datagram, 32–1400 (the 32-byte header included). |
| `port` | int | `4950` | UDP port on both ends. |
| `setup_timeout_s` | int | `60` | How long the initiator repeats its request before it gives up. A timeout leaves the session running with no instances and `setup = "timeout"`. |
| `join_window_us` | int | `2000` | Half-width of the label join's window around the median delay. Must be below half an instance period. |
| `multi_peer` | bool | `false` | 0.6.0, responder only. Answer a setup from any station on the link, one setup per station, each labelled against its own datagrams (`summary.sensing.peers`). `[link].peer` is still required but no longer filters. Each station needs its own `[link].address`. |
| `responder_lost_s` | int | `10` | 0.6.0, initiator with `exchange = "both"`. No SR2SI for this long: stop the instances, take a new setup ID and repeat the setup request until a responder answers (`summary.sensing.resetups`). `0` keeps the 0.5.0 behaviour. |

`[link].traffic_hz` must be `0` with `[sensing]`: the instances are the paced stream,
and a second stream would put unlabelled frames between them.

### The labels

Each end writes `sensing.csv` in the session root, a ledger of every sensing datagram
it sent or received, stamped with host CLOCK_MONOTONIC and the wall clock. Each time
csid exports a raw file — every segment as it seals, or the one root file of an
unsegmented session at close — it joins that file's CSI records from the peer
(transmitter MAC from the neighbour table) to the received datagrams. The labels go to
three places:

- **The container.** Each labelled record carries `SENSING` (TLV `0x30`, see
  `CSIQ-format-v1.md`), and the container's session block carries a `sensing_labels`
  group: what it holds, the join over its records, or the `error` that left it
  unlabelled.
- **`sensing-labels.csv`** in the session root, one row per label, for the lake
  (`lake sensing` in monad-knowledge) and for a re-export.
- **`summary.sensing`** in the root sidecar: the session totals.

The ledger is read forward once per session (a byte cursor, the rule of the BLE
slicer), so a 48-hour arm does not re-read it per segment.

| Column | Meaning |
|---|---|
| `segment` | Segment index, empty on an unsegmented session. |
| `unix_ts_ns`, `src_mac` | Name the record in `capture.raw` and the container. |
| `mono_us` | Header offset 200, verbatim. A firmware timer, not host CLOCK_MONOTONIC (below). |
| `ntone` | Tones of the record (52 / 242 / 484 / 996). |
| `kind` | `si2sr`, `sr2si`, `setup_request`, `setup_response` or `termination`. |
| `setup_id`, `instance_id` | The measurement setup and instance the frame belongs to. |
| `offset_us` | Record delivery minus datagram `recv`, host time, whole µs. |
| `peer_tx_unix_ns` | The sender's wall clock at send (another node's clock). |

`csid export <segment or session dir>` rebuilds the labels from this file, so a
re-derived container keeps them. If the file is gone, the container is written without
labels and its `sensing_labels.error` says so.

Size, measured on monad03 on 2026-12-02 over a 200 s session at 100 instances per second
with `exchange = "both"`: the ledger held 40,134 lines in 2.79 MB (about 14 kB/s, 50 MB
per hour) and the label file 19,984 lines in 1.88 MB (about 9.4 kB/s, 34 MB per hour).
Both ship with the session root.

A record from the peer that is not in the file is the link's other traffic (ARP, EAPOL,
management). Its counts by tone are in `summary.sensing.join.unlabelled_by_tones`.

The join converts each record's `unix_ts_ns` to host monotonic time through the
ledger's own clock pairs, so a wall-clock step moves only the records next to it. It
does not use the record's `mono_us`: in `ap` and `sta` sessions on monad02 and monad03
(2026-12-02) that field counted microseconds from the moment the access point started
its BSS, identically on both ends, and ran about 4 ppm slow against the host clock.

On a WPA2 link the labels exist only at the two endpoints. A third node in monitor
mode sees the transmitter address and an encrypted body.

### The sidecar block

`summary.sensing`: `role`, `setup` (`accepted`, `timeout` or `none`), `setup_id`,
`exchange`, `rate_hz`, `peer_mac`, `sent` and `received` per kind (datagrams handed to
or read from the socket, not frames on air), `ledger`, `labels_file`, and `join`:
`peer_records`, `labelled`, `duplicate` (a second record inside a datagram's window),
`unlabelled`, `events_without_record` (a datagram with no CSI record), the offset
quantiles, and `labelled_by_tones`, `unlabelled_by_tones` and `duplicate_by_tones`.
`window_us` is the window the join used: a responder caps the configured one below
half the period of the rate it agreed to in the setup. The join totals are summed over
every labelled file; the offset quantiles come from a bounded sample of all offsets.
`files_labelled` and `files_failed` count the containers written with and without
labels; `join_error` is the reason of the last failure. A file that could not be
labelled is still exported and shipped: the capture is never held back by a label.

# Changelog

All notable changes to `csid`, `csiq` and `csiscope` are recorded here. The
format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), the
version is the workspace version in `Cargo.toml`, and every capture node stamps
that version into its sidecar as `environment.csid_version`. That stamp is the
reason a bump is not cosmetic: the measurement lake groups sessions by it, and a
feature that ships under an unchanged number is invisible in the archive.

Versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html). A
sidecar or CSIQ field that is added with a serde default is a **minor** change;
a field whose meaning changes, or a schema identifier that bumps, is **major**.

The Python reader (`python/`, `csiq` on PyPI) carries its own version and its
own changelog in `python/README.md`.

## [Unreleased]

## [0.13.0] - 2026-12-29

**A sidecar field changes its meaning: `summary.link_stations`.** It keeps its
name and its row fields and gains `last_seen_unix`. A reader tells the two forms
apart by that field or by `environment.csid_version`. No schema identifier, CSIQ
field or profile key changes.

### Changed (breaking)

- **`summary.link_stations` lists every station of the session, not the stations
  at close.** It holds the last `iw station dump` row of each, from the 10 s
  client poll, with the poll's time in `last_seen_unix`. The single reading at
  close came after the stations had left: in all 54 access point sessions in the
  lake with a client, the last sighting is before the session end (median 63 s),
  and the table was empty.

### Fixed

- **A failed `iw station dump` is no longer an empty station table.**
  `summary.link_stations` is absent when no poll could read it. In
  `summary.link_clients`, one failed poll no longer adds an association.

### Not measured

- The new rows on a node. Unit-tested only.

## [0.12.1] - 2026-12-29

A patch release for csiscope's stream uplink. csid, the file formats and the
profile keys do not change.

### Fixed

- **csiscope: the stream uplink no longer reconnects every ~82 s.** The uplink
  closes a connection after 75 s without a byte from the server and relied on the
  server's PING. NATS does not ping a client that publishes, and the 5 s heartbeat
  is a publish, so every idle uplink dropped and reconnected: 862 to 1,054 times
  per node in 24 h on the fleet, since the first uplink deploy on 2026-12-06. Each
  heartbeat now also sends a client PING, and the server's PONG keeps the read
  alive. A real loss of the server is still detected within 75 s. With
  `--uplink-minutes` this also ends the repeated minutes that followed each of
  those reconnects. Delivery stays at least once.

## [0.12.0] - 2026-12-29

A minor release: per-minute counts of the frame census and of the BLE scan, live.
Two new runtime files with new schema identifiers (`csid-census-minutes/1`,
`csid-ble-minutes/1`) and two new csiscope flags, both off by default. The session
files, the sidecar and the profile keys do not change.

### Added

- **The closed minutes of the frame census and of the BLE scan, live**
  (`minute_live.rs`). Two new runtime files, `/run/csid/census-minutes.json`
  (`csid-census-minutes/1`) and `/run/csid/ble-minutes.json`
  (`csid-ble-minutes/1`), each with the last five closed minutes. A census
  minute holds the distinct probe-request transmitters, the beacons, the frames
  per type without the lab's injectors, the injectors' frames, the median RSSI
  of the other frames per antenna, and the session's id, run, profile, mode,
  band, channel and width. A BLE minute holds the distinct pseudonyms (public
  addresses and lab handsets left out) and how many were at -70 dBm or
  stronger. The definitions are those of the archive queries, so a threshold
  fitted on the lake applies to the live value. Counts only: no address and no
  pseudonym. A minute without a row is absent, never zero. No new profile key.
- **csiscope: those minutes on the stream heartbeat** (`--uplink-minutes`, off
  by default), under `census_minutes` and `ble_minutes`, each minute once per
  connection. After a reconnect the minutes still in the files are sent again:
  a reader stores them by node, session and minute.
- **csiscope: the BLE scan's live summary on the stream heartbeat**
  (`--uplink-ble`, off by default). With the flag, `stat.<node>` carries each
  new `/run/csid/ble.json` document (`csid-ble-live/1`) under the key `ble`:
  the count of address labels, the RSSI median, the advertisement rate and
  the histogram, once per document (one every 10 s) and never a stale one
  (older than 35 s). The document holds no address and no pseudonym, so
  nothing new leaves the node that a listener could tie to a device. It rides
  on the heartbeat, so it needs no lease, no new subject and no change to the
  server's permissions; a reader that does not know the key ignores it (the
  lab's controller reads the heartbeat with `dict.get`). It adds a few hundred bytes
  to one heartbeat in two. Unit-tested on a Mac; not run on a node.

### Not measured

- The two minute files and the two flags on a node.

## [0.11.0] - 2026-12-22

A minor release: csid counts what it loses. New sidecar fields with serde defaults
(`summary.loss`, and `socket_lost` and `socket_buffer_bytes` in `summary.timesync`
and `summary.census`), new profile keys (`capture.max_queue_mb`,
`inject.seq_in_mac`), new commands (`csid retention`, `csid import`) and two new
CSIQ type codes. No existing field changes its meaning.

### Added

- A station that does not associate now logs one structured `station
  association failed` event before it exits: the whole `wpa_supplicant` log,
  whether the last cached scan held the SSID (signal and frequency), how many
  BSS the cache held on the channel, whether the channel may initiate
  radiation, the regulatory domain and `iw dev <iface> link`. Before, the work
  directory holding the supplicant log was deleted on exit and the error kept
  only its last eight lines; on 2026-12-11 that was one line, and nothing said
  whether monad07 had heard the access point.
- `summary.loss` in the sidecar and `loss` in `/run/csid/status.json`: records
  lost between the driver and the disk, with the granted socket buffer, the
  overflow episodes, the messages the kernel dropped, and the peak and bound of
  the durable queue. A heartbeat that finds new losses logs a warning. A segment's
  own sidecar leaves the block out, because the counters belong to the session.
- `socket_lost` and `socket_buffer_bytes` in `summary.timesync` and
  `summary.census`: frames the kernel dropped because the packet socket was full. A
  packet socket gives no error for that, so nothing showed it. In a 90 s stall on
  2026-12-22 the time-transfer log missed more than half of its frames. New losses
  also log a warning. On a transmitting node the count includes looped-back own
  frames. Tested on loopback, not yet on a radio.
- `capture.max_queue_mb` (default 256): the memory bound of the durable queue.
- `inject.seq_in_mac` (default off) and `csid retention`: number the frames in
  their source address and count which of them became a CSI record. On 2026-12-22
  between monad09 and monad08: 99.22 % at 250 frames/s, 99.01 % at 1,000 frames/s.
- `kernel/`: a prototype of a common nl80211 interface for CSI, with a test in a
  virtual machine. csid does not use it.
- `csid import` and `csiq::foreign`: read a VesperCSI or FeitCSI record file into
  the common CSI record. `docs/record-profile.md` defines that record across
  tools. Tested on synthetic files in the documented layout, not yet on a file
  that either tool wrote.
- MediaTek captures: `csid import --tool msense-csi` (the monad-sense router tool)
  and `--tool router-csi-toolkit`. Two CSIQ fields carry what the Intel records do
  not have: `RADIO` (`0x50`) names the radio family and its clock, `TONE_INDEX`
  (`0x51`) names the subcarriers. Intel captures keep the same bytes. A csiq reader
  from before this change rejects a MediaTek record, because it has no `FTM`. Tested
  on one public GL-MT6000 capture (7,609 packets), not yet on our own router.

### Fixed

- A raw record with fewer samples than its header says is skipped and counted, and
  the export logs a warning. Before, it became a record with a wrong shape. A
  record with a malformed header no longer ends the read of the whole file.
- The CSI socket's receive buffer is requested with `SO_RCVBUFFORCE` and read
  back. The plain `SO_RCVBUF` was capped at `net.core.rmem_max`, so the kernel cut
  the 8 MiB request to 212,992 on a fleet node. A capped buffer now logs a warning.
  The packet sockets of time transfer and the frame census had the same fault with
  their 4 MiB request, and the same fix.
- A full CSI socket (`ENOBUFS`) no longer ends the session. It is counted and the
  capture continues.
- The durable queue is bounded in bytes. A card that stopped accepting writes
  could fill the node's memory; now new records are dropped and counted.

### Not measured

- The deployed form of this release. An earlier build of it ran on monad08 and
  monad09 on 2026-12-22 (`tests/node-loss/README.md`), without the packet-socket
  counters.

## [0.10.0] - 2026-12-11

A minor release: a rate log for every associated session and an optional fixed
link rate. One new file (`link-rates.jsonl`), two new sidecar fields with serde
defaults (`summary.link_rates`, `link.fixed_rate_set`) and one new profile key
(`[link].fixed_rate`). No existing field changes its meaning.

### Added

- `link-rates.jsonl` and `summary.link_rates`. Every `sta` and `ap` session
  polls the station table of its link interface every 10 s and writes one line
  per peer: signal, `tx bitrate`, `rx bitrate`, retry counters and the driver's
  `rs_data`. The journal gets `link rate changed` when a peer's wording
  changes. Reason: in the star cell of 2026-12-10 three stations on one profile
  sounded the access point at 80, 40/20 and 20 MHz, and nothing recorded the
  rate while the session ran (`summary.link_stations` is one reading at close,
  on the access point, and that root never closed).
- `[link].fixed_rate`: a `rate_n_flags` word written to the driver's per-peer
  `fixed_rate` debugfs file, once per association, and released at close. Off
  by default. A refused write is counted, never fatal.

### Not measured

- The fixed rate on hardware under this build. The firmware accepted two-stream
  words on 2026-12-02 and delivery fell to 2-4 Hz at -80 dBm
  (`docs/configuration.md`). The one-stream word `0x15400` has not run.
- The path of the debugfs files on a multi-link station (`link-<n>`). Both
  places are searched; only the plain station directory was seen on 2026-12-02.

## [0.9.1] - 2026-12-09

A patch release: the access point's DHCP server starts. No field, file or schema identifier
changes.

### Fixed

- An access point with `[ap].dhcp_range` did not start its DHCP server.
  dnsmasq got `--group=root`, so it called `setgroups`/`setgid`, which need
  `CAP_SETGID`. `csid@.service` does not grant that capability, so dnsmasq
  exited with status 5: "failed to change group-id to root: Operation not
  permitted" (monad02, 2026-12-08). csid now passes `--group=` (empty), so
  dnsmasq changes no group. It still runs as root (`--user=root`), and the
  unit's capability set is unchanged. The failure and the fix were reproduced
  with dnsmasq 2.91 on Ubuntu 24.04 in a container without `CAP_SETGID`.

## [0.9.0] - 2026-12-08

A minor release: node state on live records, a live summary of the BLE scan
(one new schema identifier, `csid-ble-live/1`), and a reworked csiscope. No
existing field changes its meaning.

The live stream changes; the files do not. `capture.raw`, the exported
`.csiq`, the sidecar (node state stays in `summary.node_state`) and every schema
identifier are unchanged, so the archive cannot tell a session captured under
this build from 0.8.1 except by `csid_version` — which is the argument for
releasing it under its own number.

One new runtime file: the continuous BLE scan writes `/run/csid/ble.json`. It
is not part of a session and is never shipped. The csiscope frame between its
server and its page changed (`emit_ms`, the `slow` section); both ship in one
binary, so only a cached page can meet the other version.

Everything below under csiscope was checked on a Mac against a replay of a
monad04 capture of 2026-12-06 and against files in the fleet's format. None of
it has run on a node.

### Added

- **Live records carry node state** (`nodestate::Pending`). The supervisor
  loop's node reading (SoC and radio temperature, throttle bits, spool free
  bytes, load; once per `export.node_state_seconds`, default 60 s) is handed to
  the next record the live publisher sends, as TLVs `0x40`–`0x44`. One reading
  reaches one record; every other record pays one atomic load in the publisher
  thread; the RX thread is untouched. The TLVs were allocated for this path
  (`sidecar::NodeStateSample`) and nothing filled them, so csiscope's Node
  panel, which reads `CsiRecord.node`, stayed at "no tick" on 0.8.1. The
  stream uplink forwards the same records, so NATS listeners get the readings
  too. Unit-tested hand-over and live-datagram round trip; not yet run on a
  node.
- **A live summary of the continuous BLE scan** (`ble_live.rs`, schema
  `csid-ble-live/1`). At its existing 10-second heartbeat the scan writes
  `/run/csid/ble.json` atomically: the number of address labels in the
  interval, the RSSI median, the advertisement rate, and a histogram of the
  labels by their strongest RSSI in 5 dB bins from −100 dBm
  (`IntervalStats::histogram`). The document holds no pseudonym, no address
  and no vendor. The count is an upper bound on devices, as the heartbeat's
  always was. A failed write is logged once and the scan continues. Before
  this the heartbeat reached the journal only, and the archive reaches a
  reader when a segment seals. Linux build and tests in `rust:1`; no real scan
  has written the file yet.
- **csiscope: frames are shown on the server's clock** (`emit_ms`, the
  playout queue in `ui/app.js`). Measured on monad04 through the intranet
  proxy on 2026-12-07 (389 s, 5 frames a second): the browser painted at
  120 Hz with no long task, the server assembled frames evenly (32 to 51
  records each), and the gap between arrivals had a median of 156 ms, a 95th
  percentile of 530 ms and a 99th of 842 ms. The page painted each frame on
  arrival, so the waterfall jumped and stood still. Each frame now carries the
  server time of its assembly; the page shows frames 700 ms behind that clock
  and releases the waterfall rows of a frame evenly over the frame's own
  interval. With jitter injected in the browser (arrival gaps p95 578 ms, max
  990 ms) the gap between released rows had a median of 7.9 ms and a 95th
  percentile of 9.9 ms. The cost is a display about 0.7 to 0.9 s behind the
  channel. Which hop makes the bursts is not known.
- **csiscope: signal strength over one hour, per transmitter and antenna**
  (`surround.rs`). RSSI of every record in 5-second bins, fed from ingest, 32
  transmitters at most. Three panels read it: *Signal strength* (both antennas
  of the selected transmitter), *Antenna imbalance* (antenna 0 minus
  antenna 1) and *Transmitters in range* (the eight busiest transmitters on
  one dBm axis, newest bin and one-hour range). Only transmitters that
  produce CSI records are seen, and the panel says so. A chain that reports
  −127 dBm is a gap, not a value. The public view aliases these MACs like
  every other MAC.
- **csiscope: channel occupancy** (`airtime.rs`, `--airtime`). Reads the
  `csid_airtime.prom` that csid writes once a minute: injector airtime against
  everybody else's, as a share of the minute on a logarithmic axis, two hours
  kept, with the radiotap RSSI median per antenna in the tooltip. A lower
  bound, since only decoded frames count. csid leaves the file behind when a
  capture ends, so a minute older than 200 s collapses the panel instead of
  showing as current. The parser is tested on the text monad04 served on
  2026-12-07.
- **csiscope: radio hardware** (`nicfile.rs`, `--nic-telemetry`). Reads the
  fleet's `nic_telemetry.prom`: driver, firmware, kernel module and chip
  temperature of the radio that produces the CSI, the channel, width and
  transmit power the driver reports (flagged when the records name another
  channel), regulatory domain, rfkill, and the state of the node's own network
  link. The radio-temperature tile falls back to this file when no node tick
  has arrived. The BSSID and SSID of the network link are never read.
- **csiscope: Bluetooth devices in range** (`blefile.rs`, `--ble-live`). Reads
  the scan summary above: the histogram and the count, beside the Wi-Fi
  transmitters. A summary older than 35 s collapses the panel. A test pins
  that csiscope reads the file csid's own writer produces. Checked with a
  hand-written file only.
- **csiscope: the pointer shows axis values on every line plot**, on an
  overlay drawn at the display rate. It is the position of the pointer on the
  axes, not the nearest data point.

### Changed

- **csiscope: the public view runs at 10 frames a second** (5 before). The
  analysis is shared, so the rate costs one analysis per tick whatever the
  audience. Its cost on a capturing node is not measured.
- **csiscope: slow arrays leave the per-frame payload** (`wire::SlowHeader`).
  The scattered-power series was 11.5 KB of each 32.8 KB public frame on
  monad04 and changes once per 30-s block. It, the signal-strength history and
  the occupancy history now travel in a trailing f32 section that a client
  gets on its first frame and again only when a revision hash changes. The
  frame contract test reads these arrays under `slow.f32.*`.
- **csiscope: the scope is three views** — Now, Channel, Diagnostics (keys 1,
  2, 3; the choice is in the URL hash) — in place of one scroll of 2.5 screens
  with four group headings. Now is laid out as one screen from 1101 × 620 px
  upward (checked without a scroll at 1728 × 941 and 1280 × 800). A panel
  outside the current view is not drawn. The top strip has less room beside
  the view tabs, so a tile keeps its width and the strip cuts the last ones.
- **csiscope: the public view has no rail.** The server fixes every analysis
  setting there, so 14 of 16 rail controls were disabled. The two a viewer can
  change (colour ramp, phase view) are in the top bar.
- **csiscope: a panel with nothing to show is its title and one sentence**
  (node state without a tick, the band plan outside 2.4 GHz, and every new
  panel without its source) instead of an empty axis.
- **csiscope: axis titles are in the plot margins.** They were drawn inside
  the plot area, over the RSSI lines and the metronome bars.
- **csiscope: the page writes text and markup only when they change**, and
  three readouts pad their numbers to a fixed width. On the replay: 74 DOM
  changes a second against about 260 on the deployed 0.8.1, and 4.7 layout
  shifts a minute against about 100. The two figures come from different
  captures, so they are an indication, not a controlled comparison. Table
  clicks moved to one delegated listener per table.

### Fixed

- **csiscope: presentation mode hid its own exit.** The button now stays on
  screen and reads `exit`; Escape still leaves the mode.
- **csiscope: the colour-ramp legend reallocated its canvas on every frame.**
  It redraws when its ramp, limits or size change.

## [0.8.1] - 2026-12-06

A patch release: csiscope (scattered power, node state, record labels) and one
`csid-sync` fix. No CSIQ, sidecar, profile key or schema identifier changes, and
no `csid` capture code changed since 0.8.0, so a capture made under this build
is indistinguishable from 0.8.0 in the archive except for `csid_version`. The
fleet ran `143b489` (these csiscope changes, still stamped 0.8.0) from 6 Dec.

### Added

- **csiscope: scattered power per injector link, live** (`scattered.rs`). The
  statistic the thesis estimator reads, ported from
  `monad_knowledge/csi/scattered.py` with the 30-s block recipe of the thesis
  series: injector frames only (`02:6d:6f:6e:*`, legacy 52-tone, two chains),
  the four lowest tones dropped, every 10th frame with its next one, state
  selection, alignment, noise from the pairs, incoherent share in 10-s and
  30-s sub-blocks, times the mean RSSI. Fed from the ingest thread, reduced on
  its own thread when a block closes, six hours kept per link. Parity with the
  package is a test on a fixture the package computed
  (`tests/fixtures/scattered-parity.json`). One 750-pair block costs 184 ms on
  an Apple-silicon Mac (`cargo bench -p csiscope -- scattered/`) and 457 ms on
  monad04 (one block, 7,424 frames, 2026-12-06 21:38 UTC, read from the panel's
  `cost` column): about 1.5 % of one core per link.
- **csiscope: node state** (`node.rs`). A reader for the `NodeState` field of
  CSIQ records (radio and SoC temperature, throttle bits, spool, load): a plot
  of both temperatures, the throttle bits decoded, the radio's temperature on
  the strip. **Corrected 2026-12-06:** this entry first said the ticks were in
  every live datagram. They are not. `csid` samples node state into the
  session summary only (`engine.rs`, `node_sampler`) and writes no record's
  `node` field, so the panel stays at "no tick" until `csid` attaches its
  readings to records.
- **csiscope: record labels.** Looped-back own transmissions (`mono_us`
  absent), the `rate_n_flags` bandwidth and antenna words, the measured chains
  (RSSI other than −127 dBm) and the 802.11bf sensing labels (TLV `0x30`),
  counted over the window. The public view removes the sensing setup and
  instance ids and aliases the link MACs like every other MAC.
- **csiscope: the page in four labelled groups** — device-free estimate, the
  channel, signal diagnostics, what the radio delivered — with two new strip
  tiles (links with a value, radio temperature).

### Fixed

- **csiscope: the talker table's `capture` button threw on every click.** It
  called `pinMacFilter`, which went with the console's write surface. The
  button is removed; what the radio records is `csid`'s configuration.
- **`docs/dashboard.md` described a console that no longer exists**: a Config
  tab that wrote files and drove `systemctl`, a Sessions tab, a working
  `--read-only` and a loopback-only fleet. Rewritten against `server.rs`, with
  the intranet path through the control host.
- **`csid-sync` ships orphaned segments.** A `-segNNNN` directory with payload
  and no `metadata.json` was skipped without a word on every pass, so it never
  reached the bucket and `csid-prune` (which reclaims only marked directories)
  never freed it. On monad09 the September-October reboot loop left such
  directories: one checked, `…20261028-115748-seg0002`, is absent from the
  bucket while its seg0001 is there, and the node sat at the prune floor. Such
  a directory now ships, once it is not the live session and has been quiet for
  `CSID_SYNC_STALE_MINUTES`, under the v2 key its session's sidecar gives
  (`…/session=<base>/segment=NNNN/`), and is marked. No sidecar is written into
  it. A segment whose session has no sidecar is named on stderr and counted as
  skipped. The summary line counts orphaned segments. `tests/sync.sh` test 15.
  Script change only: it reaches a node with the next `--tags csid` deploy.

## [0.8.0] - 2026-12-03

No sidecar field changes meaning and no schema identifier bumps; the new field
has a serde default, and a 0.7.0 profile parses unchanged. A minor bump because
`summary.link_clients` is new: under an unchanged number the lake could not
tell these sessions from 0.7.0. The fleet ran `f3fe6a8` (0.7.0) from
2026-12-03. `bbf6c0e` ("NATS compatibility") changed `crates/csid/src/ble.rs`
after that deploy and ships in this release; its entry is owed by its author.

### Added

- **`summary.link_clients`: every client of an access point over the whole
  session** (`capture.mode = "ap"`). A thread reads the station table
  (`iw dev <ap> station dump`) and, with `[ap].dhcp_range`, dnsmasq's lease file
  every 10 s, and keeps one record per MAC: the last leased address, the first
  and last poll that saw it associated, the polls it was associated, the
  associations seen (absent at the previous poll, or a `connected time` that
  fell), the first and last poll that saw its lease, and the largest
  `rx packets`. One last poll runs at close while the access point still runs.
  `summary.link_stations` and `summary.dhcp_leases` are read at close only, so a
  phone that left long before the close was in neither: on a 20 h open-day
  session with 10-min leases, nearly every phone. No hostname is read or kept.
  Times are Unix seconds on the node clock. Unit-tested merge only; not yet run
  on hardware.

### Fixed

- **`csid@.service` gains `CAP_NET_BIND_SERVICE`.** The unit runs as root with a
  capability bounding set, and the dnsmasq child of `[ap].dhcp_range` (0.7.0)
  inherits that set. Without the capability dnsmasq cannot bind UDP 67, and the
  access point session fails 500 ms after dnsmasq starts. Found by reading the
  unit, not on hardware: 0.7.0 DHCP has not run on a node yet.

## [0.7.0] - 2026-12-03

No sidecar field changes meaning and no schema identifier bumps; every new key
and field has a serde default, and a 0.6.0 profile parses unchanged. Nothing
here is measured on hardware yet; the numbers below are from unit tests.

### Added

- **Beamforming reports kept whole: `[census].record_bfi`** (default off) and
  `[census].bfi_max_mb` (default 1024). Every VHT (action category 21) and HE
  (category 30) compressed beamforming report the frame census already labels
  is appended, unparsed, to `bfi.bin` in the session root: an 8-byte magic
  `CSIDBFI1`, then per report the kernel receive time (ns), the kind (1 VHT,
  2 HE), the length and the frame exactly as captured (radiotap header, then
  the MPDU), so the RSSI, rate and channel of each report travel with it and the
  decoding is entirely offline. NDP announcements are counted, never written.
  Past the size cap a report is counted (`summary.census.bfi_dropped`), not
  written. The sidecar gains `summary.census.bfi_recorded`, `bfi_dropped`,
  `bfi_bytes`. `census::read_bfi` reads the file back. A profile that sets
  `record_bfi` without `[census].enabled` is refused. This is the passive half
  of 802.11bf on infrastructure that already exists: a campus access point
  that sounds its clients produces these reports in the clear, with no
  transmitter of ours on the air. The reports carry client addresses, like
  `frame_census.jsonl` already does. `bfi_bytes` is the file size, magic
  included. An NDP announcement is neither written nor counted as dropped.
- **DHCP on a managed access point: `[ap].dhcp_range`** (default empty, no
  DHCP). `"start,end[,netmask][,lease]"`; csid runs `dnsmasq` on the access
  point interface after `[link].address` is set, as a guarded child like
  `hostapd`, and stops it at close. DHCP only: no DNS (`--port=0`) and an empty
  router and DNS option, so a client gets an address and no default route over
  the lab network; a phone keeps mobile data as its way out (unit-tested
  argument list only; not yet tried on a phone). The pool must lie in
  `[link].address`'s subnet and exclude that address, and only `ap` mode
  accepts the key. Built for the open-day phone stream: a phone joins the
  access point and streams to `collectord` on it.
- **`summary.dhcp_leases`**: the leases dnsmasq held at close (MAC, IP, expiry).
  No hostname is kept anywhere: dnsmasq runs with `--quiet-dhcp`, and the
  hostname field of the lease file is dropped, because on a phone it is often
  the owner's name. dnsmasq's error log is copied to `dnsmasq.log` in the
  session root. Needs `dnsmasq` on the node with its packaged service disabled.

### Changed

- **A link subnet may not overlap another interface's.** An `ap` or `sta`
  session refuses to start when `[link].address` overlaps an IPv4 address on
  any other interface (`ip -o -4 addr show`, loopback excluded). The connected
  route `ip addr` adds for the link would shadow that interface's route, and on
  the management interface (`wlan0`, which roams between networks, so this is
  checked per session) the node would drop off the network for the session.
  0.5.0 and 0.6.0 put the address on without looking.
- **`csid-sync` files link sessions under their own role.** A sidecar with
  `capture_mode` `ap` or `sta` now ships to `role=ap` or `role=sta` in the v2
  key; 0.5.0 and 0.6.0 put both under `role=observer`. Every other mode keeps
  the profile rule, `inject` included: the `*-tx` and mesh injectors stay
  under `observer`. monad-knowledge `scripts/migrate_capture_layout.py`
  (`v2_role`, `--rekey-v2`) holds the same rule and moves sessions shipped
  before this release.

## [0.6.0] - 2026-12-03

No sidecar field changes meaning and no schema identifier bumps. Every new
profile key and sidecar field has a serde default, and a 0.5.0 profile parses
unchanged. One behaviour changes by default: an **initiator with
`exchange = "both"` now gives up on a silent responder after 10 s** and asks for
a new setup, where 0.5.0 sent instances until the session ended
(`responder_lost_s = 0` keeps the old behaviour). None of this is measured on
hardware yet; every number below is from unit tests.

### Added

- **Several stations per access point: `[sensing].multi_peer`** (responder
  only). The responder answers a setup from any station on the link, keeps one
  setup per station (setup ID, exchange, agreed rate, keyed by the station's
  address), answers each on its own address, and labels each station's CSI
  records against that station's own datagrams. The sidecar gains
  `summary.sensing.peers` (address, MAC, setup, rate, datagrams received, the
  station's own join) and the container's `sensing_labels` names every labelled
  station in `peers` instead of `peer_mac`. A unit test with two stations whose
  datagrams interleave 5 ms apart labels all 12 records to the right station.
- **The ledger names each line's peer.** `sensing.csv` gains a trailing
  `peer_ip` column (`LEDGER_HEADER`). A 0.5.0 ledger without it still reads, as
  one peer.
- **A responder that leaves: `[sensing].responder_lost_s`** (initiator, default
  10, 0 = never). With `exchange = "both"`, no SR2SI for that long stops the
  instances, takes a new setup ID and repeats the setup request until a
  responder answers, with no deadline (a rotated or rebooted access point can
  come back). `summary.sensing.resetups` counts it. This closes the 0.5.0 open
  defect that an initiator kept sending after its responder had left.
- **The access point's station table: `summary.link_stations`** (`capture.mode
  = "ap"`). Read from `iw dev <ap> station dump` at close, before the access
  point is torn down: MAC, connected time, inactive time, packets, retries,
  failures, last and average signal, both bitrates in the driver's wording. A
  station that left earlier is not listed.
- **`csid validate --all`**: every `*.toml` in the experiments directory, one
  line each, exit non-zero naming each failure. One process for the catalogue,
  where a deploy started csid once per profile.

## [0.5.0] - 2026-12-02

No sidecar field changes meaning and no schema identifier bumps. The new sidecar
fields (`capture_mode`, `link`, `summary.link_traffic`) and the new profile keys
all have serde defaults, and a 0.4.1 profile parses unchanged. Two behaviours
change for every session, not only for the new modes:

- csid now **writes the CSI collector filters on every session** (`csi_frame_types`,
  `csi_rate_n_flags_mask`, `csi_rate_n_flags_val`), open values included, and puts them
  back to open at close. 0.4.1 never wrote them, so a value another tool left in the
  driver thinned every later session without a trace.
- The sidecar `filter` block is now **populated** from the profile. An unfiltered session
  keeps the `no-filter` fingerprint, so it pools with the archive of 0.2.0 to 0.4.1.

The access-point mode needs the iax driver with patch 0024 and
`options iwlwifi lar_disable=0` (monad-knowledge `infra/drivers/csi/iax/`). On the
fleet's default driver (`lar_disable=1`) every 5 GHz channel stays closed to an access
point and the mode fails at its regulatory warm-up, with the reason.

### Added

- **Access-point capture: `capture.mode = "ap"`** (`link.rs`, `[ap]`). CSI from the frames
  the stations of this node's own AX210 access point send it. With `[ap].manage = true`
  csid brings the access point up and stops it at close: it keeps the station interface
  up, creates `[ap].interface` (default `ap0`) on the same radio, warms the regulatory
  state up until the channel may initiate radiation (`regulatory = "scan"`, `"country"`
  or `"none"`), and runs `hostapd` (WPA2-PSK, `phy = "ht" | "vht" | "he"`, 20/40/80 MHz on
  5 GHz). Without `manage`, csid observes an access point that already beacons on
  `[ap].interface`. Measured on monad02, 2026-12-02 (firmware 78): `AP-ENABLED` on ch149
  at 80 MHz HE from a cold boot on both regulatory paths, with no firmware assert. The
  order is not optional: after a firmware start every 5 GHz channel is NO-IR, and
  `hostapd` on the station interface itself cycles it and loses a scan-learned country
  before the first beacon.
- **Managed station association** (`[sta].manage`, `[sta].passphrase`,
  `[sta].power_save`). csid runs its own `wpa_supplicant` on the capture interface for
  the session, pinned to the frequency of `[radio].channel`, waits for
  `CTRL-EVENT-CONNECTED`, and stops it at close. Power save is off by default and the state
  found before the session is put back at close. In one pair of whole-session counts, a
  station that sent 2,014 datagrams with power save on gave the access point 408 CSI
  records, and 2,146 for 2,013 with it off; that is consistent with power save batching
  frames into fewer PPDUs (n = 1).
- **Link address, paced traffic and transmit power** (`[link]`). An address on the link
  interface for the session, a UDP stream to `peer` at `traffic_hz` (absolute-deadline
  pacing, missed slots skipped, counters in `summary.link_traffic`), and
  `tx_power_dbm` (given back to the driver with `txpower auto` at close). On a 100 Hz and
  a 200 Hz stream both ends recorded about one CSI record per datagram (102.1 Hz and
  203.2 Hz at the access point). The rate control picks the PPDU width per frame: the same
  link gave 996-tone HE80 records in one run and 242/484-tone HE20/HE40 records in the
  next, with 2×2 matrices when the sender used two streams. Pinning the rate instead (the
  driver's per-station `fixed_rate`, HE80 two streams at MCS 3 and at MCS 0) cut delivery
  to 2–4 Hz at −80 dBm, so it is not exposed.
- **`[ap].ftm_responder`**. Adds `ftm_responder=1` to the hostapd configuration. A
  monad03 AX210 ranged to the monad02 access point with `iw ... measurement ftm_request`
  (raw RTT 151,911 and 154,700 ps at 8.27 m surveyed, uncalibrated). csid does not run
  the initiator.
- **CSI collector filters** (`[radio].frame_types`, `[radio].phy_filter`,
  `[radio].width_filter`). PHY generation and width over `rate_n_flags` version 2, and
  frame types by name (bit `(subtype << 2) | type` of the firmware's 64-bit map, as the
  driver header describes it). On hardware `width_filter = 80` alone kept 3,636 of 3,637
  records at HE80, and `phy_filter = "he"` (with `frame_types = ["qos-data"]`) removed
  every 52-tone legacy record. `frame_types = ["beacon"]` alone did **not** isolate
  beacons (HE data records fell from about 100 Hz to 6.2 Hz, legacy records were 0.85 Hz
  against a 10 Hz beacon rate), so the frame-type mapping is unconfirmed.
- **`csid regdom`**. Shows whether LAR is on, the country of the capture radio, and per
  band the channels on which it may run an access point. `--set <CC>` sends
  `IWL_MVM_VENDOR_CMD_SET_COUNTRY` (with `NLA_F_NESTED` on the vendor data, which kernel
  6.8 requires and `iw vendor send` does not set). A country set this way is replayed by
  the driver after a firmware restart, until reboot; a scan-learned country is not.
- **Sidecar** `capture_mode` (all sessions), `link` (role, interface, managed, phy,
  regulatory method, FTM responder, and read back from the radio: self-managed, country,
  transmit power, power save, address, peer, rate) and `summary.link_traffic`.

- **SCD4x CO2 / temperature / humidity recorder** (`env.rs`, `csid env-continuous`,
  `csid env-probe`). Reads a Sensirion SCD4x on Linux i2c-dev (`/dev/i2c-1`, address 0x62),
  independently of Wi-Fi arms, into wall-clock aligned segments
  `{host}_env-continuous_{ns}/samples.jsonl` sealed by `session.json` (`env-continuous/1`,
  rows `env-sample/1`, each with `ts_unix_ns` and `mono_ns`). ASC is set in sensor RAM at
  every start (`--asc off` by default) and read back into every seal; `persist_settings` is
  never sent. The daemon is the only bus owner and writes `csid_env_*` textfile metrics
  itself. Command codes, timings and conversions cite the SCD4x datasheet v1.5 (July 2023);
  its Table 11 and Table 18 example CRCs are typos, and the tests pin the Table 37 algorithm.
  No bus or no sensor is a wait, not an exit: the daemon logs the reason once, publishes
  `csid_env_sensor_up 0` and looks again every 30 s; a sensor silent for 60 polls has its
  segment sealed and the daemon waits again. It exits only when its segment root is not
  writable. Reason: CO2 responds to people, not phones (monad-knowledge, 2026-11-02).
- **`csid-sync` upload bandwidth limit with a per-upload trial arm** (`scripts/csid-sync`).
  `CSID_SYNC_BWLIMIT` (an rclone rate, empty = off) and `CSID_SYNC_BWLIMIT_PERCENT` (0-100,
  default 100): each upload gets `--bwlimit` with that probability, by an independent draw,
  and with a limit set every start line ends `(bwlimit <rate>)` or `(bwlimit off)`. Malformed
  values exit 2. Reason: `monad-knowledge` IP-183 Phase 5 tests whether a slower upload removes
  the AX210 desense; random assignment per upload keeps both arms on one node, the same days
  and the same access-point channel plan. `tests/sync.sh` test 13.
- **`csid-sync` logs the end of each upload** (`scripts/csid-sync`). After every successful
  `rclone copy`, ship or re-ship, it prints `csid-sync: shipped <dir> in <N> s`. Reason: an
  upload over the on-board `wlan0` next to the capture channel costs the AX210 frames for
  60-90 s, and `monad-knowledge` IP-183 masks those windows in the lake. Before this line the
  end was the next csid-sync line, 53-61 s late on monad05 (2026-11-01). `tests/sync.sh`
  checks both lines.
- **Live burst statistic for the zone map** (`[burst]`, `burst.rs`). Off by default. When
  `enabled = true`, the live publisher thread computes, per 2-s window, the sample SD of the
  strongest-chain RSSI of the injector's frames (`02:6d:6f:6e:*`, at least `min_frames` = 100,
  the lake decoder's `inj_rssi_sd`), and at each minute boundary writes the minute's p75 and p90
  to `<textfile_dir>/csid_burst.prom` by atomic rename: `csid_burst_inj_rssi_sd_db{quantile=…}`,
  `csid_burst_windows`, `csid_burst_minute_start_seconds`. Absent quantiles emit no sample. Windows
  are aligned to the Unix epoch, not to the decoder's block grid, and the decoder's phase-step
  gate is not applied, so the live value and the lake value are close but not identical. The live
  channel is now fed when streaming **or** burst is on; with streaming off, records are parsed for
  the burst writer only. Reason: `monad-knowledge` study `2026-10-26-csi-burst-features` (upper
  quantiles of this statistic track the in-room device count at least as well as the median level,
  with half the floor noise relative to their response).
- **Session length from the environment** (`csid run`, sidecar `duration_s` and
  `duration_source`). `csid run --duration` also reads `CSID_DURATION`, which the fleet's
  `csid@` unit takes from `/etc/csid/run.env` beside `CSID_RUN_ID`. The sidecar records the
  length the session was asked for (`duration_s`) and whether it came from the profile or an
  override (`duration_source`); both fields are absent when the session runs until stopped and
  in every older sidecar. Reason: arms that run one profile for 0.6 to 48 h rewrote `duration`
  in the deployed TOML before each run (`monad-knowledge`, 2026-11-02), so the file on the node
  no longer said what the profile declares.
- **802.11bf-shaped sensing over a link** (`[sensing]`, `sensing.rs`, sidecar
  `summary.sensing`). On an `ap` or `sta` session, one end is the initiator and the other
  the responder: a setup request and response with a setup ID, paced instances with an
  instance ID (SI2SR, and SR2SI back with `exchange = "both"`), and a termination, all as
  UDP datagrams on the link. Each end writes `sensing.csv` (every datagram, host monotonic
  and wall clock) and joins its CSI records from the peer to the received datagrams.
  Measured on monad02 (AP) and monad03 (station),
  ch149, 80 MHz HE, 100 Hz, 60 s, both directions: with the access point initiating, the
  station labelled 5,913 of 6,020 peer records and the access point 5,946 of 6,052; with
  the station initiating, 5,989 of 6,070 and 6,017 of 6,114. Of each end's received
  datagrams, 10 to 48 had no CSI record. Of the other peer records, 50 to 66 per end fell
  outside every window (other traffic, 52- and 242-tone at the access point, mostly 52-tone
  at the station), and 31 to 43 per end were a second record inside one datagram's window
  (mostly 242-tone at the access point, mostly 52-tone at the station; cause not
  established). `summary.sensing.join` keeps the two apart by tone count. Not compliant
  with IEEE 802.11bf: no NDP, no NDPA, no SIFS timing, which are firmware work on the
  AX210. The record's own `mono_us` is not used for the join: on a link it is a firmware
  timer that starts with the BSS (see `docs/configuration.md`, `[sensing]`).
- **`SENSING` (TLV `0x30`): the label is in the capture** (`csiq` `SensingLabel`,
  `tlv::T_SENSING`; Python `csiq.SensingLabel`; `csiq_fast` record tuple). The first code
  of the range the spec reserved for 802.11bf, so no version bump: both reference readers
  skip a label version they do not know, or a value shorter than 24 bytes, and keep the
  record. csid labels each raw file as it exports it, every segment at seal and an
  unsegmented session at close, reading the ledger forward through a byte cursor. Each
  container's session block carries `sensing_labels` (TLV, version, segment, setup, the
  join over its records, or the `error` that left it unlabelled), so a reader can tell
  "not a sensing frame" from "this writer does not label". Every label also goes to
  `sensing-labels.csv` (now with `segment` and `peer_tx_unix_ns`), and `csid export`
  rebuilds the labels from it, so a re-derived container keeps them or says it lost
  them. `summary.sensing` gains `files_labelled` and `files_failed`. On monad03 (station,
  initiator, 200 s in four segments) and monad02 (access point, responder, unsegmented),
  2026-12-02: every container's `0x30` count equalled its `sensing_labels.join.labelled`
  and its rows in the label file (5,998, 6,014, 6,012 and 1,959 per segment; 19,165 in
  the access point's one file), and no labelled record was missing from the label file.

### Changed

- **Collector filters are written on every session and reset on every exit**
  (`debugfs.rs` `FilterResetGuard`, `engine.rs`); see the note at the top of this version.
  On the default driver, a 30 s passive (`exp-chan-48`) and a 30 s inject
  (`explore-illum-payload-00-tx`) bench on monad03 both passed, recorded
  `filter.fingerprint = "no-filter"`, and left the knobs open.

### Fixed

- **`MONO_US` is documented as what it is: a firmware timer, not host `CLOCK_MONOTONIC`.**
  Documentation only (`docs/CSIQ-format-v1.md`, `csiq` `raw.rs`/`tlv.rs`/`record.rs`, the
  Python reader); no byte on disk changes. The driver never writes header offset 200; the
  firmware does. Measured 2026-12-02 on monad02/monad03: the zero is the creation of the
  monitor interface, or the start of an access point's BSS, which an associated station
  shares (AP and station agreed to 9 ms; two monitor sessions on one interface kept one
  zero; the host had booted six hours earlier). Within one interface lifetime it still
  survives a host clock step. Its zero moves on a reboot, an `iwlwifi` reload or a new
  interface, and it must not be compared with a host monotonic stamp.
- **`csid_burst.prom` parses again.** The writer repeated `# HELP`/`# TYPE` for
  `csid_burst_inj_rssi_sd_db` once per quantile. The textfile collector rejects a second HELP
  line for a family and drops the whole file, so no `csid_burst_*` series reached Mimir. Each
  family now has one HELP and one TYPE line.
- **One session directory can no longer reset a node in a loop.** From
  2026-10-15 monad09 rebooted about every 7 minutes: every boot `csid-sync`
  started uploading the same never-closed root, the ext4 journal stalled, PID 1
  missed the SoC watchdog and the board reset before rclone returned, so the
  next boot started the same upload again. `csid-sync` now records each upload
  under `CSID_SYNC_STATE_DIR` (default `/var/lib/csid-sync`) before it starts
  and clears the record when rclone returns. A directory with
  `CSID_SYNC_MAX_INFLIGHT` (default 2) starts that never returned is
  quarantined: skipped, logged as `QUARANTINED` on every pass, left unmarked so
  `csid-prune` keeps it, and counted in `csid_sync_quarantined_dirs` when
  `CSID_SYNC_TEXTFILE_DIR` names a textfile-collector directory. A copy that
  fails and returns does not count. Delete the directory's file under
  `inflight/` to try it again. `tests/sync.sh` pins the ledger, the quarantine
  and the release.

## [0.4.1] - 2026-10-15

No sidecar field changes meaning and no schema identifier bumps; the new
summary field has a serde default. Sessions recorded on this build are
grouped apart from 0.4.0 in the lake by `environment.csid_version`.

### Fixed

- **The session summary no longer undercounts when `csid-prune` has stripped
  segments of the running session.** The close-time `summarize` re-read every
  segment's `capture.raw` and skipped the ones the prune pressure pass had
  already deleted, so from 2026-10-05 the root `records` of 36 sessions was
  short by 169.9 M records while every segment was intact on S3, and the FTM
  span unwrapped across the gap made a correct capture read as a clock seam.
  A pruned segment is now counted from the summary its sealer wrote into its
  `metadata.json` (which prune always keeps), and when any segment is counted
  that way the session rate is records over the sum of the per-segment spans.
  The time-transfer ticks of such a segment cannot be recovered.
- **`csid-sync` now uploads sessions whose process died.** A directory left at
  `"status": "capturing"` by an OOM, a reboot or a power loss was skipped
  forever, so `csid-prune` could never free it and the cards parked at the
  prune floor (23 roots and 25.5 GB on monad03 on 2026-10-14). It now ships
  once it is not the live session (`/run/csid/status.json`) and nothing in it
  has changed for `CSID_SYNC_STALE_MINUTES` (default 120). Its sidecar is not
  edited. This replaces the manual `csid-rescue-unshipped` playbook.
- **`csid-sync` re-verifies what it shipped.** A marked directory that still
  holds payload is checked against the bucket on every pass and copied again
  to the key in its marker if any local file is missing or differs there.
  `tests/sync.sh` pins both rules and runs in CI beside `tests/prune.sh`.

### Added

- `summary.segments_from_sidecar` (session sidecar, serde default, absent when
  zero): how many segments the session summary counted from their sealed
  sidecar instead of their `capture.raw`.
- Segment sidecars now carry `summary.empty_records`, so a pruned segment
  still contributes its all-zero records to the session count.

## [0.4.0] - 2026-09-27

The BLE fleet-key salts and the schema bumps below are breaking. Before 1.0,
SemVer moves the minor number for a breaking change, so this is 0.4.0. Every
change in this release was already on master before the two durability fixes
were added; builds of master between 0.3.1 and this release stamped
`csid_version = "0.3.1"` although they carried them.

### Fixed

- **The exported container is durable before the segment says `complete`.**
  `export::convert` now flushes the `BufWriter` through `into_inner`, so an
  error in the last flush is returned rather than dropped, and then fsyncs the
  container and its directory (`export::make_durable`). Before, only
  `capture.raw` was fsynced. Nodes that reset 30-95 s after a scheduled stop
  rebooted with a `complete` sidecar, an intact raw and a `capture.csiq.zst`
  that was 0 B or partly zero-filled, and `csid-sync` shipped it: 15
  `walk-abba-48-night` tail segments on 2026-09-24..26, readable only from
  their raw. A reset before the sidecar lands now leaves the segment
  `capturing`, which `csid-sync` does not ship.
- **The sidecar is durable, not only atomic.** `Sidecar::write` fsyncs the
  temp file before the rename and the directory after it. Two tail segments
  whose nodes reset first on 2026-09-24/25 are missing from S3 entirely, which
  is consistent with a renamed sidecar lost in the page cache.

### Changed (breaking)

- **`csid ble-continuous` salts from a daily fleet key.** Every node derives
  the salt of a segment as `HMAC-SHA256(day_key, "csid-ble-fleet-salt/1" ‖
  segment_s ‖ index)`, `index = floor(unix_s / segment_s)`, so one address has
  one pseudonym on every node inside a segment and pseudonyms can be joined
  across nodes. `day_key` is the UTC day's key of a chain every node starts
  from one seed and moves forward itself: `day_key(d+1) =
  SHA-256("csid-ble-fleet-ratchet/1" ‖ day_key(d))`. Moving forward rewrites
  the key file atomically before the new key is used, so a finished day's key
  is gone and that day cannot be linked again. A frame whose day is before
  the chain's day (a node that booted in the past) gets a random salt and
  `hash_scope = "segment"`; a jump of more than 366 days is treated as a broken
  clock and leaves the chain alone. Segments are wall-clock aligned (:00 and
  :30 for `30m`), the segment length must divide a day, the first segment
  after a start is shorter, and the index is read from each frame's own
  timestamp. `--fleet-key` (default `/etc/csid/ble-fleet.key`) is the chain
  file `csid-ble-fleet-key/2` (`day <n>` / `key <64 hex>`); the scanner refuses
  to start without it and refuses a file readable by group or others. The
  in-session scanner (`csid run`) keeps its random per-session salt.
- **Seal `ble-continuous/2`.** `hash_scope` is `"fleet-segment"` (was
  `"segment"`), and a `salt` block carries `scheme`, `key_schedule`,
  `segment_s`, `segment_index`, `key_day`, `key_id` (a 4-byte public
  fingerprint of that day's key), `nominal_start_utc`, `nominal_end_utc` and
  `persisted: false`. Every `/1` field keeps its name and meaning. The footer
  of `ble_rssi.parquet` gains `salt_derivation`, `salt_segment_s`,
  `salt_segment_index`, `salt_key_day` and `salt_key_id`, and
  `pseudonym_scope` states the scope.
- **`ble_rssi.parquet` is `ble-rssi/4`: new nullable `oui` column.** The IEEE
  OUI (`aa:bb:cc`) of a public address (`addr_type` 0x00 or 0x02); null for
  every random address, which has none. The other 24 address bits are never
  stored. `/1`–`/3` files read with `oui` null.
- **Do not join `/1` segments across nodes.** Their salts are random per node,
  so equal hashes across nodes in `/1` data are coincidences.
- **CI publishes the fleet's binaries.** The `cross-build aarch64` job is
  replaced by `pi release (aarch64)` on native `ubuntu-24.04-arm` (pinned: the
  node image is Ubuntu 24.04, glibc 2.39). It tests `csiq`, `csid`,
  `csiscope` and `collector` on aarch64, builds them, and uploads
  `csid-aarch64-<commit>` (`csid`, `csiscope`, `collectord`, `SHA256SUMS`,
  `COMMIT`, `GLIBC`, `VERSION`, 90 days). monad-knowledge's `roles/csid`
  installs that artifact; nodes no longer compile. `fmt` and `clippy` are now
  separate jobs, so a style or lint failure no longer hides the test result.
- **Lint fixes that had kept CI red.** `rawsock::FRAME_BUF` is now the one
  buffer size the census and time-transfer receivers use (each had its own
  copy, and the shared one was dead code under `-D warnings`); one test builds
  its `InjectConfig` with struct-update syntax. `cargo fmt --check` (15 files)
  and clippy in `csiscope` (4 × `neg_cmp_op_on_partial_ord`, 1 ×
  `unnecessary_cast`) still fail; the `!(a < b)` forms may be deliberate NaN
  handling and were left alone.

### Added

- **BLE heartbeats carry the interval statistics blescand used to log.** The
  in-session `ble scanning` line and the continuous `continuous BLE scanning`
  line now both carry `devices` (distinct pseudonyms in the 10 s interval),
  `devices_total` (distinct pseudonyms since the salt was drawn: the session
  for `csid@`, the 30-minute segment for `csid-ble`) and `rssi_median` (omitted
  when no report in the interval had an RSSI). The continuous line also gains
  `rate_hz`. The monitoring stack's `monad_ble:*` recording rules read these;
  before this, the continuous owner logged only a cumulative `observations`.
- **`BLE segment sealed`** is logged once per continuous segment after its
  `session.json` is durable, with `rows` and `devices_total`. These two
  entries are journal fields only.
- **`ble_rssi.parquet` gains `company_id` (schema `ble-rssi/3`).** The 16-bit
  Bluetooth SIG company identifier that opens the first Manufacturer Specific
  Data structure of an advertisement (Apple 0x004C, Microsoft 0x0006, …), or
  null. It gives a vendor breakdown of the population and no identity: every
  device of a manufacturer shares it, and the manufacturer payload after it is
  still not read. The durable log carries it as an optional field, so older
  logs keep parsing. The footer adds `csid.company_id_source`. The continuous
  segment sidecar now takes its `observations_schema` from the same constant,
  where it was a literal. A schema identifier bump is a **major** change under
  the policy above.

## [0.3.1] - 2026-09-16

Three defects found while reading why the fleet's matrix arms reported
failure on 2026-09-15 and 2026-09-16 with every node capturing.

### Fixed

- **`session-quality --locate-only` no longer fails on a foreign sidecar.**
  It parsed every `metadata.json` in the spool and propagated the first parse
  error. monad05 held a zero-byte sidecar from a session opened on a full disk
  on 2026-08-18, so from 2026-09-15 20:12 UTC every matrix arm whose
  comparison transmitter was monad05 died at its locate step after both
  cohorts had started (entries 2026-09-15-07, -08 and 2026-09-16-02). The
  locate now opens only directories named `_<profile>_`, skips segment
  directories (`-segNNNN`, which repeat the root's run id and would have
  become a second match at the first rotation), and logs an unreadable
  sidecar by path instead of failing.
- **The sidecar is written atomically** (temp file plus rename). `fs::write`
  truncates and then writes, so ENOSPC or a crash between the two left an
  empty `metadata.json` that `csid-sync`, `csid-prune` and `session-quality`
  each misread in a different way.

### Changed

- **The journal heartbeat ticks every 60 s and names its run.** The cadence
  was `WATCHDOG_USEC / 3`, so raising `WatchdogSec` to 900 s on 2026-09-06
  silently moved the `capturing` line to every 300 s; the
  `monad_csi:capture_active` recording rule and the arm playbooks' verify
  step were both sized for the old value. The line now carries `run_id` and
  `session_id` as fields (`F_RUN_ID`, `F_SESSION_ID` in the journal), so a
  Loki reader can count liveness per planned run rather than per unit.

## [0.3.0] - 2026-09-04

Three instruments added after the transmitter identity in the CSI header was
found to go dark ten minutes into every 0.2.0 session (see the diary of
2026-09-04 in `monad-knowledge`). **None of the three has run on a node yet**;
the host and Linux container test suites pass (305 tests).

### Added

- **Frame census** (`[census]`, `census.rs`, `rawsock.rs`). A second
  `AF_PACKET` thread on the monitor interface classifies every received frame
  by type, subtype, transmitter address (`addr2`) and BSSID, and writes
  per-minute counts to `frame_census.jsonl` (schema `frame-census/1`). The
  sidecar's `summary.census` names the busiest transmitters and the beaconing
  BSSIDs for the whole session, and counts the three frames that make
  beamforming-feedback sensing possible: `ndpa`, `vht_bfi`, `he_bfi`. Nothing
  per frame is kept and no payload is decoded. Exists because the CSI header's
  `src_mac` is firmware-written and reads as the fill `ef:be:ad:de:ad:de` for
  most of a session on this hardware, and the driver's side-channel copy of the
  true `addr2` is disabled upstream as not frame-aligned (`flq-mvm.c`).
- **Channel survey** (`[survey]`, `survey.rs`). At session open and again at
  close, `iw dev <interface> link` and `iw dev <interface> scan` on the
  **management** radio, recorded in the sidecar as `survey.at_open` and
  `survey.at_close`: every BSS heard with frequency, channel, band, width,
  signal and SSID, plus the node's own association. Validation refuses the
  capture interface or the monitor as the survey interface. A survey never
  fails a session. New CLI: `csid survey --interface wlan0 [--json]`.
- **Associated capture** (`capture.mode = "sta"`, `[sta]`) — IP-139 Phase 7,
  items 2 to 4. No monitor interface is created and no tune is commanded; the
  channel, width and centre are observed off the association and the profile's
  radio block is overwritten with them so every downstream reader sees one
  tuning. The sidecar carries `radio.observed = true`, `radio.bssid` and
  `radio.ssid`. `[sta].require_assoc` (default true) fails a session whose
  interface is not associated; `false` waits up to a minute for the
  supplicant. `[sta].ssid` and `[sta].bssid` refuse any other link.
  `[timesync]` and `[census]` are refused in this mode, because both need the
  monitor interface. The on-hardware capability gate (Phase 7 item 1) is
  authored as a fleet bench and has not run.
- `caps::freq_to_channel`, the inverse of `channel_to_freq`, and
  `WidthCfg::from_observed`, both needed to read a link back into a tuning.
- `radio::read_link` and `radio::ObservedLink`.
- `sidecar::CensusMeta`, `sidecar::CensusSummary`, `sidecar::SurveyMeta`, and
  `Sidecar::set_survey_close`.

### Changed

- The `AF_PACKET` receive socket that `timesync::rx` opened privately now
  lives in `rawsock.rs` and is shared with the census. Behaviour of the
  time-transfer receiver is unchanged; its `RxSocket::open` gained a caller
  name for error text.
- `Sidecar::open` takes the observed link and the open-time survey as two
  more arguments.
- `ExperimentConfig::validate` skips `caps::validate_radio` in STA mode (the
  radio block's channel is not a tune there) and validates the new blocks.
- Documentation: `docs/configuration.md` gains the `[census]`, `[survey]` and
  `[sta]` field references; the module map in `lib.rs` gains three rows.

### Compatibility

- Every new sidecar field carries a serde default and every new block is
  `skip_serializing_if` absent, so a 0.2.0 reader parses a 0.3.0 sidecar and a
  0.3.0 daemon reads its whole back catalogue. `csid-session/1` is unchanged.
- The CSIQ container is unchanged at the version 0.2.0 wrote.
- The profile template in the fleet's Ansible role renders `[census]` and
  `[survey]` on by default; a node still on 0.2.0 that receives such a profile
  fails validation on the unknown table (`deny_unknown_fields`). Deploy the
  binary before the profiles.

## [0.2.0] - 2026-08-24

The first bump. Everything between the initial release and this one shipped
under the `0.1.0` literal, which is why the whole archive carried one distinct
`csid_version` until this release; the build provenance below is the fix.
Reconstructed from the commit history and the sidecar's own field notes.

### Added

- **Build provenance** in the sidecar (`environment.build`: revision,
  revision source, build time, rustc, profile, CSIQ format version), baked in
  by `build.rs`. A build that cannot name its revision says so.
- **Achieved-tuning readback** (`radio.achieved_control_freq_mhz`,
  `achieved_width_mhz`, `achieved_center_freq_mhz`) read from
  `iw dev … info` after every tune, because `iw` exiting 0 was not the same
  fact as the radio holding a wide width. `center_freq_mhz` alone says what
  csid asked for.
- **`empty_records`** in the summary and the status document: of `records`,
  how many carried an all-zero I/Q matrix. Counted on the raw bytes.
- **Filter fingerprint** (`filter`): the PHY selection in force, recorded
  whether or not any of it is set, so two differently-filtered captures cannot
  pool by accident. Every field is currently unset and the sidecar says so.
- **Per-frame bandwidth** in CSIQ (TLV `0x11`, `BW_ANTSEL`): the bandwidth
  and antenna-selection bits of `rate_n_flags`, so a mixed-width class can be
  told apart per frame. Files written before this carry no `0x11` and the
  reader falls back to the session width.
- **Segment sealing embeds the finalised session block** in each segment's
  CSIQ, and `status` is true at close; before this the export read the
  deliberately-`capturing` sidecar from disk.
- **Node and host state series** (`summary.node_state`): SoC temperature,
  throttle flags, spool free bytes, load and NIC die temperature, sampled in
  the capture loop and stamped relative to session open.
- **Per-segment transmitter census** (`summary.transmitters`) by the CSI
  header's source MAC, so delivery can be read mid-run. (Superseded for
  identity by the frame census in 0.3.0; still correct for the injector.)
- `monitor_tx_rate` debugfs knob driven from `[inject]`, with
  `config::validate_monitor_tx_rate` refusing HE, EHT, CCK and undecodable
  words at config load and `allow_untransmittable_rate` as the deliberate
  bench override.
- `nic_temp` readback from `iwlmvm` debugfs.
- Python bindings (`csiq-py`, the `csiq-fast` backend) and the pure-Python
  `csiq` reader's `capture` module.
- `docs/CSIQ-format-v1.md`: the format's design, layout and versioning policy.

### Fixed

- Inter-node skew: pairs are measured over one common sequence window, so
  `skew(x,y) + skew(y,z) - skew(x,z)` closes (`timesync/skew.rs`).

## [0.1.0] - 2026-07-22

Initial release of `csid`, `csiq` and `csiscope`: the systemd-native capture
daemon for the Intel AX210 on the `iax` driver, the self-describing CSIQ
container, and the live console.

Shipped under this literal without a bump, between 2026-07-22 and 2026-08-24:
paced monitor-mode injection (`capture.mode = "inject"`), BLE co-capture with
per-session pseudonyms and lab-namespace matching, time transfer over the
illumination stream (`time_transfer.parquet`, inter-node skew, the phone affine
fit), segment rotation with sync-while-running, the fleet cockpit (`csid fleet
…`), block markers, thermal benchmarking and the observability export.

[0.3.0]: https://github.com/Sibyx/csid/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Sibyx/csid/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Sibyx/csid/releases/tag/v0.1.0

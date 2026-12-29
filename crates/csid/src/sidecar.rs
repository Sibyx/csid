//! The session sidecar (`metadata.json`).
//!
//! Design rule from IP-120: **the sidecar alone must suffice to interpret the
//! capture months later.** It is written at session open (so a crashed session
//! still has provenance) and rewritten at close with the outcome. Environment
//! capture is best-effort — a missing `ethtool` never fails a session.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::caps::Band;
use crate::config::{ExperimentConfig, GlobalConfig};
use crate::radio::Tuning;
use crate::util::{self, rfc3339_utc};

/// Sidecar schema identifier. Bump on any incompatible field change.
pub const SCHEMA: &str = "csid-session/1";

/// Lifecycle status of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Session is running (sidecar written at open).
    Capturing,
    /// Ran to the configured duration.
    Complete,
    /// Stopped early by signal / `systemctl stop`.
    Stopped,
    /// Setup or runtime failure; raw kept for forensics.
    Failed,
}

/// Radio configuration as it was actually applied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadioMeta {
    pub interface: String,
    pub monitor: String,
    pub band: String,
    pub channel: u32,
    pub control_freq_mhz: u32,
    pub center_freq_mhz: Option<u32>,
    pub width: String,
    pub interval_us: u32,
    pub mac_filter: Vec<String>,
    /// What the radio answered when asked, after the tune (`iw dev … info`).
    ///
    /// The three fields above them are the **request** — `channel`,
    /// `control_freq_mhz` and `center_freq_mhz` are computed by
    /// `caps::center_freq` from the profile, and they say what csid asked for.
    /// These say what it got. They differ when a tune is accepted by `iw` and
    /// not honoured by the radio, which leaves a session recording at the
    /// previous width while closing clean.
    ///
    /// `None` means the radio did not say — a monitor interface that is down
    /// prints no channel line. It is not a mismatch, and it is not a zero.
    ///
    /// Absent on every sidecar written before csid 0.2.0.
    #[serde(default)]
    pub achieved_control_freq_mhz: Option<u32>,
    #[serde(default)]
    pub achieved_width_mhz: Option<u32>,
    #[serde(default)]
    pub achieved_center_freq_mhz: Option<u32>,
    /// `true` on a `capture.mode = "sta"` session: `channel`, `band`,
    /// `control_freq_mhz`, `center_freq_mhz` and `width` were read off the
    /// association rather than commanded by the profile, and `bssid` names the
    /// access point that owned them. Absent (false) on every other session.
    #[serde(default)]
    pub observed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
}

/// Frame-census configuration as applied. See [`crate::census`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CensusMeta {
    pub artefact: String,
    pub schema: String,
    pub top_n: usize,
    pub max_transmitters: usize,
}

/// Frame-census outcome: who was on the air, read from the raw 802.11 header.
///
/// `top` and `beacons` are what a reader should use to name transmitters.
/// The CSI record's own `src_mac` reads as the firmware fill for most of a
/// session on this hardware, so `summary.transmitters` under-names the room
/// and this does not.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CensusSummary {
    /// `ok` · `degraded` (ran, but a write failed) · `failed` (never started).
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub frames_seen: u64,
    pub own_transmissions: u64,
    pub mgmt: u64,
    pub ctrl: u64,
    pub data: u64,
    pub ext: u64,
    pub protected: u64,
    /// VHT compressed beamforming reports heard in the clear.
    pub vht_bfi: u64,
    /// HE compressed beamforming / CQI reports heard in the clear.
    pub he_bfi: u64,
    /// NDP announcements — the sounding trigger. Non-zero with zero `*_bfi`
    /// means the access points sound and nobody answers unprotected.
    pub ndpa: u64,
    pub malformed: u64,
    pub rows_written: u64,
    pub distinct_transmitters: u64,
    /// `true` when the transmitter table hit `census.max_transmitters`, so
    /// `distinct_transmitters` is a floor rather than a count.
    pub distinct_capped: bool,
    /// Busiest transmitters by `addr2`, descending.
    pub top: Vec<TransmitterCount>,
    /// Beacons per BSSID — the access points on this channel, by their own
    /// announcement, for the whole session.
    pub beacons: Vec<TransmitterCount>,
    /// 0.7.0, `[census].record_bfi`: reports written whole to `bfi.bin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bfi_recorded: Option<u64>,
    /// Reports heard after `bfi.bin` reached `census.bfi_max_mb`, not written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bfi_dropped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bfi_bytes: Option<u64>,
    /// 0.11.0: frames the kernel dropped because the census socket was full.
    /// They are missing from every count above. On a transmitting node the
    /// number includes looped-back own frames. Absent = not measured, before
    /// 0.11.0 or when the census did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_lost: Option<u64>,
    /// The receive buffer the kernel granted, in its doubled bookkeeping bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_buffer_bytes: Option<u64>,
}

/// The channel survey taken on the management radio, at open and at close.
///
/// `at_close` is absent on a session that did not reach a clean close, and on
/// every sidecar written before surveys existed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurveyMeta {
    pub interface: String,
    pub at_open: crate::survey::Survey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_close: Option<crate::survey::Survey>,
}

/// What the radio was allowed to report (IP-139 Phase 3, C3).
///
/// A filter is a claim about the data, not a tuning detail. A capture taken
/// with `frame_types = ["data"]` and one taken without it are not the same
/// measurement, and a reader must not have to guess which they hold. So the
/// selection in force is recorded whether or not any of it is set.
///
/// From csid 0.2.0 to 0.4.1 every field here was `None`: csid recorded the
/// state but never drove the selection, so the archive of those versions
/// *declares* that no selection was in force. From 0.5.0 csid drives
/// `csi_frame_types` and `csi_rate_n_flags_val`/`_mask` from
/// `radio.frame_types`, `radio.phy_filter` and `radio.width_filter`, and it
/// writes them on every session, open values included, because the driver
/// keeps them between sessions. A field stays `None` when its selection is
/// open (all frame types, every rate), so an unfiltered 0.5.0 session keeps
/// the [`NO_FILTER`] fingerprint and pools with the older archive.
///
/// The other two selection knobs csid does drive are not repeated here —
/// `csi_interval` is `radio.interval_us` and `csi_addresses` is
/// `radio.mac_filter`. One fact belongs in one field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilterMeta {
    /// `csi_frame_types` — 802.11 frame-type bitmap. `None` = every type.
    pub frame_types: Option<u64>,
    /// `csi_rate_n_flags_val` — collect only for this PHY. `None` = every rate.
    pub rate_n_flags_val: Option<u32>,
    /// `csi_rate_n_flags_mask` — which bits of the above are compared.
    pub rate_n_flags_mask: Option<u32>,
    /// `csi_count` — stop after N reports. `None` = not driven.
    pub count: Option<u64>,
    /// `csi_timeout` — stop after N microseconds. `None` = not driven.
    pub timeout_us: Option<u64>,
    /// Stable digest over the resolved selection triple, or [`NO_FILTER`].
    ///
    /// It exists so two differently-filtered captures cannot land in one
    /// poolable group by accident. This project has already paid for the
    /// software version of that mistake by mixing record classes in one tensor.
    pub fingerprint: String,
}

/// The reserved `fingerprint` value meaning "the radio filtered nothing".
///
/// Reserved rather than empty: an absent fingerprint and an unfiltered capture
/// are different facts, and a grouping key must not conflate them.
pub const NO_FILTER: &str = "no-filter";

impl FilterMeta {
    /// The filter csid actually put in force for this session.
    ///
    /// The same two functions compute it as the knob writes in the engine,
    /// so the record and the radio cannot disagree.
    pub fn resolve(cfg: &ExperimentConfig) -> Self {
        let mask = crate::config::frame_type_mask(&cfg.radio.frame_types).unwrap_or(u64::MAX);
        let (rate_mask, rate_value) =
            crate::config::rate_filter(&cfg.radio.phy_filter, cfg.radio.width_filter)
                .unwrap_or((0, 0));
        let f = FilterMeta {
            frame_types: (mask != u64::MAX).then_some(mask),
            rate_n_flags_val: (rate_mask != 0).then_some(rate_value),
            rate_n_flags_mask: (rate_mask != 0).then_some(rate_mask),
            ..FilterMeta::default()
        };
        FilterMeta {
            fingerprint: f.compute_fingerprint(),
            ..f
        }
    }

    /// Digest over `(frame_types, rate_n_flags_val, rate_n_flags_mask)`.
    ///
    /// `count` and `timeout_us` are deliberately excluded. They bound how much
    /// the radio reports, not which frames it selects, so two captures that
    /// differ only in duration must stay poolable.
    fn compute_fingerprint(&self) -> String {
        if self.frame_types.is_none()
            && self.rate_n_flags_val.is_none()
            && self.rate_n_flags_mask.is_none()
        {
            return NO_FILTER.to_string();
        }
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(self.frame_types.unwrap_or(0).to_le_bytes());
        h.update(self.rate_n_flags_val.unwrap_or(0).to_le_bytes());
        h.update(self.rate_n_flags_mask.unwrap_or(0).to_le_bytes());
        format!("{:x}", h.finalize())[..16].to_string()
    }
}

/// Which csid build wrote this capture (IP-139 Phase 3).
///
/// `csid_version` stays the semantic version and keeps its meaning unchanged —
/// redefining an existing field's format mid-archive would make old and new
/// rows incomparable in the measurement lake, which already has a
/// `csid_version` column. The build identity is therefore recorded *beside* it
/// rather than inside it.
///
/// `revision_source` is the field to read first. `none` means this build could
/// not name its own revision, which is a different fact from a revision that
/// happens to be a bare hash — see [`crate::build_info`] for why a fleet node
/// cannot always read one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BuildMeta {
    /// `git describe --always --dirty --tags`, an operator-supplied identity,
    /// or empty when neither was available.
    pub revision: String,
    /// `git` · `supplied` · `none`.
    pub revision_source: String,
    /// When the binary was compiled, RFC 3339 UTC.
    pub built_at: String,
    pub rustc: String,
    /// `release` on anything that ships, `debug` on a developer build.
    pub profile: String,
    /// The CSIQ container version this build writes.
    pub csiq_format_version: u16,
}

/// Host/driver/firmware environment — the part that makes a capture
/// interpretable years later.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnvironmentMeta {
    pub hostname: Option<String>,
    pub kernel: Option<String>,
    pub driver_module: Option<String>,
    pub firmware: Option<String>,
    pub regdomain: Option<String>,
    pub cpu_governor: Option<String>,
    pub csid_version: String,
    /// `serde(default)` is load-bearing: every sidecar in the archive predates
    /// this group, and a required field here would make csid unable to read its
    /// own back catalogue. An all-empty `build` therefore means "written before
    /// build provenance existed".
    #[serde(default)]
    pub build: BuildMeta,
}

/// One node-and-host-state reading, stamped with when it was taken.
///
/// A sparse SERIES, not a per-record column. It lives in the session block
/// rather than on the records because the `.csiq` is derived from `capture.raw`
/// at teardown: a per-record sample attached during export would carry the
/// teardown instant on every record, which is a fabricated timestamp on a real
/// measurement. Sampling in the capture loop and stamping each reading is the
/// only way the times mean anything.
///
/// The TLV codes `0x40`–`0x43` remain allocated for the live datagram path,
/// where a record IS produced in the moment and the stamp is implicit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeStateSample {
    /// Seconds since the session opened. Relative on purpose — the fleet has no
    /// RTC and `chrony` may step the wallclock mid-session, which would move an
    /// absolute stamp and leave the reading describing the wrong instant.
    pub at_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_mc: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throttle_flags: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spool_free_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_m: Option<u32>,
    /// Wi-Fi NIC die temperature, whole degrees Celsius.
    ///
    /// Whole degrees because the driver reports whole degrees. Absent on every
    /// session captured before this field existed, and absent on any tick where
    /// the firmware was not running — which is a normal state, not a fault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_temp_c: Option<i32>,
}

/// Records lost inside this node, between the driver and the disk.
///
/// It does NOT cover frames the radio never decoded, or CSI the firmware never
/// reported. Those need a transmitter that numbers its frames; see
/// `csid retention`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LossReport {
    /// Netlink receive buffer the kernel granted (its doubled bookkeeping
    /// bytes). Below 16 MiB the request was capped.
    pub socket_buffer_bytes: u64,
    /// Times the kernel reported the CSI socket full.
    pub socket_overflows: u64,
    /// Messages the kernel dropped on the CSI socket.
    pub socket_lost: u64,
    /// Bound of the queue to the disk writer, 0 when nothing is persisted.
    pub queue_limit_bytes: u64,
    /// Deepest that queue has been.
    pub queue_peak_bytes: u64,
    /// Records dropped because that queue was full.
    pub queue_dropped: u64,
}

impl LossReport {
    /// Records known to be lost inside this node.
    pub fn total(&self) -> u64 {
        self.socket_lost + self.queue_dropped
    }
}

/// Close-time capture statistics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SummaryMeta {
    pub capture_bytes: u64,
    pub records: u64,
    /// Of `records`, how many carried an all-zero I/Q matrix.
    ///
    /// The durable counterpart of `status.empty_records`. On a persisting
    /// session it is recounted from `capture.raw` by `engine::summarize`,
    /// exactly as `records` is, so the sidecar and the raw stream cannot
    /// disagree. On a non-persisting one it is the RX thread's own count.
    ///
    /// Present so a corpus size can be quoted honestly after the fact: a
    /// session's useful record count is `records - empty_records`, and before
    /// this field existed the difference was unrecoverable from the archive
    /// without re-reading every segment.
    #[serde(default)]
    pub empty_records: u64,
    pub mean_rate_hz: f64,
    pub live_dropped: u64,
    /// Loss inside this node. On the session root only: a segment's sidecar
    /// leaves it out, because the counters belong to the session and a zero
    /// there would claim something nobody measured. Absent on a session
    /// captured before the field existed, which is not the same as no loss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss: Option<LossReport>,
    /// Distinct tone counts observed (52 / 242 / 996 …).
    pub tone_counts: Vec<u16>,
    /// Injector totals — present only for `capture.mode = "inject"` sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject: Option<InjectSummary>,
    /// Paced link stream totals — present only when `[link].traffic_hz > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_traffic: Option<LinkTrafficSummary>,
    /// Access point: the last `iw dev <ap> station dump` row of every station
    /// of the session, from the 10 s poll, with its time in `last_seen_unix`
    /// (0.13.0). Absent when `iw` never answered, empty when no station was
    /// ever listed. From 0.6.0 to 0.12.1 this was one reading at close: a
    /// station that left earlier is missing and `last_seen_unix` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_stations: Option<Vec<crate::link::StationInfo>>,
    /// Access point (0.8.0): every client of the whole session, from a poll of
    /// the station table and the lease file every 10 s, with first and last
    /// seen times. The counters of its last poll are in `link_stations`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_clients: Option<Vec<crate::link::LinkClient>>,
    /// Associated capture (0.10.0): the account of `link-rates.jsonl`, a poll
    /// of each peer's rate every 10 s, and of the `[link].fixed_rate` writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_rates: Option<crate::linkrate::LinkRateSummary>,
    /// Access point with `[ap].dhcp_range` (0.7.0): the leases dnsmasq held at
    /// close. A lease that expired earlier is not listed. No hostname is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhcp_leases: Option<Vec<crate::link::DhcpLease>>,
    /// 802.11bf-shaped sensing: setup, datagram counts and the label join —
    /// present only when `[sensing].enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensing: Option<crate::sensing::SensingSummary>,
    /// BLE co-capture health — present only when `[ble].enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ble: Option<BleSummary>,
    /// Time-transfer health — present only when `[timesync].enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timesync: Option<TimesyncSummary>,
    /// Who transmitted the records in this directory.
    ///
    /// Present on **segments**, where it is the only way to read delivery
    /// mid-run: `timesync` and `ble` describe whole-session artefacts at the
    /// session root and are therefore computed once at teardown, so a 16 h run
    /// could report nothing about its own delivery until it ended. A per-MAC
    /// record count needs no pairing and no second pass — the sealer already
    /// walks every record — and dividing the injector's count by its commanded
    /// rate is exactly the delivery fraction.
    ///
    /// It is deliberately counts and not a percentage: a receiver does not know
    /// the injector's commanded rate, and inventing a denominator here would be
    /// the same mistake as reading a frame rate as a CSI rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transmitters: Option<TransmitterCensus>,
    /// Frame census — present only when `[census].enabled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub census: Option<CensusSummary>,
    /// Node and host state through the session (IP-139 Phase 6).
    ///
    /// Empty when sampling is disabled or the session was too short for a tick.
    /// An empty series means "not sampled", never "the node was idle and cool".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_state: Vec<NodeStateSample>,
    /// Session level only: how many segments this summary counted from their
    /// own sealed sidecar because their `capture.raw` was already gone.
    ///
    /// `csid-prune`'s pressure pass strips shipped segments of a run that is
    /// still going, by design, so a long run survives a full card. The close
    /// summary used to re-read every segment's `capture.raw` and skip the ones
    /// prune had taken, so from 2026-10-05 the root `records` of 36 sessions
    /// was short by 169.9 M records while every segment was intact on S3.
    /// `records`, `empty_records` and `tone_counts` now include those segments;
    /// their time-transfer ticks cannot be recovered, and this count says how
    /// many segments lack them. Absent when every segment was read from disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments_from_sidecar: Option<u32>,
}

/// Per-source-MAC record counts for one capture directory.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransmitterCensus {
    /// How many distinct source MACs appeared, before `top` was truncated.
    pub distinct: u64,
    /// Busiest transmitters, descending. Truncated to keep a sidecar small on
    /// an ambient channel, which is why `distinct` is reported separately.
    pub top: Vec<TransmitterCount>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransmitterCount {
    pub mac: String,
    pub records: u64,
}

/// The link of an associated capture as it stood when the session opened.
///
/// Each value that the radio decides is read back, not copied from the
/// profile: the country, the transmit power and the power-save state are
/// what the interface reported, so a profile that asked for 13 dBm and got
/// 22 says so here.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkMeta {
    /// `ap` or `sta`.
    pub role: String,
    /// The interface the link runs on (`ap0` for an access point).
    pub interface: String,
    /// Whether csid brought the link up itself (`[ap].manage`, `[sta].manage`).
    pub managed: bool,
    /// `[ap].phy` of a managed access point: `ht`, `vht` or `he`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phy: Option<String>,
    /// `[ap].regulatory` of a managed access point: `scan`, `country`, `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regulatory: Option<String>,
    /// `[ap].ftm_responder` of a managed access point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ftm_responder: Option<bool>,
    /// Whether the capture radio is self-managed (LAR on), read back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_managed: Option<bool>,
    /// The country the capture radio holds, read back (`00` = none learned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// `[sta].power_save` of a managed station.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_save: Option<bool>,
    /// `[link].tx_power_dbm` as asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_power_dbm_set: Option<u32>,
    /// The transmit power the interface reported after setup, in dBm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_power_dbm: Option<f64>,
    /// `[link].fixed_rate` as asked, in hex (0.10.0). What the link used is in
    /// `summary.link_rates`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_rate_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// Commanded datagram rate to `peer`; `0` = no stream.
    pub traffic_hz: u32,
    pub payload_bytes: usize,
}

/// What the paced link stream actually did (`sent` is datagrams handed to the
/// socket, not frames on air — the same caveat as [`InjectSummary::sent`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkTrafficSummary {
    pub sent: u64,
    pub errors: u64,
    pub skipped: u64,
}

/// What the injector actually did, for delivery-ratio analysis downstream
/// (receiver records ÷ `sent` is the arm's delivery fraction).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InjectSummary {
    pub sent: u64,
    pub errors: u64,
    pub skipped: u64,
}

/// Injector configuration as applied — the provenance the receiving side's
/// analysis keys on (sentinel MAC, commanded pace).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectMeta {
    pub rate_hz: u32,
    pub frame_bytes: usize,
    pub src_mac: String,
    pub dst_mac: String,
    pub bitrate_mbps: u32,
    /// The low three bytes of the source address carried the sequence number.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seq_in_mac: bool,
}

/// BLE co-capture configuration as applied, plus the pseudonymisation scheme
/// the analysis side has to understand to interpret `device_hash`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BleMeta {
    #[serde(default)]
    pub external_scan: bool,
    pub adapter: String,
    /// Always `"passive"` — see [`crate::hci`] for why there is no other option.
    pub scan_type: String,
    pub scan_interval_ms: f64,
    pub scan_window_ms: f64,
    /// `false`: a BLE failure degrades the session, it does not fail it.
    pub required: bool,
    /// Artefact names, so the sidecar alone tells a reader what to open.
    pub artefact: String,
    pub durable_log: String,
    pub parquet_schema: String,
    /// How `device_hash` was derived. The salt itself is deliberately absent —
    /// it never leaves the capturing process's memory, which is what makes the
    /// pseudonyms unlinkable across sessions.
    pub hash_algorithm: String,
    pub hash_bytes: usize,
    pub salt_bits: usize,
    pub salt_persisted: bool,
    /// Lab identity namespace (`ble-rssi/2`), canonical form. `None` = matching
    /// was not configured, so `lab_*` columns are structurally all-null rather
    /// than "nobody broadcast" — a reader must distinguish those two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lab_namespace_uuid: Option<String>,
}

/// BLE co-capture outcome. Every field exists so that a *silently* degraded
/// scanner is as visible as an absent one — the readiness audit's R3 lesson.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BleSummary {
    /// `ok` · `degraded` (ran, but restarted or went quiet) · `failed` (never
    /// produced an observation) · `disabled`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub observations: u64,
    /// Distinct pseudonyms. An **upper bound** on devices: rotating private
    /// addresses split one device across several. Use `addr_kind` in the
    /// parquet to bound the stable-identity population.
    pub distinct_device_hashes: u64,
    pub mean_rate_hz: f64,
    pub max_gap_s: f64,
    pub gaps_over_alert: u64,
    pub gap_alert_s: f64,
    pub scan_restarts: u64,
    pub adapter_errors: u64,
    pub unparsed_events: u64,
    pub rssi_unavailable: u64,
    pub parquet_rows: u64,
    pub malformed_log_lines: u64,
    /// Advertisements matching the lab identity namespace (`ble-rssi/2`).
    /// Zero with a configured namespace means no consented handset was heard,
    /// which for a quest session is a finding, not a formality.
    #[serde(default)]
    pub lab_frames: u64,
    /// Distinct `lab_participant_key` values — exact consented-handset count,
    /// immune to the address-rotation bracket above.
    #[serde(default)]
    pub distinct_lab_participants: u64,
}

/// Time-transfer configuration as applied — the provenance a reader needs to
/// interpret `time_transfer.parquet` without opening the config that produced it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimesyncMeta {
    pub required: bool,
    pub artefact: String,
    pub durable_log: String,
    pub parquet_schema: String,
    /// The pairing window used to attribute an `ftm` to a received frame.
    pub ftm_tolerance_us: u64,
    /// The one-way-delay floor assumed when reporting the phone-offset
    /// interval. It biases the offset, never the slope.
    pub one_way_floor_us: u64,
}

/// Time-transfer outcome.
///
/// `rx_stamp_source` is the field to read first. A `userspace` session carries
/// the scheduler's wake-up jitter in every receive stamp — the same order as
/// the inter-node skew being measured — and must not be pooled with
/// `kernel`-stamped sessions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TimesyncSummary {
    /// `ok` · `degraded` (ran, but nothing usable) · `failed` · `disabled`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// `kernel` · `userspace` · `mixed` · `none`.
    pub rx_stamp_source: String,
    pub rows: u64,
    pub rows_csid: u64,
    pub rows_app: u64,
    pub distinct_transmitters: u64,
    pub mean_rate_hz: f64,
    /// Rows credited with a paired CSI `ftm`. A low fraction is normal on a
    /// channel the radio does not sound every frame on, and is not an error.
    pub ftm_paired: u64,
    pub frames_seen: u64,
    /// Locally transmitted frames looped back by `AF_PACKET` and skipped. A
    /// node must never "receive" its own injector.
    ///
    /// # This is not evidence that a frame reached the air
    ///
    /// It counts what the local TX-status path reported, which is upstream of
    /// the antenna. Measured 2026-08-29 across a five-cell injection ladder:
    /// this counter read ~4,002 in **every** cell, including the three whose
    /// `rate_n_flags` word the firmware silently declined to transmit and for
    /// which `tcpdump -e` on the neighbour printed zero frames.
    ///
    /// Only a second node discriminates — the neighbour's `tcpdump`, or its
    /// `rows_csid`. Treat a healthy number here as "csid tried", never as
    /// "the room was illuminated". The guard against sending an untransmittable
    /// word lives in `config::validate_monitor_tx_rate`, not in this field.
    pub own_transmissions: u64,
    /// Encrypted data frames. Large with zero `rows_app` means the experiment
    /// SSID is not open, and the phone's stamps are unreadable from the air.
    pub protected_frames: u64,
    pub unrecognised_frames: u64,
    pub malformed_log_lines: u64,
    /// 0.11.0: frames the kernel dropped because the time-transfer socket was
    /// full. They have no row and are not in `frames_seen`, so a capture yield
    /// computed over the session is too high by them. On a transmitting node
    /// the number includes looped-back own frames. Absent = not measured,
    /// before 0.11.0 or when time transfer did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_lost: Option<u64>,
    /// The receive buffer the kernel granted, in its doubled bookkeeping bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_buffer_bytes: Option<u64>,
}

/// The full sidecar document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sidecar {
    pub schema: String,
    pub session_id: String,
    /// Fleet run identifier — the thing that makes a multi-node capture one
    /// addressable object.
    ///
    /// Every node stamps its own `session_id` from its own start instant, so
    /// five nodes in one experiment produce five unrelated ids
    /// (`…184314` … `…184323`, observed 2026-08-12) and every cross-node
    /// analysis begins by resolving them by hand. Set `CSID_RUN_ID` on the
    /// units of a fleet capture and they all carry the same value.
    ///
    /// When unset, csid generates one so the field is never absent — but see
    /// `run_id_generated`: a generated id groups nothing but its own session,
    /// and analysis code must not treat it as evidence of a fleet run.
    ///
    /// `serde(default)` is load-bearing, not tidiness: every sidecar written
    /// before this field existed lacks it, including the whole 2026-08-12
    /// fleet run and every cached segment. Without a default, adding the field
    /// would make csid unable to READ its own back catalogue. An empty string
    /// therefore means "written before run ids existed" — distinct from a
    /// generated one, and not groupable either.
    #[serde(default)]
    pub run_id: String,
    /// True when csid invented the `run_id` because none was supplied.
    #[serde(default)]
    pub run_id_generated: bool,
    pub experiment: String,
    pub tag: Option<String>,
    /// The session length csid was asked for, in seconds. Absent when the
    /// session runs until stopped, and in every sidecar written before this
    /// field existed (csid 0.4.1 and earlier).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<u64>,
    /// Where `duration_s` came from: `"profile"` (the experiment TOML) or
    /// `"override"` (`csid run --duration`, or `CSID_DURATION` in the unit's
    /// environment). An arm that sets one run's length writes the override, so
    /// a profile shared by runs of different lengths stays one profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_source: Option<String>,
    pub radio: RadioMeta,
    /// Present only for `capture.mode = "inject"` sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject: Option<InjectMeta>,
    /// Present only when BLE co-capture is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ble: Option<BleMeta>,
    /// Present only when time transfer is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timesync: Option<TimesyncMeta>,
    /// Present only when the frame census is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub census: Option<CensusMeta>,
    /// Present only when the channel survey is enabled. `at_open` is written
    /// with the open-time sidecar; `at_close` lands with the close.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub survey: Option<SurveyMeta>,
    /// What the radio was allowed to report.
    ///
    /// `serde(default)` for the same reason as `environment.build`: the whole
    /// archive predates this group, and csid must keep reading its own back
    /// catalogue. A default `FilterMeta` carries an empty `fingerprint`, which
    /// is distinct from [`NO_FILTER`] — "not recorded" is not "nothing filtered".
    #[serde(default)]
    pub filter: FilterMeta,
    /// `capture.mode`: `passive`, `inject`, `sta` or `ap`. Absent in every
    /// sidecar before csid 0.5.0, where the presence of `inject` and
    /// `radio.observed` told the first three apart. From 0.5.0 `ap` is also
    /// `observed`, so this field is the one to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_mode: Option<String>,
    /// The link of an associated capture (`sta` or `ap`), csid 0.5.0+.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkMeta>,
    /// What this file's container holds of the sensing labels (`SENSING`,
    /// TLV `0x30`), csid 0.5.0+. Set on a segment sidecar and on the root of an
    /// unsegmented session, the two places a container is written. Absent: the
    /// writer did not label, so a record without `SENSING` says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensing_labels: Option<crate::sensing::LabelsMeta>,
    pub environment: EnvironmentMeta,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub status: Status,
    pub summary: Option<SummaryMeta>,
    #[serde(skip)]
    path: PathBuf,
}

/// Environment variable carrying the fleet run identifier.
pub const RUN_ID_ENV: &str = "CSID_RUN_ID";

/// Resolve the run identifier: supplied by the launcher, or invented here.
///
/// Deliberately NOT derived from the experiment name plus a time window. That
/// inference is what this field exists to replace, and it breaks exactly when
/// it matters — staggered starts, a node restarted mid-run, two runs of the
/// same experiment in one evening.
fn resolve_run_id(session_id: &str) -> (String, bool) {
    match std::env::var(RUN_ID_ENV) {
        Ok(v) if !v.trim().is_empty() => (v.trim().to_string(), false),
        _ => (format!("solo-{session_id}"), true),
    }
}

impl Sidecar {
    /// Build the open-time sidecar for a session.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        dir: &Path,
        session_id: String,
        cfg: &ExperimentConfig,
        global: &GlobalConfig,
        tuning: &Tuning,
        achieved: Option<&crate::radio::Achieved>,
        link: Option<&crate::radio::ObservedLink>,
        survey_open: Option<crate::survey::Survey>,
    ) -> Result<Self> {
        let (run_id, run_id_generated) = resolve_run_id(&session_id);

        let radio = RadioMeta {
            interface: cfg.radio.interface.clone(),
            // An associated capture has no monitor interface; an empty name
            // says so rather than naming one that was never created.
            monitor: if link.is_some() {
                String::new()
            } else {
                cfg.radio.monitor.clone()
            },
            band: band_label(tuning.band).to_string(),
            channel: cfg.radio.channel,
            control_freq_mhz: tuning.freq,
            center_freq_mhz: tuning.center,
            width: cfg.radio.width.iw_token().to_string(),
            interval_us: cfg.radio.interval_us,
            mac_filter: cfg.radio.mac_filter.clone(),
            achieved_control_freq_mhz: achieved.and_then(|a| a.control_freq_mhz),
            achieved_width_mhz: achieved.and_then(|a| a.width_mhz),
            achieved_center_freq_mhz: achieved.and_then(|a| a.center_freq_mhz),
            observed: link.is_some(),
            bssid: link.map(|l| l.bssid.clone()),
            ssid: link.and_then(|l| l.ssid.clone()),
        };

        let census = cfg.census.enabled.then(|| CensusMeta {
            artefact: crate::census::NDJSON_NAME.to_string(),
            schema: crate::census::SCHEMA.to_string(),
            top_n: cfg.census.top_n,
            max_transmitters: cfg.census.max_transmitters,
        });

        let survey = survey_open.map(|at_open| SurveyMeta {
            interface: cfg.survey.interface.clone(),
            at_open,
            at_close: None,
        });

        let inject = (cfg.capture.mode == "inject").then(|| InjectMeta {
            rate_hz: cfg.inject.rate_hz,
            frame_bytes: cfg.inject.frame_bytes,
            src_mac: cfg.inject.src_mac.clone(),
            seq_in_mac: cfg.inject.seq_in_mac,
            dst_mac: cfg.inject.dst_mac.clone(),
            bitrate_mbps: cfg.inject.bitrate_mbps,
        });

        let ble = cfg.ble.enabled.then(|| BleMeta {
            external_scan: cfg.ble.external_scan,
            adapter: cfg.ble.adapter.clone(),
            scan_type: "passive".to_string(),
            scan_interval_ms: cfg.ble.scan_interval_ms,
            scan_window_ms: cfg.ble.scan_window_ms,
            required: cfg.ble.required,
            artefact: crate::ble::PARQUET_NAME.to_string(),
            durable_log: crate::ble::NDJSON_NAME.to_string(),
            parquet_schema: crate::ble::PARQUET_SCHEMA.to_string(),
            hash_algorithm: "sha256(salt || addr_type || addr)[:hash_bytes], hex".to_string(),
            hash_bytes: cfg.ble.hash_bytes,
            salt_bits: 256,
            salt_persisted: false,
            // Canonicalised through the matcher so the sidecar and the parquet
            // footer carry the identical string; a malformed namespace already
            // failed the scanner setup before a sidecar existed.
            lab_namespace_uuid: cfg
                .ble
                .lab_matcher()
                .ok()
                .flatten()
                .map(|m| m.namespace().to_string()),
        });

        let timesync = cfg.timesync.enabled.then(|| TimesyncMeta {
            required: cfg.timesync.required,
            artefact: crate::timesync::PARQUET_NAME.to_string(),
            durable_log: crate::timesync::NDJSON_NAME.to_string(),
            parquet_schema: crate::timesync::PARQUET_SCHEMA.to_string(),
            ftm_tolerance_us: cfg.timesync.ftm_tolerance_us,
            one_way_floor_us: cfg.timesync.one_way_floor_us,
        });

        let sc = Sidecar {
            schema: SCHEMA.to_string(),
            session_id,
            run_id,
            run_id_generated,
            experiment: cfg.slug().to_string(),
            tag: cfg.tag.clone(),
            duration_s: cfg.capture.duration.map(|d| d.as_secs()),
            duration_source: cfg.capture.duration.map(|_| {
                if cfg.capture.duration_overridden {
                    "override"
                } else {
                    "profile"
                }
                .to_string()
            }),
            radio,
            inject,
            ble,
            timesync,
            census,
            survey,
            filter: FilterMeta::resolve(cfg),
            capture_mode: Some(cfg.capture.mode.clone()),
            // Filled by the engine once the link is up and read back.
            link: None,
            sensing_labels: None,
            environment: capture_environment(global, &cfg.radio.interface),
            started_at: rfc3339_utc(util::now_unix()),
            ended_at: None,
            status: Status::Capturing,
            summary: None,
            path: dir.join("metadata.json"),
        };
        sc.write()?;
        Ok(sc)
    }

    /// Attach the close-time survey. A no-op on a session that took none at
    /// open — one survey without its pair would invite a comparison that was
    /// never made.
    pub fn set_survey_close(&mut self, at_close: crate::survey::Survey) {
        if let Some(s) = self.survey.as_mut() {
            s.at_close = Some(at_close);
        }
    }

    /// Finalise the sidecar **in memory only** — no I/O.
    ///
    /// Split out of [`close`](Self::close) so a caller that must publish the
    /// finalised document somewhere *before* it may appear on disk can do so
    /// from one value. Segment sealing is that caller: the CSIQ export embeds
    /// this block, and `csid-sync` reads the on-disk `status` as its
    /// ready-to-ship signal, so the two must be written in opposite orders.
    ///
    /// Stamping `ended_at` here rather than at write time is the point. A
    /// segment's export takes seconds to minutes, so finalising and writing at
    /// two different instants would give the embedded block and the sidecar two
    /// different close times for one segment — a difference no reader could
    /// explain and every clock-seam check would flag.
    pub fn finalise(&mut self, status: Status, summary: Option<SummaryMeta>) {
        self.status = status;
        self.ended_at = Some(rfc3339_utc(util::now_unix()));
        self.summary = summary;
    }

    /// Finalise the sidecar with an outcome and (optional) summary, then persist.
    pub fn close(&mut self, status: Status, summary: Option<SummaryMeta>) {
        self.finalise(status, summary);
        self.persist();
    }

    /// Write the sidecar, logging rather than propagating a failure.
    ///
    /// A sidecar that cannot be written must never invalidate captured data —
    /// the raw stream is the source of truth and is already on disk.
    pub fn persist(&self) {
        if let Err(e) = self.write() {
            tracing::error!(error = %e, "writing close-time sidecar failed; raw capture is intact");
        }
    }

    /// Serialise to disk (pretty-printed — it is meant to be read by humans).
    ///
    /// ATOMIC: written to a sibling temp file and renamed into place. The
    /// sidecar has four readers on the node — `csid-sync` (grep for `status`),
    /// `csid-prune`, `csid session-quality` and the fleet's `metadata.json`
    /// slurp in the arm playbooks — and none of them can tell a half-written
    /// file from a finished one. `fs::write` truncates first and writes second,
    /// so a crash or ENOSPC between the two leaves a zero-byte document: that
    /// is exactly what monad05 carried from 2026-08-18 (a console session
    /// opened on a full disk) until it was found on 2026-09-16, and it failed
    /// every `session-quality --locate-only` on that node for a month. With a
    /// rename, a failed write leaves `metadata.json.tmp` — which no reader
    /// looks at — and the previous document, if any, intact.
    ///
    /// DURABLE: the temp file is fsynced before the rename and the directory
    /// after it. Atomic is not durable. A node that resets within the kernel's
    /// writeback window can lose a renamed file that was never fsynced, and on
    /// 2026-09-24/25 two tail segments whose nodes reset first after a
    /// scheduled stop are missing from S3 entirely (monad08, monad10), which is
    /// consistent with exactly that. The container (`export::make_durable`) is
    /// made durable before the `complete` sidecar is written, so after this a
    /// `complete` status on disk implies the files it describes are on disk.
    pub fn write(&self) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut f = fs::File::create(&tmp)
                .with_context(|| format!("writing sidecar {}", tmp.display()))?;
            f.write_all((json + "\n").as_bytes())
                .with_context(|| format!("writing sidecar {}", tmp.display()))?;
            f.sync_all()
                .with_context(|| format!("fsync sidecar {}", tmp.display()))?;
        }
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("moving sidecar into place at {}", self.path.display()))?;
        // A directory fsync is how POSIX makes a rename durable. Windows cannot
        // open a directory as a file, and NTFS journals the rename itself.
        #[cfg(unix)]
        {
            let dir = match self.path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .with_context(|| format!("fsync directory {}", dir.display()))?;
        }
        Ok(())
    }

    /// Re-target this sidecar at another file.
    ///
    /// Used by segment rotation: a segment's sidecar is a clone of the
    /// session's open-time one (so it inherits the radio / inject / timesync /
    /// environment blocks verbatim and is self-describing) pointed at the
    /// segment's own directory. `path` is `#[serde(skip)]`, so it is the one
    /// field a clone does not carry meaningfully.
    pub fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }

    /// Path of the sidecar on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The band's sidecar spelling. Public because the status document
/// ([`crate::status`]) must say the same word the sidecar says — a capture that
/// reports "2.4" while it runs and "2.4 GHz" once closed is one field with two
/// answers, and every join across the two would have to know that.
pub fn band_label(b: Band) -> &'static str {
    match b {
        Band::Ghz24 => "2.4",
        Band::Ghz5 => "5",
        Band::Ghz6 => "6",
    }
}

/// Best-effort environment probe. Every field is optional by construction.
pub fn capture_environment(global: &GlobalConfig, iface: &str) -> EnvironmentMeta {
    let hostname = global
        .node
        .hostname
        .clone()
        .or_else(|| util::run_opt("hostname", &[]))
        .or_else(|| std::env::var("HOSTNAME").ok());

    let firmware = util::run_opt("ethtool", &["-i", iface]).and_then(|out| {
        out.lines().find_map(|l| {
            l.strip_prefix("firmware-version:")
                .map(|v| v.trim().to_string())
        })
    });

    let driver_module = util::run_opt("modinfo", &["-F", "filename", "iwlwifi"]);

    let cpu_governor = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .ok()
        .map(|s| s.trim().to_string());

    EnvironmentMeta {
        hostname,
        kernel: util::run_opt("uname", &["-r"]),
        driver_module,
        firmware,
        regdomain: crate::radio::regdomain(),
        cpu_governor,
        csid_version: env!("CARGO_PKG_VERSION").to_string(),
        build: build_meta(),
    }
}

/// The build identity baked in by `build.rs`.
pub fn build_meta() -> BuildMeta {
    use crate::build_info;
    BuildMeta {
        revision: build_info::REVISION.to_string(),
        revision_source: build_info::REVISION_SOURCE.to_string(),
        built_at: build_info::built_at(),
        rustc: build_info::RUSTC.to_string(),
        profile: build_info::PROFILE.to_string(),
        csiq_format_version: csiq::FORMAT_VERSION,
    }
}

#[cfg(test)]
mod run_id_tests {
    use super::*;

    /// A supplied run id is carried verbatim and NOT marked generated — this is
    /// what makes five nodes one addressable run.
    #[test]
    fn supplied_run_id_is_used() {
        temp_env::with_var(RUN_ID_ENV, Some("exp-lib-01"), || {
            let (id, generated) = resolve_run_id("monad02_x_20260812-184314");
            assert_eq!(id, "exp-lib-01");
            assert!(!generated);
        });
    }

    /// Whitespace-only is treated as absent: a systemd `Environment=CSID_RUN_ID=`
    /// with nothing after it must not silently group every node under "".
    #[test]
    fn blank_run_id_is_treated_as_absent() {
        temp_env::with_var(RUN_ID_ENV, Some("   "), || {
            let (id, generated) = resolve_run_id("monad02_x_20260812-184314");
            assert!(generated);
            assert!(id.starts_with("solo-"));
        });
    }

    /// Unset: the field is still populated, but flagged so analysis code cannot
    /// mistake a solo session for a fleet run.
    #[test]
    fn missing_run_id_is_generated_and_flagged() {
        temp_env::with_var_unset(RUN_ID_ENV, || {
            let (id, generated) = resolve_run_id("monad02_x_20260812-184314");
            assert!(generated);
            assert_eq!(id, "solo-monad02_x_20260812-184314");
        });
    }
}

#[cfg(test)]
mod legacy_sidecar_tests {
    use super::*;

    /// A sidecar written before `run_id` existed must still parse.
    ///
    /// This is not hypothetical: the entire 2026-08-12 fleet run (120 segments)
    /// and every cached capture predate the field. A required field here would
    /// have made csid unable to read its own back catalogue — caught by the
    /// probe test, pinned here on purpose.
    #[test]
    fn sidecar_without_run_id_still_parses() {
        let json = serde_json::json!({
            "schema": "csid-session/1",
            "session_id": "monad02_drift-overnight-illum_20260812-184314",
            "experiment": "drift-overnight-illum",
            "tag": null,
            "radio": {
                "interface": "wlp1s0", "monitor": "wlp1s0mon0", "band": "2.4",
                "channel": 11, "control_freq_mhz": 2462, "center_freq_mhz": null,
                "width": "HT20", "interval_us": 0, "mac_filter": []
            },
            "environment": { "csid_version": "0.1.0" },
            "started_at": "2026-08-12T18:43:14Z",
            "ended_at": null,
            "status": "capturing",
            "summary": null
        });
        let sc: Sidecar = serde_json::from_value(json).expect("legacy sidecar must parse");
        assert_eq!(sc.run_id, "", "legacy sidecars carry no run id");
        assert!(!sc.run_id_generated);

        // The IP-139 groups must not make the back catalogue unreadable.
        assert_eq!(sc.environment.build.revision_source, "");
        assert_eq!(
            sc.filter.fingerprint, "",
            "an unrecorded filter is not the same fact as an unfiltered capture"
        );
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    /// The archive carries exactly ONE distinct `csid_version` — `0.1.0`, the
    /// never-bumped literal — across every capture ever taken, while the daemon
    /// gained injection, time transfer, segmentation, the BLE scanner and the
    /// empty-record counter. A file's provenance could therefore not tell a
    /// July capture from an August one.
    #[test]
    fn a_build_names_itself_or_says_it_cannot() {
        let b = build_meta();
        assert!(
            matches!(b.revision_source.as_str(), "git" | "supplied" | "none"),
            "revision_source is a closed vocabulary, got {:?}",
            b.revision_source
        );
        assert_eq!(
            b.revision.is_empty(),
            b.revision_source == "none",
            "a build with no revision must say so, and one with a revision must name its origin"
        );
        assert_eq!(b.csiq_format_version, csiq::FORMAT_VERSION);
    }

    /// The version literal is what P7 is about. Pin the bump so the next reader
    /// of this file cannot quietly ship another year on `0.1.0`.
    #[test]
    fn the_semantic_version_moved_off_the_never_bumped_literal() {
        assert_ne!(
            env!("CARGO_PKG_VERSION"),
            "0.1.0",
            "0.1.0 is the string the whole archive already carries"
        );
    }

    /// A capture that filtered nothing must SAY it filtered nothing. Leaving
    /// the group empty would make "unfiltered" and "unrecorded" the same value,
    /// and the poolable-group key cannot conflate those.
    #[test]
    fn an_unfiltered_capture_declares_itself_unfiltered() {
        let cfg: ExperimentConfig = toml::from_str(
            r#"
[radio]
interface = "wlp1s0"
channel = 11
width = "HT20"
"#,
        )
        .unwrap();

        let f = FilterMeta::resolve(&cfg);
        assert_eq!(f.fingerprint, NO_FILTER);
        assert!(f.frame_types.is_none());
        assert!(f.rate_n_flags_val.is_none());
        assert!(f.rate_n_flags_mask.is_none());
    }

    /// From 0.5.0 a selection in the profile is the selection on record, and
    /// it leaves the unfiltered pool.
    #[test]
    fn a_filtered_capture_records_its_selection() {
        let cfg: ExperimentConfig = toml::from_str(
            r#"
[radio]
interface = "wlp1s0"
channel = 149
width = "80MHz"
frame_types = ["qos-data"]
phy_filter = "he"
"#,
        )
        .unwrap();

        let f = FilterMeta::resolve(&cfg);
        assert_eq!(f.frame_types, Some(1 << 34));
        assert_eq!(f.rate_n_flags_mask, Some(0x700));
        assert_eq!(f.rate_n_flags_val, Some(0x400));
        assert_ne!(f.fingerprint, NO_FILTER);
    }

    /// Two differently-filtered captures must not land in one poolable group.
    /// This project has already paid for the software version of that mistake
    /// by mixing record classes in one tensor.
    #[test]
    fn different_selections_fingerprint_differently() {
        let a = FilterMeta {
            rate_n_flags_val: Some(0x4100),
            rate_n_flags_mask: Some(0x7F00),
            ..Default::default()
        };
        let b = FilterMeta {
            rate_n_flags_val: Some(0x4200),
            rate_n_flags_mask: Some(0x7F00),
            ..Default::default()
        };

        let fa = a.compute_fingerprint();
        let fb = b.compute_fingerprint();
        assert_ne!(fa, fb);
        assert_ne!(fa, NO_FILTER);
        assert_eq!(fa, a.compute_fingerprint(), "the digest must be stable");
    }

    /// Duration is not selection. Two captures that differ only in how long the
    /// radio was allowed to report are the same measurement and must pool.
    #[test]
    fn bounds_do_not_change_the_fingerprint() {
        let a = FilterMeta {
            frame_types: Some(0b1000),
            ..Default::default()
        };
        let mut b = a.clone();
        b.count = Some(50_000);
        b.timeout_us = Some(600_000_000);

        assert_eq!(a.compute_fingerprint(), b.compute_fingerprint());
    }

    /// `empty_records` must be present on every summary. `NULL` is not zero:
    /// it means the counter did not exist when the file was written, and
    /// `useful_yield` is uncomputable rather than perfect.
    #[test]
    fn empty_records_is_always_serialised() {
        let json = serde_json::to_value(SummaryMeta::default()).unwrap();
        assert!(
            json.get("empty_records").is_some(),
            "a summary that omits the field makes a zero-yield capture look flawless"
        );
        assert_eq!(json["empty_records"], 0);
    }
}

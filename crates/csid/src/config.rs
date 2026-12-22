//! TOML configuration: a node-global file plus one file per experiment.
//!
//! Layout on a deployed node:
//!
//! ```text
//! /etc/csid/config.toml                 # node-global: spool, sync, otel, driver ABI
//! /etc/csid/experiments/<exp>.toml      # one per experiment: radio, capture, stream
//! ```
//!
//! Everything is validated before a radio is touched (`csid validate <exp>`),
//! so an invalid channel/width combination fails loudly at config time rather
//! than halfway into an unattended 30-day run.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::caps;

/// Default node-global config path.
pub const DEFAULT_CONFIG: &str = "/etc/csid/config.toml";
/// Default directory holding per-experiment configs.
pub const DEFAULT_EXPERIMENT_DIR: &str = "/etc/csid/experiments";

// -- node-global --------------------------------------------------------------

/// Node-global configuration (`/etc/csid/config.toml`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalConfig {
    #[serde(default)]
    pub node: NodeConfig,
    #[serde(default)]
    pub sync: SyncConfig,
    #[serde(default)]
    pub otel: OtelConfig,
    #[serde(default)]
    pub driver: DriverConfig,
    /// The bench cockpit's fleet inventory (`csid fleet …`).
    ///
    /// Meaningless on a capture node and normally absent there — but declared
    /// here because this struct is `deny_unknown_fields` and one schema for one
    /// file is worth more than a second config format. An operator who keeps a
    /// single `config.toml` synced to both the laptop and the nodes gets a file
    /// that parses in both places.
    #[serde(default)]
    pub fleet: crate::fleet::FleetConfig,
}

/// Node identity and local storage.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Session spool root. One subdirectory per session.
    pub spool: PathBuf,
    /// Override the reported hostname (defaults to the system hostname).
    #[serde(default)]
    pub hostname: Option<String>,
    /// Where a running session publishes `csid-status/1` (see [`crate::status`]).
    ///
    /// Node-global rather than per-experiment: there is one radio, so there is
    /// one capture, so there is one status document — and a reader that had to
    /// know which experiment is running in order to find out what is running
    /// would be solving the problem backwards.
    ///
    /// An empty path disables publication.
    #[serde(default = "default_status_path")]
    pub status_path: PathBuf,

    /// node_exporter textfile-collector directory for `csid_session.prom`, the
    /// running session's identity as one info series (see
    /// [`crate::status::SessionInfoFile`]). Every other csid metric carries only
    /// `host`; this is the series they join against for run, session, profile,
    /// tuning and version. An empty path disables it.
    #[serde(default = "default_session_textfile_dir")]
    pub session_textfile_dir: PathBuf,

    /// Refuse to OPEN a persisting session with less than this much free space
    /// on the spool filesystem, in gigabytes. `0` disables the check.
    ///
    /// The last line of defence, and the one that was missing on 2026-08-17. The
    /// fleet started a 16 h capture on nodes holding between 843 MB and 5.2 GB
    /// free. monad02 filled at hour 13: its durable writer failed, the OOM
    /// killer took csid during teardown, and the session was never closed — so
    /// the sidecar was never sealed, `time_transfer.parquet` was never written,
    /// and `csid-sync` skipped the directory forever. Three hours of one of five
    /// receivers, and the whole run's time transfer left with a single copy.
    ///
    /// Every part of that was predictable BEFORE the radio was tuned. A capture
    /// that cannot fit should fail at second zero with a number in the message,
    /// not at hour thirteen with an OOM. Refusing costs a re-run; the other way
    /// costs the night.
    ///
    /// Not checked when `capture.persist = false` — such a session writes only
    /// its sidecar and cannot fill anything.
    #[serde(default = "default_min_free_gb")]
    pub min_free_gb: f64,
}

fn default_min_free_gb() -> f64 {
    5.0
}

fn default_status_path() -> PathBuf {
    // Beside the live socket: both are volatile, both belong to the running
    // session, and `RuntimeDirectory=csid` already creates the directory.
    PathBuf::from("/run/csid/status.json")
}

fn default_session_textfile_dir() -> PathBuf {
    // The same directory as `csid_burst.prom` and `csid_airtime.prom`.
    PathBuf::from("/var/lib/node_exporter/textfile_collector")
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            spool: PathBuf::from("/var/lib/csid"),
            hostname: None,
            status_path: default_status_path(),
            session_textfile_dir: default_session_textfile_dir(),
            min_free_gb: default_min_free_gb(),
        }
    }
}

/// S3 shipping (executed by the sync unit, described here for the sidecar).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyncConfig {
    #[serde(default)]
    pub enabled: bool,
    /// rclone remote name, e.g. `hetzner`.
    #[serde(default)]
    pub remote: String,
    #[serde(default)]
    pub bucket: String,
    /// Key prefix; the session lands at `<prefix>/<host>/<session_id>/`.
    #[serde(default)]
    pub prefix: String,
    /// ACCEPTED AND IGNORED. Retention is not implemented in this binary.
    ///
    /// The live knob is `CSID_PRUNE_GRACE_DAYS` in the systemd environment,
    /// read by `scripts/csid-prune`; the floor beside it is
    /// `CSID_PRUNE_MIN_FREE_GB`. This field is parsed only so a `config.toml`
    /// written before 2026-08-18 still loads — `SyncConfig` is
    /// `deny_unknown_fields`, so dropping it would make old configs a hard
    /// startup error rather than a no-op.
    ///
    /// It was worse than dead: csiscope rendered it as "prune after N days", so
    /// the one retention number an operator could see was the one that did
    /// nothing. Do not add a reader for it — give the script the knob.
    #[serde(default)]
    pub prune_after_days: u32,
}

/// OpenTelemetry export (off by default — journald always works).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OtelConfig {
    #[serde(default)]
    pub enabled: bool,
    /// OTLP endpoint of the node-local Grafana Alloy.
    #[serde(default)]
    pub endpoint: String,
}

/// Driver ABI coupling, externalised so a driver revision is a config change
/// rather than a recompile.
///
/// Defaults are taken from the `iax` (fflq) iwlwifi backport sources ported by
/// IP-112 — `iwl-vendor-cmd.h`:
///
/// ```text
/// #define INTEL_OUI                       0x001735
/// IWL_MVM_VENDOR_CMD_CSI_EVENT  = 0x24
/// IWL_MVM_VENDOR_ATTR_CSI_HDR   = 0x4d
/// IWL_MVM_VENDOR_ATTR_CSI_DATA  = 0x4e
/// ```
///
/// The same subcommand serves two roles: sent *as a command* it registers this
/// socket's netlink portid with the driver (`iwl_mvm_vendor_csi_register`), and
/// the driver then delivers CSI **events** unicast to that portid. `csid doctor`
/// prints the values in use.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DriverConfig {
    /// Vendor OUI used by the CSI vendor command/event (Intel = 0x001735).
    #[serde(default = "default_vendor_oui")]
    pub vendor_oui: u32,
    /// Vendor subcommand: registers the portid, and tags the delivered events.
    #[serde(default = "default_csi_subcmd")]
    pub csi_event_subcmd: u32,
    /// Event attribute holding the CSI header blob.
    #[serde(default = "default_attr_hdr")]
    pub attr_csi_hdr: u16,
    /// Event attribute holding the CSI matrix blob.
    #[serde(default = "default_attr_data")]
    pub attr_csi_data: u16,
}

fn default_vendor_oui() -> u32 {
    0x001735 // INTEL_OUI
}
fn default_csi_subcmd() -> u32 {
    0x24 // IWL_MVM_VENDOR_CMD_CSI_EVENT
}
fn default_attr_hdr() -> u16 {
    0x4d // IWL_MVM_VENDOR_ATTR_CSI_HDR
}
fn default_attr_data() -> u16 {
    0x4e // IWL_MVM_VENDOR_ATTR_CSI_DATA
}

impl Default for DriverConfig {
    fn default() -> Self {
        DriverConfig {
            vendor_oui: default_vendor_oui(),
            csi_event_subcmd: default_csi_subcmd(),
            attr_csi_hdr: default_attr_hdr(),
            attr_csi_data: default_attr_data(),
        }
    }
}

// -- per-experiment -----------------------------------------------------------

/// One experiment's capture configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExperimentConfig {
    /// Slug used in the session id; defaults to the file stem.
    #[serde(default)]
    pub experiment: Option<String>,
    /// Free-form operator tag recorded in the sidecar.
    #[serde(default)]
    pub tag: Option<String>,
    pub radio: RadioConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    /// Only read when `capture.mode = "inject"`.
    #[serde(default)]
    pub inject: InjectConfig,
    /// Fleet-side BLE co-capture (IP-106 R5). Off unless `enabled = true`.
    #[serde(default)]
    pub ble: BleConfig,
    /// Time transfer over the illumination stream. Off unless `enabled = true`.
    #[serde(default)]
    pub timesync: TimesyncConfig,
    #[serde(default)]
    pub stream: StreamConfig,
    /// Live burst statistic of the injector's frames for the zone map. Off unless `enabled = true`.
    #[serde(default)]
    pub burst: BurstConfig,
    #[serde(default)]
    pub export: ExportConfig,
    /// Frame census on the monitor interface. Off unless `enabled = true`.
    #[serde(default)]
    pub census: CensusConfig,
    /// Channel survey on the management radio at open and close. Off unless
    /// `enabled = true`.
    #[serde(default)]
    pub survey: SurveyConfig,
    /// Only read when `capture.mode = "sta"`.
    #[serde(default)]
    pub sta: StaConfig,
    /// Only read when `capture.mode = "ap"`.
    #[serde(default)]
    pub ap: ApConfig,
    /// Address and paced traffic of an associated capture (`sta` or `ap`).
    #[serde(default)]
    pub link: LinkConfig,
    /// 802.11bf-shaped sensing over the link (`sta` or `ap`). Off unless
    /// `enabled = true`.
    #[serde(default)]
    pub sensing: SensingConfig,
}

/// 802.11bf-shaped sensing over an associated link: a measurement setup,
/// paced measurement instances, a termination, and a label for every CSI
/// record that belongs to an instance. See [`crate::sensing`].
///
/// One end is the `initiator`, the other the `responder`. Either the access
/// point or the station may initiate. The responder learns the rate and the
/// exchange from the setup request, so its own `rate_hz` and `exchange` are
/// not read.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SensingConfig {
    #[serde(default)]
    pub enabled: bool,
    /// `initiator` or `responder`.
    #[serde(default = "default_sensing_role")]
    pub role: String,
    /// `si2sr` (initiator → responder only) or `both` (the responder sounds
    /// back after each instance). Initiator only.
    #[serde(default = "default_sensing_exchange")]
    pub exchange: String,
    /// Measurement instances per second. Initiator only.
    #[serde(default = "default_sensing_rate")]
    pub rate_hz: u32,
    /// UDP payload of every sensing datagram, header included.
    #[serde(default = "default_link_payload")]
    pub payload_bytes: usize,
    /// UDP port on both ends.
    #[serde(default = "default_sensing_port")]
    pub port: u16,
    /// How long the initiator repeats its setup request before it gives up.
    #[serde(default = "default_sensing_setup_timeout")]
    pub setup_timeout_s: u64,
    /// Half-width of the label join's acceptance window, in µs, around the
    /// median delay between a CSI record and its datagram reaching the socket.
    #[serde(default = "default_sensing_window")]
    pub join_window_us: u64,
    /// Responder only (0.6.0): answer a setup from ANY station on the link,
    /// each in its own setup, instead of from `link.peer` alone. An access point
    /// with several stations then labels every station's records, per station.
    #[serde(default)]
    pub multi_peer: bool,
    /// Initiator only (0.6.0), with `exchange = "both"`: after this many seconds
    /// without an SR2SI the responder is taken as gone, the instances stop and
    /// the setup request is repeated until a responder answers again. 0 keeps
    /// the 0.5.0 behaviour (send instances until the session ends).
    #[serde(default = "default_sensing_responder_lost")]
    pub responder_lost_s: u64,
}

fn default_sensing_responder_lost() -> u64 {
    10
}

fn default_sensing_role() -> String {
    "responder".into()
}
fn default_sensing_exchange() -> String {
    "both".into()
}
fn default_sensing_rate() -> u32 {
    100
}
fn default_sensing_port() -> u16 {
    4950
}
fn default_sensing_setup_timeout() -> u64 {
    60
}
fn default_sensing_window() -> u64 {
    2000
}

impl Default for SensingConfig {
    fn default() -> Self {
        SensingConfig {
            enabled: false,
            role: default_sensing_role(),
            exchange: default_sensing_exchange(),
            rate_hz: default_sensing_rate(),
            payload_bytes: default_link_payload(),
            port: default_sensing_port(),
            setup_timeout_s: default_sensing_setup_timeout(),
            join_window_us: default_sensing_window(),
            multi_peer: false,
            responder_lost_s: default_sensing_responder_lost(),
        }
    }
}

impl SensingConfig {
    /// Checks that need the link block beside this one.
    pub fn validate(&self, link: &LinkConfig) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if link.address.is_empty() || link.peer.is_empty() {
            anyhow::bail!("sensing.enabled needs link.address and link.peer");
        }
        if link.traffic_hz > 0 {
            anyhow::bail!(
                "sensing.enabled needs link.traffic_hz = 0: the sensing instances are the paced \
                 stream, and a second stream would put unlabelled frames between them"
            );
        }
        match self.role.as_str() {
            "initiator" | "responder" => {}
            other => anyhow::bail!("sensing.role must be initiator or responder (got {other:?})"),
        }
        if crate::sensing::Exchange::parse(&self.exchange).is_none() {
            anyhow::bail!(
                "sensing.exchange must be si2sr or both (got {:?})",
                self.exchange
            );
        }
        if !(1..=500).contains(&self.rate_hz) {
            anyhow::bail!("sensing.rate_hz must be 1..=500 (got {})", self.rate_hz);
        }
        if !(crate::sensing::HEADER_LEN..=1400).contains(&self.payload_bytes) {
            anyhow::bail!(
                "sensing.payload_bytes must be {}..=1400 (got {})",
                crate::sensing::HEADER_LEN,
                self.payload_bytes
            );
        }
        if self.port == 0 {
            anyhow::bail!("sensing.port must not be 0");
        }
        if !(1..=600).contains(&self.setup_timeout_s) {
            anyhow::bail!(
                "sensing.setup_timeout_s must be 1..=600 (got {})",
                self.setup_timeout_s
            );
        }
        // A window wider than half an instance period would let one record
        // reach the datagram of the next instance.
        let half_period_us = 500_000 / u64::from(self.rate_hz);
        if self.join_window_us == 0 || self.join_window_us >= half_period_us {
            anyhow::bail!(
                "sensing.join_window_us must be 1..{half_period_us} at {} Hz (got {})",
                self.rate_hz,
                self.join_window_us
            );
        }
        if self.multi_peer && self.role != "responder" {
            anyhow::bail!(
                "sensing.multi_peer is a responder setting: an initiator senses one peer, the \
                 `link.peer` it sends its setup to"
            );
        }
        if self.responder_lost_s > 3600 {
            anyhow::bail!(
                "sensing.responder_lost_s must be 0..=3600 (got {})",
                self.responder_lost_s
            );
        }
        Ok(())
    }
}

/// Frame census — who is on the air, from the raw 802.11 header, for the
/// whole session. See [`crate::census`] for why the CSI record's own source
/// address cannot answer that after the first minutes of a session.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CensusConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Busiest transmitters and beaconing BSSIDs named in the sidecar.
    #[serde(default = "default_census_top_n")]
    pub top_n: usize,
    /// Distinct transmitters tracked for the session total. Beyond this the
    /// count is reported as capped rather than growing without bound on a
    /// channel full of randomised addresses.
    #[serde(default = "default_census_max_transmitters")]
    pub max_transmitters: usize,
    /// 0.7.0: write every VHT/HE compressed beamforming report heard in the
    /// clear, whole (radiotap + MPDU), to `bfi.bin`. Off by default: the
    /// census otherwise never keeps a frame.
    #[serde(default)]
    pub record_bfi: bool,
    /// 0.7.0: stop recording once `bfi.bin` reaches this size (MiB); the
    /// sidecar counts the reports dropped after that.
    #[serde(default = "default_census_bfi_max_mb")]
    pub bfi_max_mb: u64,
}

fn default_census_bfi_max_mb() -> u64 {
    1024
}

fn default_census_top_n() -> usize {
    32
}
fn default_census_max_transmitters() -> usize {
    4096
}

impl Default for CensusConfig {
    fn default() -> Self {
        CensusConfig {
            enabled: false,
            top_n: default_census_top_n(),
            max_transmitters: default_census_max_transmitters(),
            record_bfi: false,
            bfi_max_mb: default_census_bfi_max_mb(),
        }
    }
}

impl CensusConfig {
    pub fn validate(&self) -> Result<()> {
        if self.record_bfi && !self.enabled {
            anyhow::bail!(
                "census.record_bfi needs census.enabled: the beamforming reports are the \
                 census's own frames, and no census reads them"
            );
        }
        if !self.enabled {
            return Ok(());
        }
        if self.record_bfi && !(1..=16384).contains(&self.bfi_max_mb) {
            anyhow::bail!(
                "census.bfi_max_mb must be 1..=16384 (got {})",
                self.bfi_max_mb
            );
        }
        if self.top_n == 0 || self.top_n > 1024 {
            anyhow::bail!("census.top_n must be 1..=1024 (got {})", self.top_n);
        }
        if self.max_transmitters < self.top_n {
            anyhow::bail!(
                "census.max_transmitters ({}) must be >= census.top_n ({})",
                self.max_transmitters,
                self.top_n
            );
        }
        Ok(())
    }
}

/// Channel survey on the **management** radio. See [`crate::survey`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SurveyConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The radio to scan with. The management radio, never the capture radio:
    /// a scan retunes the interface it runs on.
    #[serde(default = "default_survey_interface")]
    pub interface: String,
    /// Wall-clock bound on one `iw` call, seconds.
    #[serde(default = "default_survey_timeout_s")]
    pub timeout_s: u64,
    /// BSS entries kept per survey, strongest first.
    #[serde(default = "default_survey_max_bss")]
    pub max_bss: usize,
}

fn default_survey_interface() -> String {
    "wlan0".to_string()
}
fn default_survey_timeout_s() -> u64 {
    20
}
fn default_survey_max_bss() -> usize {
    64
}

impl Default for SurveyConfig {
    fn default() -> Self {
        SurveyConfig {
            enabled: false,
            interface: default_survey_interface(),
            timeout_s: default_survey_timeout_s(),
            max_bss: default_survey_max_bss(),
        }
    }
}

impl SurveyConfig {
    pub fn validate(&self, capture_interface: &str, monitor: &str) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.interface.is_empty() {
            anyhow::bail!("survey.interface must be set");
        }
        if self.interface == capture_interface || self.interface == monitor {
            anyhow::bail!(
                "survey.interface {:?} is the capture radio — a scan retunes the interface it \
                 runs on and would destroy the capture. Point it at the management radio.",
                self.interface
            );
        }
        if self.timeout_s == 0 || self.timeout_s > 120 {
            anyhow::bail!("survey.timeout_s must be 1..=120 (got {})", self.timeout_s);
        }
        Ok(())
    }
}

/// Associated (STA-mode) capture: CSI from the frames an access point sends
/// this node while it is a client of that access point (IP-139 C6).
///
/// The link owns the channel and the width, so `[radio].channel` and
/// `[radio].width` are **not read** in this mode — both are observed off the
/// association and recorded as observed in the sidecar. Nothing here
/// associates: the supplicant is the operator's, and this block only says
/// what the session refuses to run without.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StaConfig {
    /// Fail at setup when the interface is not associated. Default `true`:
    /// an empty capture that looks like a quiet channel is the failure mode
    /// this fleet already knows.
    #[serde(default = "default_sta_require_assoc")]
    pub require_assoc: bool,
    /// Refuse a link to any other SSID. Empty accepts whatever is associated.
    #[serde(default)]
    pub ssid: String,
    /// Refuse a link to any other BSSID. Empty accepts whatever is associated.
    #[serde(default)]
    pub bssid: String,
    /// `true`: csid associates the capture interface itself. It runs its own
    /// `wpa_supplicant` on `[radio].interface` for the length of the session,
    /// with `ssid`, `passphrase` and the frequency of `[radio].channel`, and
    /// stops it at close. Default `false`: the supplicant is the operator's.
    #[serde(default)]
    pub manage: bool,
    /// WPA2 passphrase for a managed association (8..=63 characters). Kept
    /// out of the sidecar.
    #[serde(default, skip_serializing)]
    pub passphrase: String,
    /// 802.11 power save on a managed association. Default `false` (off).
    ///
    /// One PPDU is one CSI record at the access point. Measured 2026-12-02,
    /// monad03 to monad02, ch149 80 MHz HE, 20 s of 100 datagrams per second
    /// inside a 45 s access-point session (whole-session counts, n = 1): with
    /// the kernel's default (on) the access point recorded 408 CSI records
    /// for 2,014 datagrams; with power save off it recorded 2,146 for 2,013.
    /// That is consistent with power save batching the station's frames into
    /// fewer, larger PPDUs.
    #[serde(default)]
    pub power_save: bool,
}

fn default_sta_require_assoc() -> bool {
    true
}

impl Default for StaConfig {
    fn default() -> Self {
        StaConfig {
            require_assoc: default_sta_require_assoc(),
            ssid: String::new(),
            bssid: String::new(),
            manage: false,
            passphrase: String::new(),
            power_save: false,
        }
    }
}

/// Access-point capture (`capture.mode = "ap"`): CSI from the frames the
/// stations of this node's own access point send it.
///
/// The AX210 runs an access point on 5 GHz only when its firmware holds a
/// country that permits initiating radiation on the channel. Three facts,
/// measured on monad02 on 2026-12-02 (firmware 78, iax patch 0024,
/// `lar_disable=0`), shape this block:
///
/// 1. After a firmware start every 5 GHz channel is NO-IR. The firmware
///    learns the country from a scan (`regulatory = "scan"`) or is told it
///    (`regulatory = "country"`).
/// 2. The firmware restarts when the last interface of the radio goes down.
///    A scan-learned country is lost then; a country set with the vendor
///    command is replayed by the driver. So the station interface
///    `[radio].interface` stays up for the whole session and the access point
///    runs on a second interface, `[ap].interface`.
/// 3. `hostapd` on the station interface itself cycles it, and with a
///    scan-learned country the channel is NO-IR again before the first beacon.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApConfig {
    /// `true`: csid creates the AP interface, warms the regulatory state up,
    /// runs `hostapd` for the length of the session and stops it at close.
    /// Default `false`: an access point already runs on `interface`, and
    /// csid only observes it.
    #[serde(default)]
    pub manage: bool,
    /// The access-point interface on the same radio as `[radio].interface`.
    #[serde(default = "default_ap_interface")]
    pub interface: String,
    /// Network name. Required when `manage = true`. In observe mode a
    /// non-empty value refuses an access point with any other name.
    #[serde(default)]
    pub ssid: String,
    /// WPA2 passphrase (8..=63 characters). Kept out of the sidecar.
    #[serde(default, skip_serializing)]
    pub passphrase: String,
    /// Highest PHY generation the access point offers: `ht`, `vht` or `he`.
    #[serde(default = "default_ap_phy")]
    pub phy: String,
    /// How the firmware gets its country: `scan` (scan on the station
    /// interface until the channel loses NO-IR), `country` (send `country`
    /// with the vendor command, then check the channel) or `none` (check only).
    #[serde(default = "default_ap_regulatory")]
    pub regulatory: String,
    /// Two-letter country for `regulatory = "country"`.
    #[serde(default)]
    pub country: String,
    /// How long the regulatory warm-up may take before the session fails.
    #[serde(default = "default_ap_warmup_s")]
    pub warmup_timeout_s: u64,
    /// Answer 802.11mc FTM requests (`ftm_responder=1` in hostapd). Default
    /// `false`. On 2026-12-02 a station AX210 ranged to an AX210 access point
    /// with it (`iw dev <if> measurement ftm_request`); csid records CSI only
    /// and does not run the initiator.
    #[serde(default)]
    pub ftm_responder: bool,
    /// 0.7.0: hand out addresses on the access point for the session, with
    /// `dnsmasq` on `interface`: `"start,end[,netmask][,lease]"`, e.g.
    /// `"10.149.0.100,10.149.0.200,255.255.255.0,10m"`. Empty (default): no
    /// DHCP, every station needs a static `[link].address`. No router and no
    /// DNS are offered, so a phone keeps its mobile data as the way out.
    #[serde(default)]
    pub dhcp_range: String,
}

fn default_ap_interface() -> String {
    "ap0".to_string()
}
fn default_ap_phy() -> String {
    "he".to_string()
}
fn default_ap_regulatory() -> String {
    "scan".to_string()
}
fn default_ap_warmup_s() -> u64 {
    45
}

impl Default for ApConfig {
    fn default() -> Self {
        ApConfig {
            manage: false,
            interface: default_ap_interface(),
            ssid: String::new(),
            passphrase: String::new(),
            phy: default_ap_phy(),
            regulatory: default_ap_regulatory(),
            country: String::new(),
            warmup_timeout_s: default_ap_warmup_s(),
            ftm_responder: false,
            dhcp_range: String::new(),
        }
    }
}

/// `[ap].dhcp_range` against `[link].address`: both ends of the pool inside
/// the access point's own subnet, the access point's address outside the pool.
pub fn validate_dhcp_range(range: &str, address: &str) -> Result<()> {
    use std::net::Ipv4Addr;
    let bad = |why: &str| anyhow::anyhow!("ap.dhcp_range {range:?}: {why}");
    if !range
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == ',')
    {
        return Err(bad("only digits, letters, dots and commas"));
    }
    let (ip, prefix) = address
        .split_once('/')
        .ok_or_else(|| bad("needs link.address (CIDR) on the access point"))?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| bad("link.address is not IPv4"))?;
    let prefix: u32 = prefix
        .parse()
        .map_err(|_| bad("link.address has no prefix"))?;
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    let net = u32::from(ip) & mask;
    let fields: Vec<&str> = range.split(',').collect();
    if !(2..=4).contains(&fields.len()) {
        return Err(bad("must be start,end[,netmask][,lease]"));
    }
    let start: Ipv4Addr = fields[0].parse().map_err(|_| bad("start is not IPv4"))?;
    let end: Ipv4Addr = fields[1].parse().map_err(|_| bad("end is not IPv4"))?;
    let (s, e) = (u32::from(start), u32::from(end));
    if e < s {
        return Err(bad("end is below start"));
    }
    if s & mask != net || e & mask != net {
        return Err(bad(&format!("the pool must lie inside {address}")));
    }
    if (s..=e).contains(&u32::from(ip)) {
        return Err(bad(&format!(
            "the pool contains the access point's own address {ip}"
        )));
    }
    if let Some(m) = fields.get(2) {
        let m: Ipv4Addr = m.parse().map_err(|_| bad("netmask is not IPv4"))?;
        if u32::from(m) != mask {
            return Err(bad(&format!("netmask {m} disagrees with /{prefix}")));
        }
    }
    if let Some(l) = fields.get(3) {
        let digits = l.trim_end_matches(['s', 'm', 'h', 'd']);
        let ok = *l == "infinite"
            || (!digits.is_empty()
                && digits.chars().all(|c| c.is_ascii_digit())
                && l.len() - digits.len() <= 1);
        if !ok {
            return Err(bad("lease must be a number with s/m/h/d, or infinite"));
        }
    }
    Ok(())
}

/// The IP side of an associated capture (`sta` or `ap`): an address on the
/// link interface and a paced stream of datagrams to the peer.
///
/// An associated link carries CSI only for frames that are on the air, and an
/// idle link carries beacons and little else. The paced stream is what the
/// monitor-mode injector is to a `passive`/`inject` pair: it sets the frame
/// rate. The frames are ordinary QoS data frames, so the rate control of the
/// link picks their PHY and their width, up to the negotiated one. That is
/// the only way to get HE CSI at 80 MHz (996 tones) out of this radio pair,
/// but the width follows the link margin and is not commanded. Run the stream
/// on both ends to get CSI in both directions.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkConfig {
    /// Address in CIDR form to put on the link interface for the session
    /// (e.g. `192.168.77.1/24`). Empty leaves addressing alone.
    #[serde(default)]
    pub address: String,
    /// IPv4 address of the other end. Required when `traffic_hz > 0`.
    #[serde(default)]
    pub peer: String,
    /// Datagrams per second to `peer` (UDP, discard port 9). `0` = no stream.
    #[serde(default)]
    pub traffic_hz: u32,
    /// UDP payload size in bytes.
    #[serde(default = "default_link_payload")]
    pub payload_bytes: usize,
    /// Fixed transmit power of the link interface in dBm, set after the link
    /// is up. `None` leaves the driver's choice.
    ///
    /// Set it on both ends. The AX210 firmware lists 22 dBm for every 5 GHz
    /// channel, and the regulatory database of the kernel allows 13 dBm in SK
    /// on 5725-5875 MHz (channels 149-165). The firmware limit is not the
    /// legal one.
    #[serde(default)]
    pub tx_power_dbm: Option<u32>,
    /// Fixed transmit rate towards every peer of the link, as the driver's
    /// `rate_n_flags` word (0.10.0). `None` leaves the firmware's rate scaling.
    ///
    /// Without it the firmware picks each frame's PHY and width, and a weak
    /// link sounds at 40 MHz, 20 MHz or a legacy rate. The word goes to the
    /// driver's per-peer `fixed_rate` debugfs file, once per association; a
    /// refused write is counted in `summary.link_rates`, never fatal. Set it
    /// on both ends: each end fixes only the frames it sends.
    ///
    /// `0x15400` is HE, 80 MHz, MCS 0, one stream, antenna A, LDPC, by the
    /// version 2 layout of the driver's `fw/api/rs.h`. It is the one-stream
    /// form of `0x1D410`, the two-stream word the firmware accepted on
    /// 2026-12-02 and which cut delivery to 2-4 Hz at -80 dBm. A fixed rate
    /// removes the fallback to a narrower frame, so a link too weak for it
    /// loses frames. `summary.link_rates` and `link-rates.jsonl` show the rate
    /// the link really used.
    #[serde(default)]
    pub fixed_rate: Option<u32>,
}

fn default_link_payload() -> usize {
    200
}

impl Default for LinkConfig {
    fn default() -> Self {
        LinkConfig {
            address: String::new(),
            peer: String::new(),
            traffic_hz: 0,
            payload_bytes: default_link_payload(),
            tx_power_dbm: None,
            fixed_rate: None,
        }
    }
}

fn validate_passphrase(field: &str, p: &str) -> Result<()> {
    if !(8..=63).contains(&p.len()) || !p.is_ascii() || p.contains('"') || p.contains('\n') {
        anyhow::bail!("{field} must be 8..=63 ASCII characters with no quote or newline");
    }
    Ok(())
}

fn validate_ssid(field: &str, s: &str) -> Result<()> {
    if s.is_empty() || s.len() > 32 || !s.is_ascii() || s.contains('"') || s.contains('\n') {
        anyhow::bail!("{field} must be 1..=32 ASCII characters with no quote or newline");
    }
    Ok(())
}

fn is_iface_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl ApConfig {
    pub fn validate(&self, radio_interface: &str) -> Result<()> {
        if !is_iface_name(&self.interface) {
            anyhow::bail!("ap.interface {:?} is not an interface name", self.interface);
        }
        if self.interface == radio_interface {
            anyhow::bail!(
                "ap.interface must differ from radio.interface ({radio_interface}): hostapd \
                 cycles the interface it runs on and the firmware restarts; a scan-learned \
                 country is lost and the channel is NO-IR again before the first beacon"
            );
        }
        if !self.manage {
            return Ok(());
        }
        validate_ssid("ap.ssid", &self.ssid)?;
        validate_passphrase("ap.passphrase", &self.passphrase)?;
        if !matches!(self.phy.as_str(), "ht" | "vht" | "he") {
            anyhow::bail!("ap.phy must be ht, vht or he (got {:?})", self.phy);
        }
        match self.regulatory.as_str() {
            "scan" | "none" => {}
            "country" => {
                if self.country.len() != 2 || !self.country.chars().all(|c| c.is_ascii_uppercase())
                {
                    anyhow::bail!(
                        "ap.regulatory = \"country\" needs ap.country as two capital letters \
                         (got {:?})",
                        self.country
                    );
                }
            }
            other => anyhow::bail!("ap.regulatory must be scan, country or none (got {other:?})"),
        }
        if !(5..=300).contains(&self.warmup_timeout_s) {
            anyhow::bail!(
                "ap.warmup_timeout_s must be 5..=300 (got {})",
                self.warmup_timeout_s
            );
        }
        Ok(())
    }
}

impl LinkConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.address.is_empty() {
            let (ip, prefix) = self.address.split_once('/').ok_or_else(|| {
                anyhow::anyhow!(
                    "link.address {:?} must be CIDR, e.g. 192.168.77.1/24",
                    self.address
                )
            })?;
            if ip.parse::<std::net::Ipv4Addr>().is_err()
                || !prefix.parse::<u8>().is_ok_and(|p| (8..=30).contains(&p))
            {
                anyhow::bail!(
                    "link.address {:?} is not an IPv4 CIDR with a /8../30 prefix",
                    self.address
                );
            }
        }
        if !self.peer.is_empty() && self.peer.parse::<std::net::Ipv4Addr>().is_err() {
            anyhow::bail!("link.peer {:?} is not an IPv4 address", self.peer);
        }
        if let Some(p) = self.tx_power_dbm {
            if p > 30 {
                anyhow::bail!("link.tx_power_dbm must be 0..=30 (got {p})");
            }
        }
        if self.fixed_rate == Some(0) {
            anyhow::bail!("link.fixed_rate 0 means no fixed rate: leave the key out");
        }
        if self.traffic_hz > 0 {
            if self.traffic_hz > 2000 {
                anyhow::bail!("link.traffic_hz must be 0..=2000 (got {})", self.traffic_hz);
            }
            if self.peer.is_empty() {
                anyhow::bail!("link.traffic_hz > 0 needs link.peer");
            }
            if self.address.is_empty() {
                anyhow::bail!(
                    "link.traffic_hz > 0 needs link.address: without an address on the link \
                     interface the datagrams leave through the management radio"
                );
            }
            if !(16..=1400).contains(&self.payload_bytes) {
                anyhow::bail!(
                    "link.payload_bytes must be 16..=1400 (got {})",
                    self.payload_bytes
                );
            }
        }
        Ok(())
    }
}

/// Bit index of one 802.11 frame type in the firmware's CSI frame-type
/// bitmap: `(subtype << 2) | type`, the low six bits of the frame-control
/// field shifted right by two, as the header comment describes it
/// (`fw/api/datapath.h`, `iwl_channel_estimation_cfg.frame_types`).
///
/// **The mapping is not confirmed on hardware.** On 2026-12-02 (monad03,
/// station on an AX210 access point) `["beacon"]` alone cut the HE data
/// records from the access point from about 100 Hz to 6.2 Hz, but did not
/// remove them, and gave 0.85 Hz of legacy records against a 10 Hz beacon
/// rate. A filter built from these names selects something, and not
/// exactly the named types.
pub fn frame_type_bit(name: &str) -> Option<u32> {
    // (type, subtype): management = 0, control = 1, data = 2.
    let (ty, subtype): (u32, u32) = match name {
        "assoc-req" => (0, 0),
        "assoc-resp" => (0, 1),
        "probe-req" => (0, 4),
        "probe-resp" => (0, 5),
        "beacon" => (0, 8),
        "disassoc" => (0, 10),
        "auth" => (0, 11),
        "deauth" => (0, 12),
        "action" => (0, 13),
        "action-noack" => (0, 14),
        "trigger" => (1, 2),
        "bf-report-poll" => (1, 4),
        "ndpa" => (1, 5),
        "block-ack-req" => (1, 8),
        "block-ack" => (1, 9),
        "ps-poll" => (1, 10),
        "rts" => (1, 11),
        "cts" => (1, 12),
        "ack" => (1, 13),
        "data" => (2, 0),
        "null" => (2, 4),
        "qos-data" => (2, 8),
        "qos-null" => (2, 12),
        _ => return None,
    };
    Some((subtype << 2) | ty)
}

/// The frame-type bitmap for a list of names. An empty list is "every type".
pub fn frame_type_mask(names: &[String]) -> Result<u64> {
    if names.is_empty() {
        return Ok(u64::MAX);
    }
    let mut mask = 0u64;
    for n in names {
        let bit = frame_type_bit(n).ok_or_else(|| {
            anyhow::anyhow!(
                "radio.frame_types: {n:?} is not a frame type this build names \
                 (e.g. \"qos-data\", \"data\", \"beacon\", \"ack\", \"ndpa\", \"action-noack\")"
            )
        })?;
        mask |= 1u64 << bit;
    }
    Ok(mask)
}

/// `(mask, value)` over the firmware's `rate_n_flags` word (version 2 layout,
/// `fw/api/rs.h`): bits 10..8 are the modulation type, bits 13..11 the channel
/// width. Empty `phy` and no `width` give `(0, 0)`, which matches every frame.
pub fn rate_filter(phy: &str, width_mhz: Option<u32>) -> Result<(u32, u32)> {
    let mut mask = 0u32;
    let mut value = 0u32;
    if !phy.is_empty() {
        let m = match phy {
            "cck" => 0,
            "legacy" => 1,
            "ht" => 2,
            "vht" => 3,
            "he" => 4,
            "eht" => 5,
            other => anyhow::bail!(
                "radio.phy_filter {other:?} is not one of cck, legacy, ht, vht, he, eht"
            ),
        };
        mask |= 0x7 << 8;
        value |= m << 8;
    }
    if let Some(w) = width_mhz {
        let b = match w {
            20 => 0,
            40 => 1,
            80 => 2,
            160 => 3,
            other => anyhow::bail!("radio.width_filter {other} is not one of 20, 40, 80, 160"),
        };
        mask |= 0x7 << 11;
        value |= b << 11;
    }
    Ok((mask, value))
}

/// Radio / monitor-interface configuration.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RadioConfig {
    /// The AX210 netdev (e.g. `wlp1s0`).
    pub interface: String,
    /// Monitor interface to create/use (e.g. `wlp1s0mon0`).
    #[serde(default = "default_monitor")]
    pub monitor: String,
    /// 802.11 control channel number.
    pub channel: u32,
    /// Band; required for 6 GHz because channel numbering overlaps 2.4 GHz.
    #[serde(default)]
    pub band: Option<caps::Band>,
    /// Monitor width.
    pub width: caps::WidthCfg,
    /// CSI rate cap in microseconds; `0` = unthrottled (measured ceiling
    /// ~608 Hz on a busy 20 MHz channel).
    #[serde(default)]
    pub interval_us: u32,
    /// Optional source-MAC allowlist (`csi_addresses` debugfs knob).
    #[serde(default)]
    pub mac_filter: Vec<String>,
    /// Frame types the firmware collects CSI for, by name (see
    /// [`frame_type_bit`], whose mapping is not confirmed on hardware).
    /// Empty collects every type.
    #[serde(default)]
    pub frame_types: Vec<String>,
    /// Collect CSI only for frames of this PHY generation: `cck`, `legacy`,
    /// `ht`, `vht`, `he` or `eht`. Empty collects every PHY.
    #[serde(default)]
    pub phy_filter: String,
    /// Collect CSI only for frames of this width in MHz (20, 40, 80, 160).
    #[serde(default)]
    pub width_filter: Option<u32>,
}

fn default_monitor() -> String {
    "mon0".to_string()
}

/// Capture-session behaviour.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureConfig {
    /// `passive` (ambient traffic) or `inject` (passive capture **plus** the
    /// paced monitor-mode injector configured under `[inject]`).
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Session duration; `None` runs until stopped (systemd `RuntimeMaxSec`
    /// remains the outer bound).
    #[serde(default, with = "humantime_serde::option")]
    pub duration: Option<Duration>,
    /// Roll `capture.raw` into a fresh, self-contained segment every N of wall
    /// clock. `None` (the default) keeps the historical single-file session.
    ///
    /// A segment is a SESSION-SHAPED DIRECTORY — `<session_id>-segNNNN/` beside
    /// the session root, carrying its own `capture.raw`, `metadata.json` and
    /// `capture.csiq`. That shape is the whole point: `csid-sync` ships any
    /// directory whose sidecar reads `complete` and that has no `.synced`
    /// marker, and `csid-prune` reclaims raw bytes a grace window after that
    /// marker appears. Segments therefore upload *during* a run, retry from the
    /// on-disk queue when the node is offline, and get cleaned up — with no
    /// change to either script.
    ///
    /// WHY THIS EXISTS. Without it an N-hour capture is a single file that no
    /// consumer can read and no copy can leave the node until a clean close,
    /// because `capture.csiq` is only exported at teardown. A node lost at hour
    /// 5 of 6 costs the entire session. Segmenting bounds that loss to one
    /// segment and puts every sealed one in object storage while the run
    /// continues. It also bounds disk: `csid-prune` can reclaim shipped
    /// segments mid-run, which is what makes a 1 kHz / 80 MHz profile
    /// (~14 GB/h) survivable on a 58 GB card at all.
    ///
    /// The radio is NOT touched on rotation — same monitor VIF, same tune, same
    /// netlink registration. Only the output file rolls, so there is no
    /// retune gap and no capture hole at a segment boundary.
    #[serde(default, with = "humantime_serde::option")]
    pub segment_duration: Option<Duration>,

    /// Write `capture.raw` at all. Default `true`.
    ///
    /// ## What `false` is for
    ///
    /// csid's product is the RECORD STREAM. A session publishes every record to
    /// the live socket, and what happens next is the consumer's business:
    /// `csiscope` renders it, and a profile that is running an experiment stores
    /// it. Persisting is therefore a CHOICE a profile makes, not a property of
    /// capturing — and until 2026-08-18 there was no way to decline it.
    ///
    /// That gap is what filled the fleet's SD cards, and the culprit was not a
    /// measurement. The `console` profile exists purely so csiscope always has a
    /// feed to attach to: it declares no `duration`, so it runs for as long as
    /// the node is up, and it wrote a `capture.raw` the whole time. On monad02 a
    /// single console session started 2026-07-29 had reached **13.34 GB** by
    /// 2026-08-18, on a 58 GB card, and the fleet was carrying four more. The
    /// overnight measurement run then needed the space that a live-view utility
    /// had quietly eaten, and both died.
    ///
    /// With `persist = false` there is no durable thread, no `capture.raw`, no
    /// segments and no CSIQ export. The SIDECAR IS STILL WRITTEN: what ran, on
    /// which channel, from when to when, and how many records it produced remain
    /// a recorded fact, because "this node was watching ch44 all week" is worth
    /// knowing even when the samples were not kept. The directory holds only
    /// `metadata.json`, so `csid-sync` ships ~1 KB and `csid-prune` finds nothing
    /// to reclaim.
    ///
    /// ## The cost, stated plainly
    ///
    /// A record dropped by the live path is GONE — there is no durable copy
    /// behind it. That is correct for a liveness feed and wrong for a
    /// measurement, which is why this defaults to `true` and why a session that
    /// neither persists nor streams is rejected by [`ExperimentConfig::validate`]
    /// rather than run as an expensive no-op.
    #[serde(default = "default_persist")]
    pub persist: bool,

    /// Memory the queue to the disk writer may hold, in MiB.
    ///
    /// The queue fills only while the card does not accept writes. On 2026-12-22
    /// the kernel reported tasks blocked for at least 15 s on the fleet's cards.
    /// The default of 256 MiB holds about a minute of the heaviest profile this
    /// file documents (~14 GB/h) and is an eighth of a 2 GB node. When it is
    /// full, new records are dropped and counted in `summary.loss`.
    #[serde(default = "default_max_queue_mb")]
    pub max_queue_mb: u32,

    /// True when `duration` came from `csid run --duration` / `CSID_DURATION`
    /// rather than from the profile. Never read from or written to a profile:
    /// only the launcher knows it, and the sidecar records it as
    /// `duration_source`.
    #[serde(skip)]
    pub duration_overridden: bool,
}

fn default_persist() -> bool {
    true
}

fn default_max_queue_mb() -> u32 {
    256
}

fn default_mode() -> String {
    "passive".to_string()
}

impl Default for CaptureConfig {
    fn default() -> Self {
        CaptureConfig {
            mode: default_mode(),
            duration: None,
            segment_duration: None,
            persist: default_persist(),
            max_queue_mb: default_max_queue_mb(),
            duration_overridden: false,
        }
    }
}

/// Injector configuration (`capture.mode = "inject"`).
///
/// The injector transmits paced 802.11 data frames on the monitor interface —
/// the illumination source the receiving arm's analysis keys on. Defaults
/// mirror the proven illuminator arm: 25 Hz (85% delivered on contended office
/// 2.4 GHz, measured 2026-07-27), 200-byte frames, the `ef:be:ad:de:ad:de`
/// sentinel, 6 Mbps legacy OFDM (⇒ the 52-tone `legacy_ofdm` record class on
/// both bands — the band-contrast invariant).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InjectConfig {
    /// Frames per second. Absolute-deadline paced; missed slots are skipped,
    /// never bunched.
    #[serde(default = "default_inject_rate")]
    pub rate_hz: u32,
    /// 802.11 MPDU size in bytes (header + payload; radiotap not counted).
    #[serde(default = "default_inject_frame_bytes")]
    pub frame_bytes: usize,
    /// Source MAC — the analysis sentinel receivers filter on.
    #[serde(default = "default_inject_src_mac")]
    pub src_mac: String,
    /// Destination MAC. Broadcast (the default) is unACKed: loss is visible
    /// to analysis instead of being papered over by retries.
    #[serde(default = "default_inject_dst_mac")]
    pub dst_mac: String,
    /// Legacy OFDM bitrate in Mbps, requested via the radiotap RATE field.
    ///
    /// **Ignored when `monitor_tx_rate` is non-zero.** The radiotap RATE field
    /// is legacy-only, so `build_frame` omits it entirely once the driver rate
    /// is forced, rather than stating a second and possibly contradictory rate.
    /// The forced word carries the rate index in that case.
    #[serde(default = "default_inject_bitrate")]
    pub bitrate_mbps: u32,
    /// Driver-forced `rate_n_flags` for injected monitor-mode frames, written to
    /// the iax `monitor_tx_rate` debugfs knob before the session (0 = off).
    ///
    /// **Why this exists:** the radiotap RATE field is silently ignored for
    /// group-addressed (broadcast) injection on 2.4 GHz — mac80211 sends at the
    /// band's lowest *basic* rate, which is 1 Mbps **DSSS**. DSSS carries no OFDM
    /// preamble, so the receiver gets zero 52-tone CSI (measured 2026-08-10:
    /// monad01→monad02 band-24 arm, injector sent 45 005 frames, receiver logged
    /// ~33 records; tcpdump showed `1.0 Mb/s 11b`). On 5 GHz the lowest basic
    /// rate is already 6 Mbps OFDM, so injection works there by accident. Forcing
    /// the FW rate via `monitor_tx_rate` bypasses the multicast-rate fallback on
    /// both bands.
    ///
    /// Value is the AX210 new-format (v2) `rate_n_flags`. For 6 Mbps legacy OFDM:
    /// `RATE_MCS_LEGACY_OFDM_MSK (0x100) | rate_index 0`, plus an antenna bit —
    /// **verify the exact hex on hardware** by writing candidates to the debugfs
    /// knob and confirming `6.0 Mb/s` in `tcpdump -i <mon>` before trusting a run.
    /// Default 0 keeps behaviour unchanged until the value is pinned in fleet
    /// config.
    #[serde(default)]
    pub monitor_tx_rate: u32,
    /// Permit a `monitor_tx_rate` that [`validate_monitor_tx_rate`] refuses.
    ///
    /// **This exists so the refusal itself can be measured, and for nothing
    /// else.** The guard stops an arm from running green while illuminating
    /// nothing; it must not stop a bench from testing whether the refusal is
    /// real, which is how a wrong belief becomes permanent.
    ///
    /// The reason it is needed: `zhang2025_72c4` (IEEE Sensors Journal) reports
    /// injecting every CSI type including HE 160 MHz on this NIC, using this
    /// driver — `github.com/fflq/iax`, which is the tree we build. Our 2026-08-29
    /// bench found all three HE words refused on 5 GHz. One difference was
    /// known: that paper's tree reports LAR as unsupported and so does the
    /// fleet's default driver, but the paper's claim of 5 GHz AP mode never
    /// held for us on firmware 78. Since iax patch 0024 (2026-12-02) LAR can be
    /// turned back on (`lar_disable=0`), which makes a 5 GHz access point work;
    /// whether it changes the refusal of HE injection words is untested.
    /// Another difference is untested too: their monitor-mode work is on
    /// channel 4, i.e. 2.4 GHz, and we have never attempted an HE word below 5 GHz.
    ///
    /// Any profile setting this MUST be named `explore-*`, because a session is
    /// named after its profile and a deliberate probe of a known-refused
    /// configuration is not measurement data.
    #[serde(default)]
    pub allow_untransmittable_rate: bool,
    /// Write the frame's sequence number into the low three bytes of its source
    /// address, for a retention test. Off by default.
    ///
    /// The CSI record carries the source address of a frame and nothing else that
    /// identifies it. So this is the one way to say WHICH transmitted frame a
    /// record came from without pairing by time, and to count the frames that
    /// never became a record (`csid retention`). The firmware replaces the
    /// address of some ambient frames by a fill; it has kept the injector's
    /// locally administered address. The method is from VesperCSI
    /// (arXiv 2610.22581).
    ///
    /// **Every frame then appears to come from a new transmitter.** Anything
    /// that groups by source address sees thousands of them: the driver's
    /// address filter, the frame census, the burst metrics, csiscope and time
    /// transfer. Use it only in a dedicated test, never on an illuminator whose
    /// data anybody will analyse. `addr3` keeps the fixed address.
    #[serde(default)]
    pub seq_in_mac: bool,
}

fn default_inject_rate() -> u32 {
    25
}
fn default_inject_frame_bytes() -> usize {
    200
}
fn default_inject_src_mac() -> String {
    "ef:be:ad:de:ad:de".to_string()
}
fn default_inject_dst_mac() -> String {
    "ff:ff:ff:ff:ff:ff".to_string()
}
fn default_inject_bitrate() -> u32 {
    6
}

impl Default for InjectConfig {
    fn default() -> Self {
        InjectConfig {
            rate_hz: default_inject_rate(),
            frame_bytes: default_inject_frame_bytes(),
            src_mac: default_inject_src_mac(),
            dst_mac: default_inject_dst_mac(),
            bitrate_mbps: default_inject_bitrate(),
            monitor_tx_rate: 0,
            allow_untransmittable_rate: false,
            seq_in_mac: false,
        }
    }
}

/// Legal 802.11a/g OFDM bitrates (Mbps). DSSS/CCK rates are excluded on
/// purpose: they carry no OFDM preamble, so the receiver would get no CSI.
pub const OFDM_BITRATES_MBPS: [u32; 8] = [6, 9, 12, 18, 24, 36, 48, 54];

/// Reject the `inject.monitor_tx_rate` words this firmware will not transmit.
///
/// **Nothing between csid and the antenna checks this word.** In the iax
/// backport `iwl_dbgfs_monitor_tx_rate_write` is a `kstrtou32` and an
/// assignment, and `flq_iwl_mvm_set_monitor_tx_rate` copies the value straight
/// into `tx_cmd->rate_n_flags`. Neither tests modulation, width, MCS or
/// antenna. The refusal happens in firmware, which reports nothing back. This
/// function is therefore the only gate that exists anywhere on the path.
///
/// # What a refused word looks like
///
/// Benched 2026-08-29, monad01 -> monad02, five cells of 40 s. The knob
/// accepted every HE word, csid sent ~4,004 frames per cell with `errors = 0`,
/// and `tcpdump -e` on the neighbour printed **zero** frames. An HE arm reports
/// success, passes verify, runs green and illuminates nothing.
///
/// At 80 and 160 MHz it is worse than a dead injector. Holding the width fixed
/// and changing only the word, `frames_seen` fell from 10,890 to 155 and
/// timesync reported `rx_stamp_source: none`. The forced word disturbs the
/// **receive** path as well, and a deaf observer looks exactly like a quiet
/// channel.
///
/// `own_transmissions` read ~4,002 in every cell, including the silent ones, so
/// it cannot stand in for this check.
///
/// # Why HE and EHT are refused, and HT and VHT only warned
///
/// Two parties measured HE independently. This project refused `0x4400`,
/// `0x5400` and `0x5C00`. The backport author's own notes in `mvm/tx.c` mark
/// `0xc400`, `0xd400` and `0xdc00` — the same three PHYs, both antennas — with
/// `err`, and leave every HT and VHT word unmarked.
///
/// Nobody has shown HT or VHT to fail, so they warn rather than bail. `0xd300`
/// (VHT80) is the word worth benching: 75.6 MHz of occupied span against HE80's
/// 77.8 MHz, which is the delay resolution HE80 was wanted for.
pub fn validate_monitor_tx_rate(word: u32) -> Result<()> {
    // 0 leaves the knob untouched, and the radiotap RATE field carries the rate.
    if word == 0 {
        return Ok(());
    }

    // `decode_rnf` returns None only for 0, which is handled above.
    let Some(phy) = csiq::raw::decode_rnf(word) else {
        return Ok(());
    };

    match phy.modulation {
        csiq::Modulation::He | csiq::Modulation::Eht => {
            anyhow::bail!(
                "inject.monitor_tx_rate = 0x{:x} selects {:?}, which this firmware accepts and \
                 does not transmit. Measured 2026-08-29: errors = 0, zero frames on air at the \
                 neighbour, and at >= 80 MHz the node went deaf as well (frames_seen 10,890 -> \
                 155, timesync rx_stamp_source: none). The backport author marked the same three \
                 PHYs `err` in mvm/tx.c. Use 0x4100 (legacy OFDM, 20 MHz, antenna A), or bench \
                 0xd300 (VHT80) first — it carries the same occupied span.",
                word,
                phy.modulation
            );
        }
        csiq::Modulation::Cck => {
            anyhow::bail!(
                "inject.monitor_tx_rate = 0x{:x} selects CCK, which carries no OFDM preamble and \
                 so produces no CSI at the receiver. This is the same reason inject.bitrate_mbps \
                 is restricted to {:?}.",
                word,
                OFDM_BITRATES_MBPS
            );
        }
        csiq::Modulation::Unknown(t) => {
            anyhow::bail!(
                "inject.monitor_tx_rate = 0x{:x} carries modulation type {}, which this build \
                 cannot name. Refusing rather than forcing a word nothing here can reason about.",
                word,
                t
            );
        }
        csiq::Modulation::Ht | csiq::Modulation::Vht => {
            tracing::warn!(
                monitor_tx_rate = format!("0x{word:x}"),
                modulation = ?phy.modulation,
                "inject.monitor_tx_rate selects a PHY no bench has confirmed this firmware will \
                 transmit. Confirm with tcpdump on a neighbour before trusting the session — \
                 errors = 0 is not evidence a frame left the antenna."
            );
        }
        csiq::Modulation::LegacyOfdm => {}
    }

    if let Some(bw) = csiq::raw::decode_bw_antsel(word) {
        if bw.bandwidth != csiq::record::Bandwidth::W20 {
            tracing::warn!(
                monitor_tx_rate = format!("0x{word:x}"),
                bandwidth = ?bw.bandwidth,
                "inject.monitor_tx_rate names a width above 20 MHz. No injected frame wider than \
                 20 MHz has ever been confirmed on air from this fleet, and the 80/160 MHz cells \
                 of the 2026-08-29 bench were the ones that also broke the receive path."
            );
        }
        if bw.antenna_sel == 0 {
            tracing::warn!(
                monitor_tx_rate = format!("0x{word:x}"),
                "inject.monitor_tx_rate names no antenna (bits 15-14 are zero). Every word this \
                 fleet has transmitted, and every word the backport author recorded as working, \
                 names at least one."
            );
        }
    }

    Ok(())
}

/// Fleet-side BLE co-capture, run on the same node as the CSI capture so both
/// streams carry one clock (IP-106 R5 — the BLE-anchored recalibration arm).
///
/// The scan is **always passive**: a passive scanner never transmits, so it
/// neither identifies this node to the room nor injects energy into the channel
/// the CSI capture is measuring. There is deliberately no knob to make it
/// active.
///
/// Addresses are never stored. Each observation carries a per-session salted
/// digest (see [`crate::ble::DeviceHasher`]); the salt is generated at session
/// open, lives only in memory, and is discarded at close.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BleConfig {
    /// Receive HCI reports from the continuous scanner without issuing scan
    /// commands. Requires that scanner's adapter ownership lock to be held.
    #[serde(default)]
    pub external_scan: bool,
    /// Run the scanner alongside the CSI capture.
    #[serde(default)]
    pub enabled: bool,
    /// HCI adapter, e.g. `hci0`.
    #[serde(default = "default_ble_adapter")]
    pub adapter: String,
    /// Fail the whole session if the scanner cannot start. Default `false`:
    /// a dead BLE channel degrades honestly (recorded in the sidecar) rather
    /// than costing the CSI capture. Set `true` for calibration sessions where
    /// a capture without BLE is worthless.
    #[serde(default)]
    pub required: bool,
    /// LE scan interval in milliseconds (HCI range 2.5 – 10240 ms).
    #[serde(default = "default_ble_interval_ms")]
    pub scan_interval_ms: f64,
    /// LE scan window in milliseconds; `<= scan_interval_ms`. Equal values mean
    /// a continuously-listening scanner (one advertising channel at a time).
    #[serde(default = "default_ble_window_ms")]
    pub scan_window_ms: f64,
    /// Bytes of the SHA-256 digest kept as the device pseudonym (4–32).
    /// 8 bytes = 16 hex chars: collision-free at any plausible room population.
    #[serde(default = "default_ble_hash_bytes")]
    pub hash_bytes: usize,
    /// Restart the scanner after this many seconds without an observation.
    /// A BlueZ adapter can go quiet without erroring; this is the cure.
    #[serde(default = "default_ble_restart_after_s")]
    pub restart_after_s: f64,
    /// Delay between scanner restart attempts.
    #[serde(default = "default_ble_backoff_s")]
    pub backoff_s: f64,
    /// Observation gaps longer than this are counted in the sidecar, so a
    /// half-dead scanner is as visible as a fully dead one.
    #[serde(default = "default_ble_gap_alert_s")]
    pub gap_alert_s: f64,
    /// Flush the durable log every N observations (also flushed on a timer).
    #[serde(default = "default_ble_flush_every")]
    pub flush_every: usize,
    /// Namespace of the lab identity frame (`ble-rssi/2`): the canonical
    /// 128-bit UUID whose **first twelve bytes** mark an advertised service
    /// UUID as ours; the last four bytes of a matched frame carry the
    /// participant and session keys. Empty (the default) disables matching and
    /// the scanner behaves exactly as `ble-rssi/1` — no payload is inspected.
    /// A malformed value fails the scanner setup loudly, because matching that
    /// is silently off is indistinguishable from a room where nobody broadcast.
    #[serde(default)]
    pub lab_namespace_uuid: String,
}

fn default_ble_adapter() -> String {
    "hci0".to_string()
}
fn default_ble_interval_ms() -> f64 {
    100.0
}
fn default_ble_window_ms() -> f64 {
    100.0
}
fn default_ble_hash_bytes() -> usize {
    8
}
fn default_ble_restart_after_s() -> f64 {
    30.0
}
fn default_ble_backoff_s() -> f64 {
    5.0
}
fn default_ble_gap_alert_s() -> f64 {
    5.0
}
fn default_ble_flush_every() -> usize {
    256
}

impl Default for BleConfig {
    fn default() -> Self {
        BleConfig {
            external_scan: false,
            enabled: false,
            adapter: default_ble_adapter(),
            required: false,
            scan_interval_ms: default_ble_interval_ms(),
            scan_window_ms: default_ble_window_ms(),
            hash_bytes: default_ble_hash_bytes(),
            restart_after_s: default_ble_restart_after_s(),
            backoff_s: default_ble_backoff_s(),
            gap_alert_s: default_ble_gap_alert_s(),
            flush_every: default_ble_flush_every(),
            lab_namespace_uuid: String::new(),
        }
    }
}

impl BleConfig {
    /// The lab matcher this config asks for: `None` when matching is not
    /// configured, `Err` when the namespace is malformed.
    pub fn lab_matcher(&self) -> anyhow::Result<Option<crate::ble::LabMatcher>> {
        if self.lab_namespace_uuid.trim().is_empty() {
            return Ok(None);
        }
        crate::ble::LabMatcher::from_namespace(self.lab_namespace_uuid.trim()).map(Some)
    }
}

/// HCI LE scan interval/window bounds in milliseconds (0.625 ms units,
/// 0x0004–0x4000 per the Bluetooth Core spec).
pub const BLE_SCAN_MS_MIN: f64 = 2.5;
pub const BLE_SCAN_MS_MAX: f64 = 10_240.0;

impl BleConfig {
    /// Validate everything checkable without touching the adapter.
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if !is_hci_adapter(&self.adapter) {
            anyhow::bail!(
                "ble.adapter must be an HCI device name like \"hci0\" (got {:?})",
                self.adapter
            );
        }
        for (label, v) in [
            ("ble.scan_interval_ms", self.scan_interval_ms),
            ("ble.scan_window_ms", self.scan_window_ms),
        ] {
            if !(BLE_SCAN_MS_MIN..=BLE_SCAN_MS_MAX).contains(&v) {
                anyhow::bail!("{label} must be {BLE_SCAN_MS_MIN}..={BLE_SCAN_MS_MAX} ms (got {v})");
            }
        }
        if self.scan_window_ms > self.scan_interval_ms {
            anyhow::bail!(
                "ble.scan_window_ms ({}) must not exceed ble.scan_interval_ms ({})",
                self.scan_window_ms,
                self.scan_interval_ms
            );
        }
        if !(4..=32).contains(&self.hash_bytes) {
            anyhow::bail!("ble.hash_bytes must be 4..=32 (got {})", self.hash_bytes);
        }
        if self.restart_after_s <= 0.0 {
            anyhow::bail!("ble.restart_after_s must be > 0");
        }
        if self.backoff_s < 0.0 {
            anyhow::bail!("ble.backoff_s must be >= 0");
        }
        if self.gap_alert_s <= 0.0 {
            anyhow::bail!("ble.gap_alert_s must be > 0");
        }
        if self.flush_every == 0 {
            anyhow::bail!("ble.flush_every must be > 0");
        }
        Ok(())
    }

    /// The adapter's numeric index (`hci0` → 0).
    pub fn adapter_index(&self) -> Result<u16> {
        self.adapter
            .strip_prefix("hci")
            .and_then(|s| s.parse::<u16>().ok())
            .with_context(|| format!("ble.adapter {:?} is not hci<N>", self.adapter))
    }

    /// Scan interval/window in HCI 0.625 ms units.
    pub fn hci_units(&self) -> (u16, u16) {
        let to_units = |ms: f64| (ms / 0.625).round().clamp(0x0004 as f64, 0x4000 as f64) as u16;
        (
            to_units(self.scan_interval_ms),
            to_units(self.scan_window_ms),
        )
    }
}

fn is_hci_adapter(s: &str) -> bool {
    s.strip_prefix("hci")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Time transfer over the illumination stream (`time_transfer.parquet`).
///
/// Reads the transmit stamps both of this lab's transmitters already put in
/// their payloads — the injector's `b"CSID" ‖ seq ‖ tx_unix_ns` and the phone's
/// MNDP header — and records them beside this node's own receive stamp. See
/// [`crate::timesync`] for what that buys and what it cannot claim.
///
/// Off by default, exactly like `[ble]`: it opens a second `AF_PACKET` socket
/// and a second thread, and a capture profile should have to ask for that.
/// Enabled on the lab-session profiles.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimesyncConfig {
    /// Run the receiver alongside the CSI capture.
    #[serde(default)]
    pub enabled: bool,
    /// Fail the whole session if the receiver cannot start. Default `false`:
    /// the CSI capture is worth more than the time-transfer artefact. Set
    /// `true` on a session whose analysis pools nodes, where a capture without
    /// a measurable inter-node skew cannot be certified against G4b.
    #[serde(default)]
    pub required: bool,
    /// Flush the durable log every N rows (also flushed on a 2 s timer).
    #[serde(default = "default_timesync_flush_every")]
    pub flush_every: usize,
    /// How near in time a CSI record must be to a received frame, in
    /// microseconds, to be credited with that frame's `ftm`. The default is far
    /// below the 40 ms inter-frame spacing of a 25 Hz injector, so a pairing is
    /// unambiguous; an unpaired row keeps `ftm = null` rather than borrowing a
    /// neighbour's.
    #[serde(default = "default_timesync_ftm_tolerance_us")]
    pub ftm_tolerance_us: u64,
    /// Upper bound on the minimum one-way delay, microseconds — used only to
    /// widen the reported phone-offset interval, never to change the fit.
    /// Default 5000 µs, from this fleet's measured 10.6 ms management RTT with
    /// `wlan0` power-save off. See [`crate::timesync::affine`].
    #[serde(default = "default_timesync_one_way_floor_us")]
    pub one_way_floor_us: u64,
}

fn default_timesync_flush_every() -> usize {
    256
}
fn default_timesync_ftm_tolerance_us() -> u64 {
    2_000
}
fn default_timesync_one_way_floor_us() -> u64 {
    5_000
}

impl Default for TimesyncConfig {
    fn default() -> Self {
        TimesyncConfig {
            enabled: false,
            required: false,
            flush_every: default_timesync_flush_every(),
            ftm_tolerance_us: default_timesync_ftm_tolerance_us(),
            one_way_floor_us: default_timesync_one_way_floor_us(),
        }
    }
}

impl TimesyncConfig {
    pub fn ftm_tolerance_ns(&self) -> u64 {
        self.ftm_tolerance_us.saturating_mul(1_000)
    }

    pub fn one_way_floor_ns(&self) -> u64 {
        self.one_way_floor_us.saturating_mul(1_000)
    }

    /// Validate everything checkable without touching a socket.
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.flush_every == 0 {
            anyhow::bail!("timesync.flush_every must be > 0");
        }
        // Half the 40 ms inter-frame spacing of the slowest sane injector pace.
        if self.ftm_tolerance_us == 0 || self.ftm_tolerance_us > 20_000 {
            anyhow::bail!(
                "timesync.ftm_tolerance_us must be 1..=20000 (got {}) — a window wider than \
                 half the inter-frame spacing makes the ftm pairing ambiguous",
                self.ftm_tolerance_us
            );
        }
        if self.one_way_floor_us > 1_000_000 {
            anyhow::bail!(
                "timesync.one_way_floor_us must be <= 1000000 (got {}) — a one-second one-way \
                 delay floor would make the reported phone-offset interval meaningless",
                self.one_way_floor_us
            );
        }
        Ok(())
    }
}

/// Best-effort live streaming. Never blocks or slows the durable path.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StreamConfig {
    #[serde(default)]
    pub enabled: bool,
    /// `unix` (v1 default) — `udp` is the opt-in network transport.
    #[serde(default = "default_transport")]
    pub transport: String,
    /// Unix-domain datagram socket path for on-node consumers.
    #[serde(default = "default_socket")]
    pub unix_socket: PathBuf,
    /// `udp` transport only: destination `host:port` targets.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Bounded queue depth; overflow drops the newest record and increments
    /// the dropped counter rather than applying backpressure to capture.
    #[serde(default = "default_max_queue")]
    pub max_queue: usize,
}

fn default_transport() -> String {
    "unix".to_string()
}
fn default_socket() -> PathBuf {
    PathBuf::from("/run/csid/live.sock")
}
fn default_max_queue() -> usize {
    4096
}

impl Default for StreamConfig {
    fn default() -> Self {
        StreamConfig {
            enabled: false,
            transport: default_transport(),
            unix_socket: default_socket(),
            targets: Vec::new(),
            max_queue: default_max_queue(),
        }
    }
}

/// Live burst statistic (see [`crate::burst`]): the minute's quantiles of the injector-frame RSSI SD,
/// written to a node_exporter textfile. Runs on the live publisher thread; never touches capture.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BurstConfig {
    #[serde(default)]
    pub enabled: bool,
    /// node_exporter textfile-collector directory; the file is `csid_burst.prom`.
    #[serde(default = "default_burst_dir")]
    pub textfile_dir: PathBuf,
    /// Window length in seconds (the decoder's motion window is 2 s).
    #[serde(default = "default_burst_window_s")]
    pub window_s: f64,
    /// Injector frames a window needs before its SD counts (the decoder's `MOTION_MIN_PACKETS`).
    #[serde(default = "default_burst_min_frames")]
    pub min_frames: usize,
}

fn default_burst_dir() -> PathBuf {
    PathBuf::from("/var/lib/node_exporter/textfile_collector")
}
fn default_burst_window_s() -> f64 {
    2.0
}
fn default_burst_min_frames() -> usize {
    100
}

impl Default for BurstConfig {
    fn default() -> Self {
        BurstConfig {
            enabled: false,
            textfile_dir: default_burst_dir(),
            window_s: default_burst_window_s(),
            min_frames: default_burst_min_frames(),
        }
    }
}

/// Post-capture export behaviour.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExportConfig {
    /// Produce a `.csiq` alongside `capture.raw` when the session closes.
    #[serde(default)]
    pub on_close: bool,
    /// Keep the 272-byte driver header verbatim in every record (TLV `0x14`).
    ///
    /// Lossless provenance: a field this build cannot name is still in the blob
    /// at the offset the spec's Appendix A gives it, so a later reader recovers
    /// it with no re-capture. That is how per-frame bandwidth was recovered for
    /// the whole archive from `rate_n_flags` — except that one happened to be
    /// stored already, and the next one will not be.
    ///
    /// Costs 272 B per record before compression. The header is 203 constant
    /// bytes out of 272 on a real capture, which is the most compressible thing
    /// in the record, so the exported `.csiq.zst` absorbs most of it — see
    /// [`crate::export::CSIQ_NAME`].
    ///
    /// Default **on**: the whole point of Phase 6 is that the archive stops
    /// discarding 238 of 272 bytes it was already handed.
    #[serde(default = "default_true")]
    pub keep_vendor_hdr: bool,
    /// Record node and host state in the stream, once per this many seconds.
    ///
    /// `0` disables it. See [`crate::nodestate`] for why the file carries state
    /// the metrics store already has.
    #[serde(default = "default_node_state_seconds")]
    pub node_state_seconds: u64,
}

fn default_true() -> bool {
    true
}

fn default_node_state_seconds() -> u64 {
    60
}

/// Hand-written, NOT derived.
///
/// `derive(Default)` would give `keep_vendor_hdr = false` when the whole
/// `[export]` table is absent while serde's field default gives `true` when the
/// table exists without the key — one setting with two answers, decided by
/// whether an unrelated key happens to be present. Every default lives here and
/// the field attributes point at the same functions.
impl Default for ExportConfig {
    fn default() -> Self {
        ExportConfig {
            on_close: false,
            keep_vendor_hdr: default_true(),
            node_state_seconds: default_node_state_seconds(),
        }
    }
}

// -- loading + validation -----------------------------------------------------

impl GlobalConfig {
    /// Load the node-global config, falling back to defaults when absent.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            tracing::warn!(path = %path.display(), "global config not found; using defaults");
            return Ok(GlobalConfig::default());
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

impl ExperimentConfig {
    /// Load an experiment config from an explicit path.
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: ExperimentConfig =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if cfg.experiment.is_none() {
            cfg.experiment = path.file_stem().map(|s| s.to_string_lossy().to_string());
        }
        Ok(cfg)
    }

    /// Resolve `<name>` to `<experiment_dir>/<name>.toml`, or accept a path.
    pub fn resolve(name_or_path: &str, dir: &Path) -> Result<Self> {
        let direct = Path::new(name_or_path);
        if direct.is_file() {
            return Self::load(direct);
        }
        let candidate = dir.join(format!("{name_or_path}.toml"));
        if candidate.is_file() {
            return Self::load(&candidate);
        }
        anyhow::bail!(
            "experiment '{name_or_path}' not found (looked at {} and {})",
            direct.display(),
            candidate.display()
        )
    }

    /// The experiment slug used in session ids.
    pub fn slug(&self) -> &str {
        self.experiment.as_deref().unwrap_or("session")
    }

    /// `sta` and `ap`: the capture runs on a link, not on a monitor interface.
    pub fn is_associated(&self) -> bool {
        matches!(self.capture.mode.as_str(), "sta" | "ap")
    }

    /// The interface whose link an associated capture observes.
    pub fn link_interface(&self) -> &str {
        if self.capture.mode == "ap" {
            &self.ap.interface
        } else {
            &self.radio.interface
        }
    }

    /// Validate everything checkable without touching hardware.
    pub fn validate(&self) -> Result<()> {
        // In STA mode the link owns the channel and the width, so the radio
        // block's channel is not read and must not be validated as a tune.
        if self.is_associated() {
            let mode = self.capture.mode.as_str();
            if self.radio.interface.is_empty() {
                anyhow::bail!("radio.interface must be set");
            }
            if !self.sta.bssid.is_empty() && !is_mac(&self.sta.bssid) {
                anyhow::bail!("sta.bssid {:?} is not a MAC address", self.sta.bssid);
            }
            // Every sibling that reads raw 802.11 frames needs the monitor
            // interface, which an associated capture does not create.
            if self.timesync.enabled {
                anyhow::bail!("timesync.enabled is not available with capture.mode = \"{mode}\" (no monitor interface)");
            }
            if self.census.enabled {
                anyhow::bail!("census.enabled is not available with capture.mode = \"{mode}\" (no monitor interface)");
            }
            // A managed link is commanded, so its channel must be a real tune.
            let managed = (mode == "sta" && self.sta.manage) || (mode == "ap" && self.ap.manage);
            if managed {
                caps::validate_radio(&self.radio)?;
            }
            if mode == "sta" && self.sta.manage {
                if self.sta.ssid.is_empty() {
                    anyhow::bail!("sta.manage = true needs sta.ssid");
                }
                validate_passphrase("sta.passphrase", &self.sta.passphrase)?;
            }
            if mode == "ap" {
                self.ap.validate(&self.radio.interface)?;
                if !self.ap.dhcp_range.is_empty() {
                    validate_dhcp_range(&self.ap.dhcp_range, &self.link.address)?;
                }
            } else if !self.ap.dhcp_range.is_empty() {
                anyhow::bail!("ap.dhcp_range needs capture.mode = \"ap\"");
            }
            self.link.validate()?;
            self.sensing.validate(&self.link)?;
            // An unsegmented session labels its one raw file at close and holds
            // that file's peer records and ledger window in memory: about 40 B a
            // record, 100 records a second. Bounded at an hour (~15 MB); a longer
            // or open-ended sensing session must rotate, so each segment is
            // labelled as it seals and a 2 GB node never meets a 48-hour join at
            // teardown (the 2026-08-17 OOM class).
            if self.sensing.enabled && self.capture.segment_duration.is_none() {
                let bound = Duration::from_secs(3600);
                match self.capture.duration {
                    Some(d) if d <= bound => {}
                    _ => anyhow::bail!(
                        "[sensing] on a session longer than 1h (or with no capture.duration) needs \
                         capture.segment_duration: labels are joined per raw file, and one file \
                         that long is joined in memory at teardown"
                    ),
                }
            }
        } else {
            caps::validate_radio(&self.radio)?;
            if self.sensing.enabled {
                anyhow::bail!(
                    "[sensing] runs over a link: it needs capture.mode = \"sta\" or \"ap\" (got {:?})",
                    self.capture.mode
                );
            }
            if self.link.traffic_hz > 0 || !self.link.address.is_empty() {
                anyhow::bail!(
                    "[link] is only read with capture.mode = \"sta\" or \"ap\" (got {:?})",
                    self.capture.mode
                );
            }
        }
        frame_type_mask(&self.radio.frame_types)?;
        rate_filter(&self.radio.phy_filter, self.radio.width_filter)?;
        self.census.validate()?;
        self.survey
            .validate(&self.radio.interface, &self.radio.monitor)?;

        // Segment rotation. A too-short segment turns a capture into a sealing
        // treadmill (every rotation costs an fsync plus a CSIQ export of the
        // segment just closed); a segment longer than the session never fires
        // and is almost certainly a units mistake — both are cheap to catch
        // here and expensive to discover at hour six of an unattended run.
        // A session that neither keeps its records nor publishes them tunes a
        // radio, burns a core and produces nothing. Cheap to catch here; on the
        // node it looks exactly like a working capture.
        if !self.capture.persist && !self.stream.enabled {
            anyhow::bail!(
                "capture.persist = false with stream.enabled = false: this session would \
                 discard every record it captured. Enable the stream (so a consumer such as \
                 csiscope receives them) or set capture.persist = true."
            );
        }
        if self.capture.max_queue_mb == 0 {
            anyhow::bail!("capture.max_queue_mb must be > 0");
        }
        // Rotation is a property of the file being written, so it means nothing
        // without one. Silently ignoring it would leave a profile that reads as
        // if it were bounding disk while it wrote nothing at all.
        if !self.capture.persist && self.capture.segment_duration.is_some() {
            anyhow::bail!(
                "capture.segment_duration is set with capture.persist = false: there is no \
                 capture.raw to roll. Drop one of the two."
            );
        }
        if !self.capture.persist && self.export.on_close {
            anyhow::bail!(
                "export.on_close = true with capture.persist = false: a CSIQ export reads \
                 capture.raw, which this session does not write. Set export.on_close = false."
            );
        }

        if let Some(seg) = self.capture.segment_duration {
            if seg < Duration::from_secs(60) {
                anyhow::bail!(
                    "capture.segment_duration must be >= 60s (got {}); \
                     shorter segments spend more time sealing than capturing",
                    humantime_serde::re::humantime::format_duration(seg)
                );
            }
            if let Some(total) = self.capture.duration {
                if seg >= total {
                    anyhow::bail!(
                        "capture.segment_duration ({}) must be shorter than capture.duration ({}) \
                         — as written the session would produce exactly one segment, so drop \
                         segment_duration or shorten it",
                        humantime_serde::re::humantime::format_duration(seg),
                        humantime_serde::re::humantime::format_duration(total)
                    );
                }
            }
        }

        match self.capture.mode.as_str() {
            "passive" | "sta" | "ap" => {}
            "inject" => {
                let inj = &self.inject;
                if inj.rate_hz == 0 || inj.rate_hz > 1000 {
                    anyhow::bail!("inject.rate_hz must be 1..=1000 (got {})", inj.rate_hz);
                }
                if inj.frame_bytes < 64 || inj.frame_bytes > 1500 {
                    anyhow::bail!(
                        "inject.frame_bytes must be 64..=1500 (got {})",
                        inj.frame_bytes
                    );
                }
                if !is_mac(&inj.src_mac) {
                    anyhow::bail!("inject.src_mac {:?} is not a MAC address", inj.src_mac);
                }
                // A locally administered unicast prefix: a real vendor's
                // address space must not be sprayed with counted-up addresses,
                // and the default sentinel is a GROUP address, which is not a
                // legal source at all.
                if inj.seq_in_mac && crate::inject::parse_mac(&inj.src_mac)[0] & 0x03 != 0x02 {
                    anyhow::bail!(
                        "inject.seq_in_mac needs a locally administered unicast inject.src_mac, \
                         such as \"02:4d:4e:00:00:00\" (got {:?})",
                        inj.src_mac
                    );
                }
                if !is_mac(&inj.dst_mac) {
                    anyhow::bail!("inject.dst_mac {:?} is not a MAC address", inj.dst_mac);
                }
                if !OFDM_BITRATES_MBPS.contains(&inj.bitrate_mbps) {
                    anyhow::bail!(
                        "inject.bitrate_mbps must be an OFDM rate {:?} (got {}) — \
                         CCK rates carry no CSI",
                        OFDM_BITRATES_MBPS,
                        inj.bitrate_mbps
                    );
                }
                match validate_monitor_tx_rate(inj.monitor_tx_rate) {
                    Ok(()) => {}
                    Err(e) if inj.allow_untransmittable_rate => {
                        tracing::warn!(
                            refusal = %e,
                            "inject.allow_untransmittable_rate is set — proceeding with a rate \
                             word this build believes the firmware will not transmit. Verify on \
                             air at a NEIGHBOUR (tcpdump, or its rows_csid); errors = 0 and \
                             own_transmissions are not evidence."
                        );
                    }
                    Err(e) => return Err(e),
                }
            }
            other => {
                anyhow::bail!("capture.mode must be \"passive\" or \"inject\" (got {other:?})")
            }
        }

        if self.stream.enabled {
            match self.stream.transport.as_str() {
                "unix" => {}
                "udp" => {
                    if self.stream.targets.is_empty() {
                        anyhow::bail!("stream.transport = \"udp\" requires at least one target");
                    }
                }
                other => {
                    anyhow::bail!("stream.transport must be \"unix\" or \"udp\" (got {other:?})")
                }
            }
            if self.stream.max_queue == 0 {
                anyhow::bail!("stream.max_queue must be > 0");
            }
        }

        self.ble.validate()?;
        self.timesync.validate()?;

        for mac in &self.radio.mac_filter {
            if !is_mac(mac) {
                anyhow::bail!("radio.mac_filter entry {mac:?} is not a MAC address");
            }
        }
        Ok(())
    }
}

fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
tag = "smoke"

[radio]
interface = "wlp1s0"
monitor = "wlp1s0mon0"
channel = 36
width = "80MHz"
interval_us = 0
mac_filter = ["aa:bb:cc:dd:ee:ff"]

[capture]
mode = "passive"
duration = "30m"

[stream]
enabled = true
transport = "unix"
unix_socket = "/run/csid/live.sock"
max_queue = 4096

[export]
on_close = true
"#;

    #[test]
    fn parses_and_validates_sample() {
        let cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.radio.channel, 36);
        assert_eq!(cfg.capture.duration, Some(Duration::from_secs(1800)));
        assert!(cfg.stream.enabled);
        assert!(cfg.export.on_close);
    }

    #[test]
    fn rejects_160mhz_on_24ghz() {
        let bad = SAMPLE
            .replace("channel = 36", "channel = 6")
            .replace("\"80MHz\"", "\"160MHz\"");
        let cfg: ExperimentConfig = toml::from_str(&bad).unwrap();
        assert!(cfg.validate().is_err());
    }

    /// A segmented profile is legal on its own terms, and 80 MHz has nothing to
    /// do with it — the pair `segment_duration >= duration` is what validate()
    /// rejects. This is the shape `csid bench` used to build by shortening
    /// `duration` while leaving the profile's segment length alone, which made
    /// every segmenting profile look like it had an invalid radio config.
    #[test]
    fn rejects_segment_longer_than_session() {
        let segmented = SAMPLE.replace(
            "duration = \"30m\"",
            "duration = \"30m\"\nsegment_duration = \"5m\"",
        );
        let cfg: ExperimentConfig = toml::from_str(&segmented).unwrap();
        cfg.validate()
            .expect("5m segments inside a 30m session are fine");

        // Shorten the session below the segment — what bench did.
        let bench_shaped =
            segmented.replace("duration = \"30m\"\nsegment", "duration = \"30s\"\nsegment");
        let cfg: ExperimentConfig = toml::from_str(&bench_shaped).unwrap();
        assert!(
            cfg.validate().is_err(),
            "a 5m segment inside a 30s session must be rejected"
        );

        // Dropping segmentation — what bench now does — makes it valid again,
        // proving the radio config (ch36 @ 80MHz) was never the problem.
        let mut cfg: ExperimentConfig = toml::from_str(&bench_shaped).unwrap();
        cfg.capture.segment_duration = None;
        cfg.validate()
            .expect("ch36 @ 80MHz is valid; only the segment/duration pair was wrong");
    }

    #[test]
    fn rejects_bad_mac() {
        let bad = SAMPLE.replace("aa:bb:cc:dd:ee:ff", "not-a-mac");
        let cfg: ExperimentConfig = toml::from_str(&bad).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_unknown_key() {
        let bad = format!("{SAMPLE}\n[bogus]\nx = 1\n");
        assert!(toml::from_str::<ExperimentConfig>(&bad).is_err());
    }

    /// `GlobalConfig` is `deny_unknown_fields`, so an operator who keeps ONE
    /// `config.toml` synced to both the bench laptop and the capture nodes
    /// would have every node refuse to start if `[fleet]` were not declared
    /// here. It is, and this test is why it stays.
    #[test]
    fn a_node_config_carrying_the_cockpits_fleet_section_still_parses() {
        let text = r#"
[node]
spool = "/var/lib/csid"

[fleet]
nodes = ["monad01", "monad02"]
user = "monad"
clock_budget_ms = 250

[fleet.addresses]
monad04 = "monad.local"
"#;
        let g: GlobalConfig = toml::from_str(text).unwrap();
        assert_eq!(g.node.spool, PathBuf::from("/var/lib/csid"));
        assert_eq!(g.fleet.nodes.len(), 2);
        assert_eq!(g.fleet.clock_budget_ms, 250);
        assert_eq!(
            g.fleet.addresses.get("monad04").map(String::as_str),
            Some("monad.local")
        );

        // And a node config with no [fleet] at all is unchanged.
        let bare: GlobalConfig = toml::from_str("[node]\nspool = \"/var/lib/csid\"\n").unwrap();
        assert!(bare.fleet.nodes.is_empty());
        assert_eq!(bare.fleet.user, "monad");
    }

    /// The shipped example must parse — it is installed verbatim to
    /// `/etc/csid/config.toml` by the deployment guide.
    #[test]
    fn the_shipped_example_config_parses() {
        let text = include_str!("../../../config/config.toml");
        let g: GlobalConfig = toml::from_str(text).expect("config/config.toml must parse");
        assert_eq!(g.driver.vendor_oui, 0x001735);
    }

    #[test]
    fn inject_mode_validates_with_defaults() {
        let toml_src = SAMPLE.replace("mode = \"passive\"", "mode = \"inject\"");
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.inject.rate_hz, 25);
        assert_eq!(cfg.inject.src_mac, "ef:be:ad:de:ad:de");
    }

    #[test]
    fn inject_rejects_cck_bitrate() {
        let toml_src = format!(
            "{}\n[inject]\nbitrate_mbps = 11\n",
            SAMPLE.replace("mode = \"passive\"", "mode = \"inject\"")
        );
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("no CSI"), "unexpected error: {err}");
    }

    #[test]
    fn inject_rejects_zero_rate() {
        let toml_src = format!(
            "{}\n[inject]\nrate_hz = 0\n",
            SAMPLE.replace("mode = \"passive\"", "mode = \"inject\"")
        );
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn ble_defaults_are_off_and_valid() {
        let cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        assert!(!cfg.ble.enabled);
        assert_eq!(cfg.ble.adapter, "hci0");
        cfg.validate().unwrap();
    }

    #[test]
    fn ble_enabled_validates_and_converts_hci_units() {
        let toml_src = format!("{SAMPLE}\n[ble]\nenabled = true\nadapter = \"hci1\"\n");
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.ble.adapter_index().unwrap(), 1);
        // 100 ms / 0.625 ms = 160 units.
        assert_eq!(cfg.ble.hci_units(), (160, 160));
    }

    #[test]
    fn ble_rejects_window_wider_than_interval() {
        let toml_src = format!(
            "{SAMPLE}\n[ble]\nenabled = true\nscan_interval_ms = 50\nscan_window_ms = 100\n"
        );
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("scan_window_ms"), "unexpected error: {err}");
    }

    #[test]
    fn ble_rejects_bad_adapter_name() {
        let toml_src = format!("{SAMPLE}\n[ble]\nenabled = true\nadapter = \"bluetooth0\"\n");
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn disabled_ble_section_is_never_validated() {
        // Operators flip `enabled` back and forth; nonsense in a disabled
        // section must not fail the config (same rule as [inject]).
        let toml_src = format!("{SAMPLE}\n[ble]\nenabled = false\nhash_bytes = 999\n");
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        cfg.validate().unwrap();
    }

    #[test]
    fn timesync_defaults_are_off_and_valid() {
        let cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        assert!(!cfg.timesync.enabled);
        assert_eq!(cfg.timesync.ftm_tolerance_ns(), 2_000_000);
        assert_eq!(cfg.timesync.one_way_floor_ns(), 5_000_000);
        cfg.validate().unwrap();
    }

    /// A pairing window wider than half the inter-frame spacing would let one
    /// CSI record be credited to two different frames.
    #[test]
    fn timesync_rejects_an_ambiguous_ftm_window() {
        let src = format!("{SAMPLE}\n[timesync]\nenabled = true\nftm_tolerance_us = 50000\n");
        let cfg: ExperimentConfig = toml::from_str(&src).unwrap();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "{err}");
    }

    #[test]
    fn a_disabled_timesync_section_is_never_validated() {
        // Same rule as [inject] and [ble]: operators flip `enabled` back and
        // forth without pruning the section.
        let src = format!("{SAMPLE}\n[timesync]\nenabled = false\nftm_tolerance_us = 0\n");
        let cfg: ExperimentConfig = toml::from_str(&src).unwrap();
        cfg.validate().unwrap();
    }

    #[test]
    fn passive_mode_ignores_inject_section() {
        // An [inject] section with nonsense must not fail a passive config —
        // operators flip `mode` back and forth without pruning sections.
        let toml_src = format!("{SAMPLE}\n[inject]\nrate_hz = 0\n");
        let cfg: ExperimentConfig = toml::from_str(&toml_src).unwrap();
        cfg.validate().unwrap();
    }

    /// Segmentation is opt-in; every existing experiment file predates the
    /// field and must keep validating and behaving exactly as before.
    #[test]
    fn segmentation_is_absent_by_default() {
        let cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        assert!(cfg.capture.segment_duration.is_none());
        cfg.validate().unwrap();
    }

    /// `SAMPLE` already carries a `[capture]` table, so these build on the
    /// parsed struct rather than appending TOML (which would be a duplicate
    /// key, not a second section).
    fn sample_with_segments(duration: Option<&str>, segment: Option<&str>) -> ExperimentConfig {
        let parse = |s: &str| humantime_serde::re::humantime::parse_duration(s).unwrap();
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.duration = duration.map(parse);
        cfg.capture.segment_duration = segment.map(parse);
        cfg
    }

    /// Persisting must stay the default. A profile that says nothing about
    /// storage keeps its data — the opposite default would turn every existing
    /// experiment profile into a stream-only session on upgrade.
    /// The default sentinel is a group address, so the test mode must ask for
    /// another one rather than count upwards from it.
    #[test]
    fn a_numbered_source_address_must_be_local_and_unicast() {
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.mode = "inject".to_string();
        cfg.inject.seq_in_mac = true;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("locally administered"), "{err}");
        cfg.inject.src_mac = "02:4d:4e:00:00:00".to_string();
        cfg.validate().unwrap();
    }

    #[test]
    fn persist_defaults_to_true() {
        let cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        assert!(cfg.capture.persist);
        assert!(CaptureConfig::default().persist);
    }

    /// The live-view case this exists for: stream on, storage off.
    #[test]
    fn a_stream_only_session_is_valid() {
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.persist = false;
        cfg.capture.segment_duration = None;
        cfg.stream.enabled = true;
        cfg.export.on_close = false;
        cfg.validate().unwrap();
    }

    /// Neither kept nor published is a radio tuned for nothing, and on the node
    /// it looks exactly like a working capture.
    #[test]
    fn a_session_that_neither_persists_nor_streams_is_rejected() {
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.persist = false;
        cfg.capture.segment_duration = None;
        cfg.stream.enabled = false;
        cfg.export.on_close = false;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("discard every record"), "{err}");
    }

    /// Rotation and export both read a file this session does not write. Failing
    /// loudly beats ignoring them, which would leave a profile that reads as if
    /// it were bounding disk while writing nothing at all.
    #[test]
    fn stream_only_rejects_the_knobs_that_need_a_file() {
        let base = || {
            let mut c: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
            c.capture.persist = false;
            c.capture.segment_duration = None;
            c.stream.enabled = true;
            c.export.on_close = false;
            c
        };

        let mut with_segments = base();
        with_segments.capture.segment_duration = Some(Duration::from_secs(1800));
        let err = with_segments.validate().unwrap_err().to_string();
        assert!(
            err.contains("no \ncapture.raw to roll") || err.contains("capture.raw to roll"),
            "{err}"
        );

        let mut with_export = base();
        with_export.export.on_close = true;
        let err = with_export.validate().unwrap_err().to_string();
        assert!(err.contains("CSIQ export"), "{err}");
    }

    #[test]
    fn a_segment_shorter_than_a_minute_is_rejected() {
        // Below this the run spends more time sealing (fsync + CSIQ export of
        // the segment just closed) than capturing.
        let err = sample_with_segments(Some("1h"), Some("5s"))
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("60s"), "{err}");
    }

    /// A segment at least as long as the session yields exactly one segment —
    /// invariably a units slip (`30m` vs `30s`), and one that would otherwise
    /// only reveal itself as "why did nothing upload?" hours into a run.
    #[test]
    fn a_segment_no_shorter_than_the_session_is_rejected() {
        let err = sample_with_segments(Some("30m"), Some("30m"))
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("shorter than"), "{err}");
    }

    #[test]
    fn a_sane_segment_validates() {
        let cfg = sample_with_segments(Some("12h"), Some("30m"));
        cfg.validate().unwrap();
        assert_eq!(
            cfg.capture.segment_duration,
            Some(Duration::from_secs(1800))
        );
    }

    /// An open-ended session (the console feed, a drift run stopped by hand)
    /// is exactly where rotation matters most, so it must not need a duration.
    #[test]
    fn segmentation_works_without_a_session_duration() {
        sample_with_segments(None, Some("30m")).validate().unwrap();
    }

    /// The field must survive a TOML round trip — an operator writes it by
    /// hand in `/etc/csid/experiments/<exp>.toml` and Ansible renders it there.
    #[test]
    fn segment_duration_round_trips_through_toml() {
        let cfg = sample_with_segments(Some("12h"), Some("30m"));
        let rendered = toml::to_string(&cfg).unwrap();
        assert!(rendered.contains("segment_duration"), "{rendered}");
        let back: ExperimentConfig = toml::from_str(&rendered).unwrap();
        assert_eq!(
            back.capture.segment_duration,
            Some(Duration::from_secs(1800))
        );
    }

    // ── inject.monitor_tx_rate ────────────────────────────────────────────
    //
    // The words below are the ones actually written to hardware. `0x4100` is
    // what all 47 fleet arms carry; the HE trio is what the 2026-08-29 bench
    // refused; `0xd300` is the VHT80 candidate the backport author left
    // unmarked. Naming real words keeps the test honest about what it pins.

    /// The word the whole fleet runs on must keep validating, or every arm
    /// stops at config load.
    #[test]
    fn the_fleet_word_is_accepted() {
        validate_monitor_tx_rate(0x4100).unwrap();
    }

    /// 0 is "knob off", not a rate. It must not be decoded as CCK (type 0).
    #[test]
    fn zero_means_the_knob_is_off_and_is_not_read_as_cck() {
        validate_monitor_tx_rate(0).unwrap();
    }

    /// All three words the bench sent with `errors = 0` and nothing on air.
    #[test]
    fn every_benched_he_word_is_refused() {
        for word in [0x4400_u32, 0x5400, 0x5C00] {
            let err = validate_monitor_tx_rate(word).unwrap_err().to_string();
            assert!(err.contains("does not transmit"), "0x{word:x}: {err}");
            assert!(err.contains("He"), "0x{word:x}: {err}");
        }
    }

    /// The backport author's own `err`-marked words carry both antennas, so
    /// the refusal must key on the modulation type and not on the antenna bits.
    #[test]
    fn the_backport_authors_err_words_are_refused_too() {
        for word in [0xc400_u32, 0xd400, 0xdc00] {
            validate_monitor_tx_rate(word).unwrap_err();
        }
    }

    /// EHT is refused on the same grounds, ahead of hardware that could send it.
    #[test]
    fn eht_is_refused() {
        // modulation type 5, 20 MHz, antenna A.
        validate_monitor_tx_rate(0x4500).unwrap_err();
    }

    /// CCK carries no OFDM preamble, so it yields no CSI — the same rule
    /// `inject.bitrate_mbps` already enforces.
    #[test]
    fn cck_is_refused_for_the_same_reason_as_a_cck_bitrate() {
        let err = validate_monitor_tx_rate(0x4000).unwrap_err().to_string();
        assert!(err.contains("no OFDM preamble"), "{err}");
    }

    /// A modulation type this build cannot name is refused rather than sent.
    #[test]
    fn an_unnameable_modulation_type_is_refused() {
        // type 6 — reserved, decoded as Unknown(6).
        let err = validate_monitor_tx_rate(0x4600).unwrap_err().to_string();
        assert!(err.contains("cannot name"), "{err}");
    }

    /// HT and VHT warn and pass. Nobody has measured them failing, and VHT80
    /// is the word worth benching — refusing it would need a deploy to undo.
    #[test]
    fn ht_and_vht_words_are_allowed() {
        for word in [0xc200_u32, 0xca00, 0xc300, 0xcb00, 0xd300, 0xdb00] {
            validate_monitor_tx_rate(word)
                .unwrap_or_else(|e| panic!("0x{word:x} should warn, not bail: {e}"));
        }
    }

    /// The whole point is that the check runs at config load, before the radio
    /// is touched — not somewhere the operator has to remember to look.
    #[test]
    fn an_he_word_fails_the_experiment_config_validation() {
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.mode = "inject".to_string();
        cfg.inject.monitor_tx_rate = 0x5400;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("monitor_tx_rate"), "{err}");
    }

    /// The escape hatch must let a deliberate bench through — otherwise the
    /// guard freezes a belief instead of protecting a measurement.
    #[test]
    fn an_explicit_opt_in_lets_a_refused_word_through() {
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.mode = "inject".to_string();
        cfg.inject.monitor_tx_rate = 0xc400; // HE20, both antennas
        cfg.inject.allow_untransmittable_rate = true;
        cfg.validate().unwrap();
    }

    /// Without the opt-in the same word is still refused. The hatch must be
    /// opt-in, never a default, or the guard is decorative.
    #[test]
    fn the_opt_in_defaults_off() {
        assert!(!InjectConfig::default().allow_untransmittable_rate);
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.mode = "inject".to_string();
        cfg.inject.monitor_tx_rate = 0xc400;
        cfg.validate().unwrap_err();
    }

    /// A passive session never injects, so its knob is never written and must
    /// not be able to block a capture.
    #[test]
    fn a_passive_session_ignores_the_inject_knob() {
        let mut cfg: ExperimentConfig = toml::from_str(SAMPLE).unwrap();
        cfg.capture.mode = "passive".to_string();
        cfg.inject.monitor_tx_rate = 0x5400;
        cfg.validate().unwrap();
    }
}

/// csid 0.5.0: the CSI collector filters and the associated-capture blocks.
#[cfg(test)]
mod link_tests {
    use super::*;

    /// The profile csid 0.5.0 ran as the access point on monad02, 2026-12-02.
    const AP80: &str = r#"
experiment = "aptest-ap80"
[radio]
interface = "wlp1s0"
channel   = 149
width     = "80MHz"
[capture]
mode = "ap"
[ap]
manage     = true
interface  = "ap0"
ssid       = "monad-ap-test"
passphrase = "monad-ap-test-5ghz-20261202"
regulatory = "country"
country    = "SK"
[link]
address      = "192.168.77.1/24"
peer         = "192.168.77.2"
traffic_hz   = 100
tx_power_dbm = 13
"#;

    #[test]
    fn the_tested_access_point_profile_is_valid() {
        let cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.validate().unwrap();
        assert!(cfg.is_associated());
        assert_eq!(cfg.link_interface(), "ap0");
        assert_eq!(cfg.ap.phy, "he", "HE is the default offer");
    }

    #[test]
    fn the_access_point_may_not_share_the_station_interface() {
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.ap.interface = "wlp1s0".into();
        let e = cfg.validate().unwrap_err().to_string();
        assert!(e.contains("must differ"), "{e}");
    }

    #[test]
    fn a_managed_access_point_needs_name_and_passphrase() {
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.ap.passphrase = "short".into();
        assert!(cfg.validate().is_err());
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.ap.ssid = String::new();
        assert!(cfg.validate().is_err());
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.ap.country = "sk".into();
        assert!(cfg.validate().is_err(), "a country is two capitals");
    }

    /// The pool lies in the access point's subnet, the access point outside it.
    #[test]
    fn a_dhcp_range_is_checked_against_the_link_address() {
        let ok = |r: &str| {
            let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
            cfg.ap.dhcp_range = r.into();
            cfg.validate()
        };
        ok("192.168.77.100,192.168.77.200,255.255.255.0,10m").unwrap();
        ok("192.168.77.100,192.168.77.200").unwrap();
        ok("192.168.77.100,192.168.77.200,255.255.255.0,infinite").unwrap();
        for (bad, why) in [
            ("192.168.78.100,192.168.78.200", "inside"),
            ("192.168.77.1,192.168.77.200", "own address"),
            ("192.168.77.200,192.168.77.100", "below start"),
            ("192.168.77.100,192.168.77.200,255.255.0.0", "disagrees"),
            ("192.168.77.100,192.168.77.200,255.255.255.0,10x", "lease"),
            ("192.168.77.100", "start,end"),
            ("192.168.77.100,192.168.77.200 --port=53", "only digits"),
        ] {
            let e = ok(bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.ap.dhcp_range = "192.168.77.100,192.168.77.200".into();
        cfg.link.address = String::new();
        cfg.link.traffic_hz = 0;
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("link.address"));
    }

    /// A passphrase never reaches the sidecar, which serialises the config.
    #[test]
    fn passphrases_are_not_serialised() {
        let cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("monad-ap-test-5ghz"), "{text}");
    }

    #[test]
    fn link_traffic_needs_a_peer_and_an_address() {
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.link.peer = String::new();
        assert!(cfg.validate().is_err());
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.link.address = String::new();
        let e = cfg.validate().unwrap_err().to_string();
        assert!(e.contains("management radio"), "{e}");
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.link.address = "192.168.77.1".into();
        assert!(cfg.validate().is_err(), "an address without a prefix");
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.link.tx_power_dbm = Some(31);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn a_fixed_link_rate_is_a_hex_word_and_zero_is_refused() {
        let text = format!("{AP80}fixed_rate = 0x15400\n");
        let cfg: ExperimentConfig = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.link.fixed_rate, Some(0x15400));
        let cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        assert_eq!(cfg.link.fixed_rate, None, "absent = rate scaling");
        let text = format!("{AP80}fixed_rate = 0\n");
        let cfg: ExperimentConfig = toml::from_str(&text).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn a_link_block_on_a_monitor_capture_is_refused() {
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.capture.mode = "passive".into();
        cfg.radio.width = caps::WidthCfg::Ht20;
        let e = cfg.validate().unwrap_err().to_string();
        assert!(e.contains("[link]"), "{e}");
    }

    #[test]
    fn a_managed_station_needs_ssid_and_passphrase() {
        let mut cfg: ExperimentConfig = toml::from_str(AP80).unwrap();
        cfg.capture.mode = "sta".into();
        cfg.sta.manage = true;
        assert!(cfg.validate().is_err());
        cfg.sta.ssid = "monad-ap-test".into();
        cfg.sta.passphrase = "monad-ap-test-5ghz-20261202".into();
        cfg.validate().unwrap();
        assert_eq!(cfg.link_interface(), "wlp1s0");
        assert!(!cfg.sta.power_save, "power save is off unless asked");
    }

    /// Bit = (subtype << 2) | type, the frame-control layout.
    #[test]
    fn frame_type_bits_follow_the_frame_control_field() {
        assert_eq!(frame_type_bit("beacon"), Some(32)); // mgmt 0, subtype 8
        assert_eq!(frame_type_bit("qos-data"), Some(34)); // data 2, subtype 8
        assert_eq!(frame_type_bit("ack"), Some(53)); // ctrl 1, subtype 13
        assert_eq!(frame_type_bit("data"), Some(2));
        assert_eq!(frame_type_bit("bogus"), None);
    }

    #[test]
    fn an_empty_frame_type_list_collects_everything() {
        assert_eq!(frame_type_mask(&[]).unwrap(), u64::MAX);
        let m = frame_type_mask(&["qos-data".into(), "data".into()]).unwrap();
        assert_eq!(m, (1 << 34) | (1 << 2));
        assert!(frame_type_mask(&["nope".into()]).is_err());
    }

    /// rate_n_flags version 2: modulation in bits 10..8, width in 13..11.
    /// `0x4100` (legacy, 20 MHz) and `0xd300` (VHT, 80 MHz) are words the
    /// fleet already writes to `monitor_tx_rate`; a filter must match them.
    #[test]
    fn the_rate_filter_matches_known_rate_words() {
        assert_eq!(rate_filter("", None).unwrap(), (0, 0));
        let (m, v) = rate_filter("legacy", Some(20)).unwrap();
        assert_eq!(0x4100 & m, v);
        let (m, v) = rate_filter("vht", Some(80)).unwrap();
        assert_eq!(0xd300 & m, v);
        assert_ne!(0x4100 & m, v);
        let (m, v) = rate_filter("he", None).unwrap();
        assert_eq!((m, v), (0x700, 0x400));
        assert!(rate_filter("ofdm", None).is_err());
        assert!(rate_filter("", Some(30)).is_err());
    }
}

//! The radio as the host sees it, from the fleet's NIC telemetry file.
//!
//! The live stream describes frames. It does not say which firmware the radio
//! runs, how hot the chip is, which channel the driver believes it is tuned
//! to, or whether the node's own network link is healthy. A fleet node writes
//! all of that to `nic_telemetry.prom` in the node_exporter textfile directory
//! (read on monad04, 2026-12-07). This module reads the file and keeps the
//! newest reading.
//!
//! Two interfaces matter and they are different radios:
//!
//! * the **monitor** interface (`type="monitor"`) is the AX210 that produces
//!   the CSI: its driver, firmware, die temperature, tuned channel, width and
//!   transmit power are the capture's;
//! * the **management** interface (the one with an association) is the node's
//!   network link. Its signal and failed transmissions describe the path the
//!   console itself is served over, not the measurement.
//!
//! Deliberately not read: the BSSID and SSID of the management link (they
//! identify the venue's network, and the console has a public view), and the
//! PMIC rails (no rail in the file is the AX210's own supply).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use serde::Serialize;

/// Where the fleet writes the file.
pub const DEFAULT_PATH: &str = "/var/lib/node_exporter/textfile_collector/nic_telemetry.prom";
pub const POLL_EVERY: Duration = Duration::from_secs(5);

/// One reading of the file. Every field is `None` when the file does not carry
/// it: an absent sample is an absent value, never a zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Reading {
    pub monitor_if: Option<String>,
    pub driver: Option<String>,
    pub firmware: Option<String>,
    pub kernel_module: Option<String>,
    pub temp_c: Option<f64>,
    pub channel: Option<f64>,
    pub freq_mhz: Option<f64>,
    pub width_mhz: Option<f64>,
    pub center_freq_mhz: Option<f64>,
    pub txpower_dbm: Option<f64>,
    pub regdom: Option<String>,
    /// Any rfkill block on a WLAN radio.
    pub rfkill_blocked: Option<bool>,
    pub mgmt_if: Option<String>,
    pub mgmt_associated: Option<bool>,
    pub mgmt_signal_dbm: Option<f64>,
    pub mgmt_rx_mbps: Option<f64>,
    pub mgmt_tx_mbps: Option<f64>,
    pub mgmt_tx_failed: Option<f64>,
}

/// Metric name, labels, value.
type Sample<'a> = (&'a str, Vec<(&'a str, &'a str)>, f64);

/// One sample line.
fn sample(line: &str) -> Option<Sample<'_>> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (head, value) = line.rsplit_once(' ')?;
    let value = value.parse::<f64>().ok()?;
    let Some((name, rest)) = head.split_once('{') else {
        return Some((head, Vec::new(), value));
    };
    let body = rest.strip_suffix('}')?;
    // Label values in this file hold no escaped quote and no `",` sequence,
    // so splitting on `",` is exact for it. A value with a space (the firmware
    // string) survives, which a split on whitespace would not allow.
    let mut labels = Vec::new();
    for part in body.split("\",") {
        let (k, v) = part.split_once("=\"")?;
        labels.push((k.trim(), v.trim_end_matches('"')));
    }
    Some((name, labels, value))
}

fn label<'a>(labels: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    labels.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// Parse the file. `None` when it names no wireless interface at all, which is
/// how a file of another tool shows itself.
pub fn parse(text: &str) -> Option<Reading> {
    let samples: Vec<_> = text.lines().filter_map(sample).collect();
    let mut r = Reading::default();

    // First pass: which interface is which.
    for (name, labels, _) in &samples {
        match *name {
            "monad_nic_info" if label(labels, "type") == Some("monitor") => {
                r.monitor_if = label(labels, "interface").map(str::to_string);
                r.driver = label(labels, "driver").map(str::to_string);
            }
            "monad_nic_assoc_ok" => {
                r.mgmt_if = label(labels, "interface").map(str::to_string);
            }
            _ => {}
        }
    }
    r.monitor_if.as_ref().or(r.mgmt_if.as_ref())?;

    let on = |labels: &[(&str, &str)], want: &Option<String>| {
        want.as_deref()
            .is_some_and(|w| label(labels, "interface") == Some(w))
    };
    for (name, labels, v) in &samples {
        let (mon, mgmt) = (on(labels, &r.monitor_if), on(labels, &r.mgmt_if));
        match *name {
            "monad_nic_temp_celsius" if label(labels, "driver") == r.driver.as_deref() => {
                r.temp_c = Some(*v)
            }
            "monad_nic_firmware_info" if mon => {
                r.firmware = label(labels, "firmware").map(str::to_string);
                r.kernel_module = label(labels, "module").map(str::to_string);
            }
            "monad_nic_channel" if mon => r.channel = Some(*v),
            "monad_nic_freq_mhz" if mon => r.freq_mhz = Some(*v),
            "monad_nic_width_mhz" if mon => r.width_mhz = Some(*v),
            "monad_nic_center_freq_mhz" if mon => r.center_freq_mhz = Some(*v),
            "monad_nic_txpower_dbm" if mon => r.txpower_dbm = Some(*v),
            "monad_nic_regdom_info" => r.regdom = label(labels, "country").map(str::to_string),
            "monad_nic_rfkill_blocked" if label(labels, "type") == Some("wlan") => {
                r.rfkill_blocked = Some(r.rfkill_blocked.unwrap_or(false) || *v != 0.0)
            }
            "monad_nic_assoc_ok" if mgmt => r.mgmt_associated = Some(*v != 0.0),
            "monad_nic_assoc_signal_dbm" if mgmt => r.mgmt_signal_dbm = Some(*v),
            "monad_nic_assoc_rx_bitrate_mbps" if mgmt => r.mgmt_rx_mbps = Some(*v),
            "monad_nic_assoc_tx_bitrate_mbps" if mgmt => r.mgmt_tx_mbps = Some(*v),
            "monad_nic_sta_tx_failed_total" if mgmt => r.mgmt_tx_failed = Some(*v),
            _ => {}
        }
    }
    Some(r)
}

/// The newest reading, and how old the file was when it was read.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub reading: Option<Reading>,
    /// Seconds since the file was last written, from its modification time.
    pub file_age_s: Option<u64>,
}

/// Fed by its own polling thread, read by the analysis.
#[derive(Default)]
pub struct NicFile(RwLock<Snapshot>);

impl NicFile {
    pub fn set(&self, snap: Snapshot) {
        if let Ok(mut cur) = self.0.write() {
            *cur = snap;
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.0.read().map(|s| s.clone()).unwrap_or_default()
    }
}

fn read(path: &Path) -> Snapshot {
    let reading = std::fs::read_to_string(path)
        .ok()
        .as_deref()
        .and_then(parse);
    let file_age_s = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| d.as_secs());
    Snapshot {
        reading,
        file_age_s,
    }
}

/// Poll `path` into `hub.nic` for the life of the process. A missing file is
/// the normal state of a host that is not a fleet node.
pub fn spawn(hub: Arc<crate::state::Hub>, path: PathBuf) {
    std::thread::Builder::new()
        .name("csiscope-nicfile".into())
        .spawn(move || loop {
            hub.nic.set(read(&path));
            std::thread::sleep(POLL_EVERY);
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines of the file as monad04 served it on 2026-12-07 (read over SSH),
    /// with the venue's BSSID replaced.
    const MONAD04: &str = r#"# HELP monad_nic_info Wireless interface inventory (driver and type in the labels).
monad_nic_info{interface="wlan0",driver="brcmfmac",phy="phy0",type="managed"} 1
monad_nic_info{interface="wlp1s0",driver="iwlwifi",phy="phy1",type="managed"} 1
monad_nic_info{interface="wlp1s0mon0",driver="iwlwifi",phy="phy1",type="monitor"} 1
monad_nic_temp_celsius{driver="iwlwifi",pci="0000:01:00.0"} 44
monad_nic_firmware_info{interface="wlp1s0mon0",firmware="78.3bfdc55f.0 ty-a0-gf-a0-78.uc",module="6.8.0-1064-raspi"} 1
monad_nic_firmware_info{interface="wlan0",firmware="01-996384e2",module="7.45.234"} 1
monad_nic_channel{interface="wlp1s0mon0"} 48
monad_nic_freq_mhz{interface="wlp1s0mon0"} 5240
monad_nic_width_mhz{interface="wlp1s0mon0"} 20
monad_nic_center_freq_mhz{interface="wlp1s0mon0"} 5240
monad_nic_txpower_dbm{interface="wlp1s0mon0"} 0.00
monad_nic_channel{interface="wlan0"} 52
monad_nic_txpower_dbm{interface="wlan0"} 31.00
monad_nic_assoc_info{interface="wlan0",bssid="02:00:00:00:00:01",ssid="venue"} 1
monad_nic_assoc_signal_dbm{interface="wlan0"} -57
monad_nic_assoc_rx_bitrate_mbps{interface="wlan0"} 200.0
monad_nic_assoc_tx_bitrate_mbps{interface="wlan0"} 200.0
monad_nic_assoc_ok{interface="wlan0"} 1
monad_nic_sta_tx_failed_total{interface="wlan0"} 96
monad_nic_regdom_info{country="SK"} 1
monad_nic_rfkill_blocked{type="bluetooth",device="hci0",kind="soft"} 1
monad_nic_rfkill_blocked{type="wlan",device="phy0",kind="soft"} 0
monad_nic_rfkill_blocked{type="wlan",device="phy1",kind="hard"} 0
monad_node_vcgencmd_ok 1
"#;

    #[test]
    fn the_fleet_file_gives_the_monitor_radio_and_the_management_link() {
        let r = parse(MONAD04).unwrap();
        assert_eq!(r.monitor_if.as_deref(), Some("wlp1s0mon0"));
        assert_eq!(r.driver.as_deref(), Some("iwlwifi"));
        assert_eq!(
            r.firmware.as_deref(),
            Some("78.3bfdc55f.0 ty-a0-gf-a0-78.uc")
        );
        assert_eq!(r.kernel_module.as_deref(), Some("6.8.0-1064-raspi"));
        assert_eq!(r.temp_c, Some(44.0));
        // The monitor radio's tuning, not the management radio's channel 52.
        assert_eq!(r.channel, Some(48.0));
        assert_eq!(r.freq_mhz, Some(5240.0));
        assert_eq!(r.width_mhz, Some(20.0));
        assert_eq!(r.txpower_dbm, Some(0.0));
        assert_eq!(r.regdom.as_deref(), Some("SK"));
        // A Bluetooth block is not a WLAN block.
        assert_eq!(r.rfkill_blocked, Some(false));
        assert_eq!(r.mgmt_if.as_deref(), Some("wlan0"));
        assert_eq!(r.mgmt_associated, Some(true));
        assert_eq!(r.mgmt_signal_dbm, Some(-57.0));
        assert_eq!(r.mgmt_tx_failed, Some(96.0));
    }

    #[test]
    fn the_venue_network_is_never_carried() {
        let text = serde_json::to_string(&parse(MONAD04).unwrap()).unwrap();
        assert!(!text.contains("02:00:00:00:00:01"));
        assert!(!text.contains("venue"));
    }

    #[test]
    fn a_file_without_a_wireless_interface_is_not_a_reading() {
        assert!(parse("node_load1 0.4\n").is_none());
        assert!(parse("").is_none());
    }
}

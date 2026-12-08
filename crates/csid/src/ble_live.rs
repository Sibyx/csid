//! `/run/csid/ble.json` — what the continuous BLE scan sees, right now.
//!
//! The BLE archive reaches a reader only when a segment seals, half an hour
//! later, and the scan heartbeat reaches only the journal. A live console
//! needs the same numbers while they are true. The scan loop therefore writes
//! this small document at each heartbeat.
//!
//! **It holds no identifier.** One count and one histogram: how many
//! pseudonyms advertised in the interval, and how they spread over signal
//! strength. No pseudonym, no address, no vendor. A reader with a public
//! audience needs no privacy rule of its own for it.
//!
//! **The count is an upper bound on devices.** It counts address labels in one
//! interval. A device that changes its private address inside the interval is
//! counted twice (`ble.rs`, module documentation).
//!
//! **It is written atomically** (temp file plus rename) **and it fails soft.**
//! `/run/csid` may not exist outside systemd. A scan must never stop because
//! its status file could not be written, so the caller logs the first failure
//! and carries on.

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Where the continuous scanner writes the document.
pub const PATH: &str = "/run/csid/ble.json";
/// Bumped on any change a reader could mis-read.
pub const SCHEMA: &str = "csid-ble-live/1";

/// One heartbeat of the continuous scan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub schema: String,
    /// Unix seconds at the end of the interval.
    pub unix_s: u64,
    /// Length of the interval, seconds.
    pub interval_s: f64,
    /// Distinct pseudonyms that advertised in the interval.
    pub devices: u64,
    /// Median RSSI over the interval's advertisements, dBm; absent when none
    /// carried one.
    pub rssi_median_dbm: Option<f64>,
    /// Advertisements per second over the interval.
    pub rate_hz: f64,
    /// Lower edge of the first histogram bin, dBm, and the bin width, dB.
    pub hist_lo_dbm: i32,
    pub hist_step_db: i32,
    /// Pseudonyms per bin of their strongest RSSI in the interval.
    pub hist: Vec<u32>,
}

/// Replace `path` atomically with `summary`.
pub fn write(path: &Path, summary: &Summary) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        serde_json::to_writer(&mut f, summary)?;
        f.write_all(b"\n")?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_document_round_trips_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("csid-ble-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ble.json");
        let s = Summary {
            schema: SCHEMA.into(),
            unix_s: 1_796_658_000,
            interval_s: 10.0,
            devices: 3,
            rssi_median_dbm: Some(-71.5),
            rate_hz: 42.0,
            hist_lo_dbm: crate::ble::HIST_LO_DBM,
            hist_step_db: crate::ble::HIST_STEP_DB,
            hist: vec![0; crate::ble::HIST_BINS],
        };
        write(&path, &s).unwrap();
        let back: Summary = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back, s);
        assert!(!path.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_directory_is_an_error_the_caller_can_ignore() {
        let s = Summary {
            schema: SCHEMA.into(),
            unix_s: 0,
            interval_s: 10.0,
            devices: 0,
            rssi_median_dbm: None,
            rate_hz: 0.0,
            hist_lo_dbm: -100,
            hist_step_db: 5,
            hist: Vec::new(),
        };
        assert!(write(Path::new("/nonexistent-dir/ble.json"), &s).is_err());
    }
}

//! Bluetooth devices in range, from the live summary of csid's continuous scan.
//!
//! `csid-ble` writes `/run/csid/ble.json` at each 10-second heartbeat
//! (`csid::ble_live`): how many pseudonyms advertised in the interval, and how
//! they spread over signal strength. This module polls that file and holds the
//! newest document.
//!
//! The document holds no identifier, so the console's public view needs no
//! projection for it. The count is an upper bound on devices: it counts
//! address labels, and a device that changes its private address inside the
//! interval is counted twice.
//!
//! A csid older than the one that writes the file leaves it absent, and the
//! panel then says so. `csid-ble` does not remove the file when it stops, so a
//! reading is judged by the time it names.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use csid::ble_live::Summary;

pub const POLL_EVERY: Duration = Duration::from_secs(2);
/// The scan writes every 10 s; three missed heartbeats is a stopped scan.
pub const STALE_AFTER_S: u64 = 35;

/// Read and parse one document. `None` on any failure: absent, torn, or a
/// schema this build does not know.
pub fn read(path: &Path) -> Option<Summary> {
    let bytes = std::fs::read(path).ok()?;
    let s: Summary = serde_json::from_slice(&bytes).ok()?;
    (s.schema == csid::ble_live::SCHEMA).then_some(s)
}

/// Fed by its own polling thread, read by the analysis.
#[derive(Default)]
pub struct BleFile(RwLock<Option<Summary>>);

impl BleFile {
    pub fn set(&self, s: Option<Summary>) {
        if let Ok(mut cur) = self.0.write() {
            *cur = s;
        }
    }

    /// The newest document and its age in seconds against this host's clock.
    pub fn get(&self) -> Option<(Summary, u64)> {
        let s = self.0.read().ok()?.clone()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let age = now.saturating_sub(s.unix_s);
        Some((s, age))
    }
}

/// Poll `path` into `hub.ble` for the life of the process.
pub fn spawn(hub: Arc<crate::state::Hub>, path: PathBuf) {
    std::thread::Builder::new()
        .name("csiscope-blefile".into())
        .spawn(move || loop {
            hub.ble.set(read(&path));
            std::thread::sleep(POLL_EVERY);
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(schema: &str, unix_s: u64) -> Summary {
        Summary {
            schema: schema.into(),
            unix_s,
            interval_s: 10.0,
            devices: 7,
            rssi_median_dbm: Some(-74.0),
            rate_hz: 31.5,
            hist_lo_dbm: csid::ble::HIST_LO_DBM,
            hist_step_db: csid::ble::HIST_STEP_DB,
            hist: vec![1; csid::ble::HIST_BINS],
        }
    }

    #[test]
    fn the_file_csid_writes_is_the_file_this_reads() {
        let dir = std::env::temp_dir().join(format!("csiscope-ble-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ble.json");
        let s = summary(csid::ble_live::SCHEMA, 100);
        csid::ble_live::write(&path, &s).unwrap();
        assert_eq!(read(&path), Some(s));

        // Another schema is refused, not half-read.
        csid::ble_live::write(&path, &summary("csid-ble-live/99", 100)).unwrap();
        assert_eq!(read(&path), None);
        assert_eq!(read(&dir.join("absent.json")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reading_from_long_ago_is_old_by_its_own_time() {
        let b = BleFile::default();
        assert!(b.get().is_none());
        b.set(Some(summary(csid::ble_live::SCHEMA, 100)));
        let (_, age) = b.get().unwrap();
        assert!(age > STALE_AFTER_S);
    }
}

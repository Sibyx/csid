//! Channel occupancy, from the airtime file csid writes once a minute.
//!
//! The live stream holds only frames that produced a CSI record. csid also
//! counts every frame its monitor interface decodes, and once a minute it
//! writes the airtime of those frames to `csid_airtime.prom` in the
//! node_exporter textfile directory (`csid::airtime`). This module reads that
//! file and keeps the last two hours of it.
//!
//! What the numbers are, in csid's own terms:
//!
//! * `csid_airtime_seconds{source}` is the airtime of decoded frames in the
//!   minute, by source: the lab's injector, or anybody else. It is a LOWER
//!   BOUND on the time the channel was busy. A frame the radio could not
//!   decode, and energy that is not Wi-Fi, are not in it.
//! * `csid_frame_rssi_db{source,antenna,stat="median"}` is the median radiotap
//!   signal of those frames per antenna. It covers every decoded frame, so it
//!   also describes transmitters that give no CSI record.
//!
//! csid does not remove the file when a capture ends, so a reading is judged
//! by the minute it names, not by the fact that the file exists.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where csid writes the file on a fleet node.
pub const DEFAULT_PATH: &str = "/var/lib/node_exporter/textfile_collector/csid_airtime.prom";
/// Minutes kept: two hours.
pub const HISTORY: usize = 120;
/// The file changes once a minute; this finds a new minute within seconds.
pub const POLL_EVERY: Duration = Duration::from_secs(5);
/// A minute that started longer ago than this is not the current capture:
/// csid writes the file at the end of each minute, so a live one is at most
/// about two minutes behind.
pub const STALE_AFTER_S: u64 = 200;

/// One minute of the file.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Minute {
    /// Unix seconds of the minute start.
    pub start_s: u64,
    /// Decoded-frame airtime in the minute, seconds, by source.
    pub injector_s: f32,
    pub other_s: f32,
    /// Frames whose airtime was computed, and frames it could not be for.
    pub known_frames: u64,
    pub unknown_frames: u64,
    /// Median radiotap signal, dBm: `[injector, other][antenna 0, antenna 1]`.
    pub rssi_dbm: [[Option<f32>; 2]; 2],
}

/// Parse the Prometheus text csid writes. `None` when the minute is absent,
/// which is how a file of another tool or a torn read shows itself.
pub fn parse(text: &str) -> Option<Minute> {
    let mut m = Minute::default();
    let mut have_minute = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(v) = value.parse::<f64>() else {
            continue;
        };
        match key {
            "csid_airtime_minute_start_seconds" => {
                m.start_s = v as u64;
                have_minute = true;
            }
            "csid_airtime_seconds{source=\"injector\"}" => m.injector_s = v as f32,
            "csid_airtime_seconds{source=\"other\"}" => m.other_s = v as f32,
            "csid_airtime_frames{rate=\"known\"}" => m.known_frames = v as u64,
            "csid_airtime_frames{rate=\"unknown\"}" => m.unknown_frames = v as u64,
            _ => {
                for (s, source) in ["injector", "other"].iter().enumerate() {
                    for ant in 0..2 {
                        let want = format!(
                            "csid_frame_rssi_db{{source=\"{source}\",antenna=\"{ant}\",stat=\"median\"}}"
                        );
                        if key == want {
                            m.rssi_dbm[s][ant] = Some(v as f32);
                        }
                    }
                }
            }
        }
    }
    have_minute.then_some(m)
}

#[derive(Default)]
struct State {
    minutes: VecDeque<Minute>,
    /// The file was read at least once.
    seen: bool,
}

/// The newest reading and its history.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub minutes: Vec<Minute>,
    /// The file exists and names a minute.
    pub available: bool,
    /// Seconds between now and the END of the newest minute.
    pub age_s: Option<u64>,
}

impl Snapshot {
    pub fn stale(&self) -> bool {
        self.age_s.map_or(true, |a| a > STALE_AFTER_S)
    }
}

/// Fed by its own polling thread, read by the analysis.
#[derive(Default)]
pub struct Airtime(Mutex<State>);

impl Airtime {
    /// Take one parsed minute. A minute already held is ignored, and a minute
    /// older than the newest (a restarted capture after a clock step) starts
    /// the history again.
    pub fn offer(&self, m: Minute) {
        let Ok(mut s) = self.0.lock() else {
            return;
        };
        s.seen = true;
        match s.minutes.back() {
            Some(last) if last.start_s == m.start_s => return,
            Some(last) if last.start_s > m.start_s => s.minutes.clear(),
            _ => {}
        }
        s.minutes.push_back(m);
        while s.minutes.len() > HISTORY {
            s.minutes.pop_front();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let Ok(s) = self.0.lock() else {
            return Snapshot::default();
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Snapshot {
            minutes: s.minutes.iter().copied().collect(),
            available: s.seen && !s.minutes.is_empty(),
            age_s: s
                .minutes
                .back()
                .map(|m| now.saturating_sub(m.start_s + 60)),
        }
    }
}

/// Poll `path` into `hub.airtime` for the life of the process. A missing file
/// is the normal state of a host that is not a fleet node, and is not
/// reported.
pub fn spawn(hub: Arc<crate::state::Hub>, path: PathBuf) {
    std::thread::Builder::new()
        .name("csiscope-airtime".into())
        .spawn(move || loop {
            if let Some(m) = std::fs::read_to_string(&path)
                .ok()
                .as_deref()
                .and_then(parse)
            {
                hub.airtime.offer(m);
            }
            std::thread::sleep(POLL_EVERY);
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file as monad04 served it on 2026-12-07 (read over SSH).
    const MONAD04: &str = r#"# HELP csid_airtime_minute_start_seconds Unix start of the minute the airtime describes.
# TYPE csid_airtime_minute_start_seconds gauge
csid_airtime_minute_start_seconds 1796657100
# HELP csid_airtime_seconds Decoded-frame airtime in the minute (a lower bound on busy time), by source.
# TYPE csid_airtime_seconds gauge
csid_airtime_seconds{source="injector"} 2.205476
csid_airtime_seconds{source="other"} 0.009148
# TYPE csid_airtime_frames gauge
csid_airtime_frames{rate="known"} 7770
csid_airtime_frames{rate="unknown"} 0
# TYPE csid_frame_rssi_frames gauge
csid_frame_rssi_frames{source="injector",antenna="0"} 7553
csid_frame_rssi_frames{source="other",antenna="1"} 217
# TYPE csid_frame_rssi_db gauge
csid_frame_rssi_db{source="injector",antenna="0",stat="median"} -71.0000
csid_frame_rssi_db{source="injector",antenna="0",stat="sd"} 1.7594
csid_frame_rssi_db{source="injector",antenna="1",stat="median"} -62.0000
csid_frame_rssi_db{source="other",antenna="0",stat="median"} -81.0000
csid_frame_rssi_db{source="other",antenna="1",stat="median"} -76.0000
csid_frame_inj_rssi_sd_1s_db{antenna="0",quantile="0.5"} 0.8653
"#;

    #[test]
    fn the_fleet_file_parses_into_one_minute() {
        let m = parse(MONAD04).unwrap();
        assert_eq!(m.start_s, 1_796_657_100);
        assert!((m.injector_s - 2.205_476).abs() < 1e-6);
        assert!((m.other_s - 0.009_148).abs() < 1e-6);
        assert_eq!(m.known_frames, 7770);
        assert_eq!(m.unknown_frames, 0);
        assert_eq!(m.rssi_dbm[0], [Some(-71.0), Some(-62.0)]);
        assert_eq!(m.rssi_dbm[1], [Some(-81.0), Some(-76.0)]);
    }

    #[test]
    fn a_file_without_the_minute_is_not_a_reading() {
        assert!(parse("node_load1 0.4\n").is_none());
        assert!(parse("").is_none());
        // An absent RSSI sample is an absent value, not zero dBm.
        let m = parse("csid_airtime_minute_start_seconds 60\n").unwrap();
        assert_eq!(m.rssi_dbm, [[None, None], [None, None]]);
    }

    #[test]
    fn a_minute_is_kept_once_and_the_history_is_bounded() {
        let a = Airtime::default();
        assert!(!a.snapshot().available);
        let minute = |i: u64| Minute {
            start_s: i * 60,
            ..Default::default()
        };
        a.offer(minute(1));
        a.offer(minute(1));
        assert_eq!(a.snapshot().minutes.len(), 1);
        for i in 2..(HISTORY as u64 + 10) {
            a.offer(minute(i));
        }
        assert_eq!(a.snapshot().minutes.len(), HISTORY);
        // An older minute means the clock or the capture started again.
        a.offer(minute(3));
        assert_eq!(a.snapshot().minutes.len(), 1);
        // A minute from 1970 is not the current capture.
        assert!(a.snapshot().stale());
    }
}

//! `/run/csid/census-minutes.json` and `/run/csid/ble-minutes.json`: the last
//! few closed minutes of the frame census and of the BLE scan, as counts.
//!
//! The per-minute archives (`frame_census.jsonl`, `ble_rssi.parquet`) reach a
//! reader only when a segment seals. A live detector needs the same minute
//! values while they are true, and it needs them **by the archive's own
//! definition**, or a threshold fitted on the archive means nothing live. So
//! each field here names the archive query it equals.
//!
//! **No identifier leaves.** Counts, a session id and the session's channel. No
//! address, no pseudonym, no vendor.
//!
//! **A minute without a row is absent, never a zero.** The archive has no row
//! for it either, and a reader must see a gap.
//!
//! **Several minutes, not one.** The file keeps the last [`KEEP`] closed
//! minutes, so a reader that was away for a moment loses nothing. A writer
//! that restarts carries the previous file's minutes over.
//!
//! Two entries may name the same minute: two sessions, or two BLE segments,
//! can each cover a part of it. A reader keeps the census entry with the most
//! `rows` and the larger BLE count, as the archive queries do.
//!
//! Written atomically (temp file plus rename), and it fails soft: neither a
//! capture nor a scan stops over it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::airtime::RssiMinute;
use crate::ble::{AddrKind, Observation};
use crate::census::{BucketKey, Kind, Minute};

pub const CENSUS_PATH: &str = "/run/csid/census-minutes.json";
pub const BLE_PATH: &str = "/run/csid/ble-minutes.json";
/// Bumped on any change a reader could mis-read.
pub const CENSUS_SCHEMA: &str = "csid-census-minutes/1";
pub const BLE_SCHEMA: &str = "csid-ble-minutes/1";
/// Closed minutes kept in a file.
pub const KEEP: usize = 5;
/// A census minute is published this long after it ends. Frames still queued
/// in the socket at the turn of the minute carry the old minute's kernel time
/// and reopen it for a moment.
pub const SETTLE_S: u64 = 2;
/// A device at or above this RSSI counts as near.
pub const NEAR_DBM: i8 = -70;

/// What the session listens to. The archive's queries select on these, so a
/// reader needs them beside the counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    pub session_id: String,
    pub run_id: String,
    /// The profile's slug and `[capture].mode`; `csid-sync` derives the
    /// archive's `role=` from these two.
    pub experiment: String,
    pub mode: String,
    pub band: String,
    pub channel: u32,
    pub width: String,
}

/// One closed minute of the frame census.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CensusMinute {
    /// Start of the minute, Unix seconds.
    pub minute_unix: u64,
    #[serde(flatten)]
    pub scope: Scope,
    /// Distinct census buckets, i.e. rows this minute has in the archive.
    pub rows: u64,
    /// Distinct transmitters of probe requests (management subtype 4).
    pub probers: u64,
    /// Beacon frames (management subtype 8).
    pub beacons: u64,
    /// Frames by type, the lab's injectors left out.
    pub frames_mgmt: u64,
    pub frames_ctrl: u64,
    pub frames_data: u64,
    pub frames_ext: u64,
    /// Frames of the lab's injectors ([`crate::burst::is_injector`]).
    pub frames_injector: u64,
    /// Median RSSI of the other transmitters' frames per antenna, dBm.
    pub other_median_dbm: [Option<f64>; 2],
}

/// One closed minute of the continuous BLE scan, within one segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BleMinute {
    pub minute_unix: u64,
    /// The segment's session id: a count holds inside one salt only.
    pub session_id: String,
    /// Distinct pseudonyms, public addresses and the lab's own handsets left out.
    pub devices: u64,
    /// Of `devices`, those with an advertisement at [`NEAR_DBM`] or stronger.
    pub near: u64,
}

/// A minute entry of either file.
pub trait Entry: Clone + PartialEq + Serialize + DeserializeOwned {
    const SCHEMA: &'static str;
    fn minute_unix(&self) -> u64;
}

impl Entry for CensusMinute {
    const SCHEMA: &'static str = CENSUS_SCHEMA;
    fn minute_unix(&self) -> u64 {
        self.minute_unix
    }
}

impl Entry for BleMinute {
    const SCHEMA: &'static str = BLE_SCHEMA;
    fn minute_unix(&self) -> u64 {
        self.minute_unix
    }
}

#[derive(Serialize, Deserialize)]
struct Document<T> {
    schema: String,
    minutes: Vec<T>,
}

/// The minutes in `path`, oldest first. Empty on any failure: absent, torn, or
/// a schema this build does not know.
pub fn read<T: Entry>(path: &Path) -> Vec<T> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Document<T>>(&b).ok())
        .filter(|d| d.schema == T::SCHEMA)
        .map_or_else(Vec::new, |d| d.minutes)
}

/// The writer of one file.
pub struct Ring<T> {
    path: PathBuf,
    minutes: VecDeque<T>,
    warned: bool,
}

impl<T: Entry> Ring<T> {
    /// Carries over what a previous writer left in `path`.
    pub fn open(path: &Path) -> Self {
        Ring {
            path: path.to_owned(),
            minutes: read(path).into(),
            warned: false,
        }
    }

    pub fn push(&mut self, minutes: Vec<T>) {
        if minutes.is_empty() {
            return;
        }
        self.minutes.extend(minutes);
        while self.minutes.len() > KEEP {
            self.minutes.pop_front();
        }
        if let Err(e) = self.write() {
            if !self.warned {
                self.warned = true;
                tracing::warn!(error = %e, path = %self.path.display(),
                    "the live minutes cannot be written; the capture continues");
            }
        }
    }

    fn write(&self) -> std::io::Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        let doc = Document {
            schema: T::SCHEMA.to_string(),
            minutes: self.minutes.iter().cloned().collect(),
        };
        {
            let mut f = std::fs::File::create(&tmp)?;
            serde_json::to_writer(&mut f, &doc)?;
            f.write_all(b"\n")?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

// -- census -------------------------------------------------------------------

#[derive(Default)]
struct OpenMinute {
    buckets: HashMap<BucketKey, u64>,
    other_median_dbm: [Option<f64>; 2],
    /// Signal samples behind `other_median_dbm`.
    samples: u64,
}

/// Collects the census thread's minute flushes and publishes each minute once
/// it has settled.
pub struct CensusLive {
    scope: Scope,
    ring: Ring<CensusMinute>,
    open: BTreeMap<u64, OpenMinute>,
}

impl CensusLive {
    pub fn new(path: &Path, scope: Scope) -> Self {
        CensusLive {
            scope,
            ring: Ring::open(path),
            open: BTreeMap::new(),
        }
    }

    /// Take one flush. A minute flushed in pieces keeps, per bucket, its
    /// largest piece: the archive deduplicates its rows by that rule.
    pub fn note(&mut self, minute: &Minute, rssi: Option<&RssiMinute>) {
        if minute.buckets.is_empty() {
            return;
        }
        let m = self.open.entry(minute.minute_unix).or_default();
        for (key, (frames, _)) in &minute.buckets {
            let n = m.buckets.entry(key.clone()).or_insert(0);
            *n = (*n).max(*frames);
        }
        if let Some(r) = rssi {
            let other = &r.stat[1];
            let samples = other[0].frames + other[1].frames;
            if samples > m.samples {
                m.samples = samples;
                m.other_median_dbm = [other[0].median, other[1].median];
            }
        }
    }

    /// Publish every minute that ended [`SETTLE_S`] ago.
    pub fn settle(&mut self, now_unix: u64) {
        let mut done = Vec::new();
        while let Some(e) = self.open.first_entry() {
            if e.key() + 60 + SETTLE_S > now_unix {
                break;
            }
            let (minute_unix, m) = e.remove_entry();
            done.push(summarise(&self.scope, minute_unix, &m));
        }
        self.ring.push(done);
    }

    /// Publish what is left: the session is closing.
    pub fn finish(&mut self) {
        self.settle(u64::MAX);
    }
}

fn summarise(scope: &Scope, minute_unix: u64, m: &OpenMinute) -> CensusMinute {
    let mut out = CensusMinute {
        minute_unix,
        scope: scope.clone(),
        rows: m.buckets.len() as u64,
        probers: 0,
        beacons: 0,
        frames_mgmt: 0,
        frames_ctrl: 0,
        frames_data: 0,
        frames_ext: 0,
        frames_injector: 0,
        other_median_dbm: m
            .other_median_dbm
            .map(|v| v.map(|x| (x * 1e3).round() / 1e3)),
    };
    let mut probers = HashSet::new();
    for (key, frames) in &m.buckets {
        if key.kind == Kind::Mgmt && key.subtype == 4 {
            probers.extend(key.ta);
        }
        if key.kind == Kind::Mgmt && key.subtype == 8 {
            out.beacons += frames;
        }
        if key.ta.is_some_and(|ta| crate::burst::is_injector(&ta)) {
            out.frames_injector += frames;
            continue;
        }
        *match key.kind {
            Kind::Mgmt => &mut out.frames_mgmt,
            Kind::Ctrl => &mut out.frames_ctrl,
            Kind::Data => &mut out.frames_data,
            Kind::Ext => &mut out.frames_ext,
        } += frames;
    }
    out.probers = probers.len() as u64;
    out
}

// -- BLE ----------------------------------------------------------------------

/// The open minute of one BLE segment.
#[derive(Debug, Default)]
pub struct BleMinuteStats {
    minute_unix: Option<u64>,
    /// Counted pseudonyms, and whether each was near.
    devices: HashMap<String, bool>,
}

impl BleMinuteStats {
    /// Note one observation. Call [`BleMinuteStats::close_before`] first.
    pub fn note(&mut self, obs: &Observation) {
        self.minute_unix
            .get_or_insert(obs.unix_ts_ns / 60_000_000_000 * 60);
        if obs.addr_kind == AddrKind::Public || obs.lab_uuid.is_some() {
            return;
        }
        let near = obs.rssi_dbm.is_some_and(|r| r >= NEAR_DBM);
        if let Some(n) = self.devices.get_mut(&obs.device_hash) {
            *n |= near;
        } else {
            self.devices.insert(obs.device_hash.clone(), near);
        }
    }

    /// Close the open minute when `unix_ns` lies outside it.
    pub fn close_before(&mut self, unix_ns: u64, session_id: &str) -> Option<BleMinute> {
        if self.minute_unix == Some(unix_ns / 60_000_000_000 * 60) {
            return None;
        }
        self.close(session_id)
    }

    pub fn close(&mut self, session_id: &str) -> Option<BleMinute> {
        let minute_unix = self.minute_unix.take()?;
        let devices = std::mem::take(&mut self.devices);
        Some(BleMinute {
            minute_unix,
            session_id: session_id.to_string(),
            devices: devices.len() as u64,
            near: devices.values().filter(|n| **n).count() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census::Classified;

    const T: u64 = 1_797_600_000;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("csid-minutes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn scope() -> Scope {
        Scope {
            session_id: "s1".into(),
            run_id: "r1".into(),
            experiment: "lib-ref".into(),
            mode: "passive".into(),
            band: "5".into(),
            channel: 48,
            width: "HT20".into(),
        }
    }

    fn frame(ta: Option<[u8; 6]>, bssid: Option<[u8; 6]>, kind: Kind, subtype: u8) -> Classified {
        Classified {
            kind,
            subtype,
            ta,
            bssid,
            sounding: None,
            protected: false,
        }
    }

    fn minute(at: u64, frames: &[(Classified, usize)]) -> Minute {
        let mut m = Minute::new(at);
        for (c, n) in frames {
            for _ in 0..*n {
                m.note(c);
            }
        }
        m
    }

    #[test]
    fn a_census_minute_counts_by_the_archives_rules() {
        let d = dir("rules");
        let path = d.join("c.json");
        let (a, b) = ([0xa; 6], [0xb; 6]);
        let injector = [0x02, 0x6d, 0x6f, 0x6e, 0, 1];
        let mut live = CensusLive::new(&path, scope());
        live.note(
            &minute(
                T,
                &[
                    // One sender probing two BSSIDs is one prober.
                    (frame(Some(a), Some([0xff; 6]), Kind::Mgmt, 4), 3),
                    (frame(Some(a), Some([0x1; 6]), Kind::Mgmt, 4), 1),
                    (frame(Some(b), Some([0xff; 6]), Kind::Mgmt, 4), 2),
                    (frame(Some([0xc; 6]), Some([0xc; 6]), Kind::Mgmt, 8), 10),
                    (frame(None, None, Kind::Ctrl, 13), 7),
                    (frame(Some(injector), None, Kind::Data, 0), 100),
                    (frame(Some(a), None, Kind::Data, 8), 5),
                    (frame(None, None, Kind::Ext, 0), 1),
                ],
            ),
            None,
        );
        live.finish();
        let got = read::<CensusMinute>(&path);
        assert_eq!(got.len(), 1);
        let m = &got[0];
        assert_eq!((m.minute_unix, m.rows), (T, 8));
        assert_eq!((m.probers, m.beacons), (2, 10));
        assert_eq!(
            (m.frames_mgmt, m.frames_ctrl, m.frames_data, m.frames_ext),
            (16, 7, 5, 1)
        );
        assert_eq!(m.frames_injector, 100);
        assert_eq!(m.scope, scope());

        // Nothing in the file can name a device.
        let text = std::fs::read_to_string(&path).unwrap();
        for banned in ["0a:0a", "0b:0b", "\"ta\"", "bssid", "mac", "hash"] {
            assert!(!text.contains(banned), "{banned} in {text}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_minute_flushed_in_pieces_is_published_once_and_settled() {
        let d = dir("pieces");
        let path = d.join("c.json");
        let c = frame(Some([0xa; 6]), None, Kind::Data, 0);
        let late = frame(Some([0xb; 6]), None, Kind::Mgmt, 4);
        let mut live = CensusLive::new(&path, scope());
        live.note(&minute(T, &[(c, 50)]), None);
        live.settle(T + 60);
        assert!(read::<CensusMinute>(&path).is_empty(), "not settled yet");
        // A frame of the next minute, then late frames of the first one.
        live.note(&minute(T + 60, &[(c, 1)]), None);
        live.note(&minute(T, &[(c, 2), (late, 1)]), None);
        live.settle(T + 60 + SETTLE_S);
        let got = read::<CensusMinute>(&path);
        assert_eq!(got.len(), 1, "the next minute is still open");
        assert_eq!((got[0].frames_data, got[0].probers), (50, 1));
        live.note(&minute(T + 60, &[(c, 40)]), None);
        live.settle(T + 120 + SETTLE_S);
        let got = read::<CensusMinute>(&path);
        assert_eq!(got.len(), 2);
        assert_eq!((got[1].minute_unix, got[1].frames_data), (T + 60, 40));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_empty_minute_is_a_gap_not_a_zero() {
        let d = dir("gap");
        let path = d.join("c.json");
        let mut live = CensusLive::new(&path, scope());
        live.note(&Minute::new(T), None);
        live.finish();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_ring_is_bounded_and_survives_a_restart() {
        let d = dir("ring");
        let path = d.join("b.json");
        let entry = |i: u64| BleMinute {
            minute_unix: T + 60 * i,
            session_id: "s".into(),
            devices: i,
            near: 0,
        };
        let mut r = Ring::open(&path);
        r.push((0..4).map(entry).collect());
        drop(r);
        let mut r = Ring::open(&path);
        r.push((4..7).map(entry).collect());
        let got = read::<BleMinute>(&path);
        assert_eq!(got, (2..7).map(entry).collect::<Vec<_>>());
        // The other file's schema is refused, not half-read.
        assert!(read::<CensusMinute>(&path).is_empty());
        let _ = std::fs::remove_dir_all(&d);

        // A directory that is not there stops nothing.
        Ring::open(Path::new("/nonexistent-dir/b.json")).push(vec![entry(0)]);
    }

    #[test]
    fn a_ble_minute_leaves_out_public_and_lab_devices() {
        let obs = |hash: &str, kind, rssi, lab: bool| -> Observation {
            let mut o: Observation = serde_json::from_value(serde_json::json!({
                "unix_ts_ns": T * 1_000_000_000 + 5, "device_hash": hash,
                "addr_kind": "public", "pdu_type": "adv_ind", "rssi_dbm": rssi,
            }))
            .unwrap();
            o.addr_kind = kind;
            o.lab_uuid = lab.then(|| "u".to_string());
            o
        };
        let mut s = BleMinuteStats::default();
        s.note(&obs("a", AddrKind::RpaResolvable, Some(-90), false));
        s.note(&obs("a", AddrKind::RpaResolvable, Some(-70), false));
        s.note(&obs("b", AddrKind::RandomStatic, Some(-71), false));
        s.note(&obs("c", AddrKind::PublicIdentity, None, false));
        s.note(&obs("d", AddrKind::Public, Some(-40), false));
        s.note(&obs("e", AddrKind::RandomStatic, Some(-40), true));
        let within = (T + 59) * 1_000_000_000;
        assert_eq!(s.close_before(within, "seg"), None);
        let m = s.close_before((T + 60) * 1_000_000_000, "seg").unwrap();
        assert_eq!((m.minute_unix, m.devices, m.near), (T, 3, 1));
        assert_eq!(s.close("seg"), None, "nothing observed: a gap");

        // Heard, but nothing that counts: an observed zero.
        s.note(&obs("d", AddrKind::Public, Some(-40), false));
        assert_eq!(s.close("seg").unwrap().devices, 0);
    }
}

//! The rate of an associated link: a log of what each peer's frames use, and
//! an optional fixed transmit rate (csid 0.10.0).
//!
//! # Why
//!
//! The sounding frames of `[sensing]` are ordinary data frames, so the
//! firmware's rate scaling picks each frame's PHY and width. On a weak link it
//! picks 40 MHz, 20 MHz or a legacy rate, and the CSI of that link then has
//! 484, 242 or 52 tones in place of 996 (library, 2026-12-10: of three
//! stations on one profile, one sounded the access point at 80 MHz). Until
//! this module nothing recorded which rate a link used while it ran:
//! `summary.link_stations` is one row per station, on the access point only.
//!
//! # What it does
//!
//! One thread per associated session. Every [`POLL`] it reads the station
//! table of the link interface (`iw dev <iface> station dump`; on a station
//! that table holds the access point) and, per peer, the driver's own
//! `rs_data` file. It appends one JSON line per peer to [`LOG_NAME`] in the
//! session directory and writes a log line when a peer's rate changes.
//!
//! With `[link].fixed_rate` it also writes that rate word to the driver's
//! per-peer `fixed_rate` file: once for each association it sees, so a station
//! that left and came back is fixed again. At the end it writes `0`, which
//! gives the rate back to the firmware.
//!
//! # The driver contract (iax `mvm/debugfs.c`, read 2026-12-11)
//!
//! - The files are in the mac80211 station directory,
//!   `/sys/kernel/debug/ieee80211/<phy>/netdev:<iface>/stations/<mac>/`, or in
//!   a `link-<n>` directory below it. Both places are searched.
//! - `fixed_rate` (mode 0200) takes `"<rate_n_flags> [partial]"` and sends it
//!   to the firmware as a TLC debug command. The write fails with `EINVAL`
//!   when the firmware refuses the command.
//! - `rs_data` (mode 0400) prints `fixed rate 0x…` and
//!   `last tx rate=0x… <the driver's wording>`.
//! - Both exist only on firmware with rate-scaling offload, which the AX210
//!   has.
//!
//! A failed write never fails the session. It is counted in
//! `summary.link_rates` and the log shows the rate the link really used.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::link::StationInfo;
use crate::util;

/// The rate log in the session directory, one JSON object per line.
pub const LOG_NAME: &str = "link-rates.jsonl";

/// How often the station table and `rs_data` are read.
pub const POLL: Duration = Duration::from_secs(10);

const MAC80211_DEBUGFS: &str = "/sys/kernel/debug/ieee80211";

/// One peer at one poll (a line of [`LOG_NAME`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RateLine {
    /// Unix seconds on the node clock (no RTC: a clock step moves it).
    pub unix: u64,
    pub mac: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_dbm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_avg_dbm: Option<i32>,
    /// The rate of the last frame SENT to the peer, in `iw`'s wording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_bitrate: Option<String>,
    /// The rate of the last frame RECEIVED from the peer, in `iw`'s wording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_bitrate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_packets: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_retries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_failed: Option<u64>,
    /// `fixed rate` of the driver's `rs_data`, as hex (`0x0` = none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rs_fixed_rate: Option<String>,
    /// `last tx rate` of the driver's `rs_data`: the rate word and the
    /// driver's wording of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rs_last_tx: Option<String>,
}

/// One peer over the session (`summary.link_rates.peers`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PeerRates {
    pub mac: String,
    /// Polls that found the peer in the station table.
    pub polls: u64,
    /// Polls per `tx bitrate` wording.
    pub tx_bitrates: BTreeMap<String, u64>,
    /// Polls per `rx bitrate` wording.
    pub rx_bitrates: BTreeMap<String, u64>,
}

/// The session's rate log and fixed-rate account (`summary.link_rates`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkRateSummary {
    /// [`LOG_NAME`].
    pub file: String,
    pub poll_s: u64,
    /// Lines written to the file.
    pub lines: u64,
    /// `[link].fixed_rate` as hex; absent when the profile set none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_rate: Option<String>,
    /// Writes of the fixed rate the driver accepted.
    #[serde(default)]
    pub fixed_rate_writes: u64,
    /// Writes of the fixed rate that failed (no file, or the firmware refused).
    #[serde(default)]
    pub fixed_rate_errors: u64,
    /// The last failure, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_rate_last_error: Option<String>,
    pub peers: Vec<PeerRates>,
}

/// What the driver's `rs_data` file says.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RsData {
    pub fixed_rate: Option<u32>,
    pub last_tx: Option<String>,
}

/// Parse `rs_data`. Unknown lines are ignored.
pub fn parse_rs_data(text: &str) -> RsData {
    let mut out = RsData::default();
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("fixed rate ") {
            let hex = v.trim().trim_start_matches("0x").trim_start_matches("0X");
            out.fixed_rate = u32::from_str_radix(hex, 16).ok();
        } else if let Some(v) = line.strip_prefix("last tx rate=") {
            let v = v.trim();
            if !v.is_empty() {
                out.last_tx = Some(v.to_string());
            }
        }
    }
    out
}

/// The `stations` directory of `iface` under the mac80211 debugfs root.
fn stations_root(debugfs: &Path, iface: &str) -> Option<PathBuf> {
    let phy = fs::read_to_string(
        PathBuf::from("/sys/class/net")
            .join(iface)
            .join("phy80211/name"),
    )
    .ok()?;
    Some(
        debugfs
            .join(phy.trim())
            .join(format!("netdev:{iface}"))
            .join("stations"),
    )
}

/// The directory that holds `name` for one peer: the station directory or a
/// `link-<n>` directory below it.
fn peer_file(stations: &Path, mac: &str, name: &str) -> Option<PathBuf> {
    let sta = stations.join(mac.to_ascii_lowercase());
    let direct = sta.join(name);
    if direct.exists() {
        return Some(direct);
    }
    let mut links: Vec<PathBuf> = fs::read_dir(&sta)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("link-"))
        })
        .collect();
    links.sort();
    links.into_iter().map(|p| p.join(name)).find(|p| p.exists())
}

/// The word the driver's `fixed_rate` file takes.
fn rate_word(rate: u32) -> String {
    format!("0x{rate:X}\n")
}

#[derive(Debug, Default)]
struct State {
    summary: LinkRateSummary,
    peers: BTreeMap<String, PeerRates>,
    /// `connected time` per MAC at the previous poll; absent = not associated.
    previous: HashMap<String, u64>,
    /// The last `(tx, rx)` wording per MAC, for the change log line.
    last: HashMap<String, (Option<String>, Option<String>)>,
}

impl State {
    /// Whether this poll shows an association the previous one did not.
    fn new_association(&self, mac: &str, connected: u64) -> bool {
        match self.previous.get(mac) {
            None => true,
            Some(&prev) => connected < prev,
        }
    }

    /// Count one poll of one peer; `true` when its rate wording changed.
    fn observe(&mut self, line: &RateLine) -> bool {
        let p = self
            .peers
            .entry(line.mac.clone())
            .or_insert_with(|| PeerRates {
                mac: line.mac.clone(),
                ..PeerRates::default()
            });
        p.polls += 1;
        if let Some(r) = &line.tx_bitrate {
            *p.tx_bitrates.entry(r.clone()).or_default() += 1;
        }
        if let Some(r) = &line.rx_bitrate {
            *p.rx_bitrates.entry(r.clone()).or_default() += 1;
        }
        self.summary.lines += 1;
        let now = (line.tx_bitrate.clone(), line.rx_bitrate.clone());
        let changed = self.last.get(&line.mac) != Some(&now);
        self.last.insert(line.mac.clone(), now);
        changed
    }

    fn finish(&self) -> LinkRateSummary {
        let mut s = self.summary.clone();
        s.peers = self.peers.values().cloned().collect();
        s
    }
}

fn line_of(unix: u64, st: &StationInfo, rs: &RsData) -> RateLine {
    RateLine {
        unix,
        mac: st.mac.to_ascii_lowercase(),
        connected_s: st.connected_s,
        signal_dbm: st.signal_dbm,
        signal_avg_dbm: st.signal_avg_dbm,
        tx_bitrate: st.tx_bitrate.clone(),
        rx_bitrate: st.rx_bitrate.clone(),
        tx_packets: st.tx_packets,
        tx_retries: st.tx_retries,
        tx_failed: st.tx_failed,
        rs_fixed_rate: rs.fixed_rate.map(|r| format!("0x{r:X}")),
        rs_last_tx: rs.last_tx.clone(),
    }
}

/// One poll: fix the rate of each new association, then read and log.
fn poll(
    stations: &[StationInfo],
    stations_dir: Option<&Path>,
    fixed_rate: Option<u32>,
    out: &mut dyn Write,
    state: &mut State,
    now_unix: u64,
) {
    let mut seen = HashMap::new();
    for st in stations {
        let mac = st.mac.to_ascii_lowercase();
        if mac.is_empty() {
            continue;
        }
        let connected = st.connected_s.unwrap_or(0);
        if let (Some(rate), true) = (fixed_rate, state.new_association(&mac, connected)) {
            let written = stations_dir
                .and_then(|d| peer_file(d, &mac, "fixed_rate"))
                .ok_or_else(|| "no fixed_rate file for the peer".to_string())
                .and_then(|p| {
                    fs::write(&p, rate_word(rate)).map_err(|e| format!("{}: {e}", p.display()))
                });
            match written {
                Ok(()) => {
                    state.summary.fixed_rate_writes += 1;
                    tracing::info!(peer = %mac, rate = %format!("0x{rate:X}"), "link rate fixed");
                }
                Err(e) => {
                    state.summary.fixed_rate_errors += 1;
                    tracing::warn!(peer = %mac, error = %e, "fixing the link rate failed");
                    state.summary.fixed_rate_last_error = Some(e);
                }
            }
        }
        let rs = stations_dir
            .and_then(|d| peer_file(d, &mac, "rs_data"))
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|t| parse_rs_data(&t))
            .unwrap_or_default();
        let line = line_of(now_unix, st, &rs);
        if let Ok(json) = serde_json::to_string(&line) {
            let _ = writeln!(out, "{json}");
        }
        if state.observe(&line) {
            tracing::info!(
                peer = %mac,
                tx_bitrate = ?line.tx_bitrate,
                rx_bitrate = ?line.rx_bitrate,
                signal_avg_dbm = ?line.signal_avg_dbm,
                rs_last_tx = ?line.rs_last_tx,
                "link rate changed"
            );
        }
        seen.insert(mac, connected);
    }
    state.previous = seen;
    let _ = out.flush();
}

/// The running rate log of a session. Dropping it stops the thread and gives
/// the rate back to the firmware; [`RateLog::finish`] also returns the summary.
pub struct RateLog {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
    handle: Option<JoinHandle<()>>,
    iface: String,
    fixed_rate: Option<u32>,
}

/// Start the rate log of `iface` into `session_dir`, with an optional fixed
/// transmit rate (`[link].fixed_rate`).
pub fn start(iface: &str, session_dir: &Path, fixed_rate: Option<u32>) -> Result<RateLog> {
    let path = session_dir.join(LOG_NAME);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(State {
        summary: LinkRateSummary {
            file: LOG_NAME.to_string(),
            poll_s: POLL.as_secs(),
            fixed_rate: fixed_rate.map(|r| format!("0x{r:X}")),
            ..LinkRateSummary::default()
        },
        ..State::default()
    }));
    let (t_stop, t_state, t_iface) = (stop.clone(), state.clone(), iface.to_string());
    let handle = thread::Builder::new()
        .name("csid-link-rates".into())
        .spawn(move || {
            while !t_stop.load(Ordering::Relaxed) {
                let stations = crate::link::read_stations(&t_iface).unwrap_or_default();
                let dir = stations_root(Path::new(MAC80211_DEBUGFS), &t_iface);
                if let Ok(mut s) = t_state.lock() {
                    poll(
                        &stations,
                        dir.as_deref(),
                        fixed_rate,
                        &mut file,
                        &mut s,
                        util::now_unix(),
                    );
                }
                // Sleep in short steps, so a stop is seen within a second.
                let until = Instant::now() + POLL;
                while Instant::now() < until && !t_stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                }
            }
        })
        .context("spawning the link rate thread")?;
    tracing::info!(
        iface,
        poll_s = POLL.as_secs(),
        fixed_rate = ?fixed_rate.map(|r| format!("0x{r:X}")),
        "link rate log started"
    );
    Ok(RateLog {
        stop,
        state,
        handle: Some(handle),
        iface: iface.to_string(),
        fixed_rate,
    })
}

impl RateLog {
    fn stop(&mut self) {
        let Some(h) = self.handle.take() else { return };
        self.stop.store(true, Ordering::Relaxed);
        let _ = h.join();
        if self.fixed_rate.is_none() {
            return;
        }
        // Give the rate back while the link is still up. Best effort: a peer
        // that left has no file, and its next association starts unfixed.
        let Some(dir) = stations_root(Path::new(MAC80211_DEBUGFS), &self.iface) else {
            return;
        };
        for st in crate::link::read_stations(&self.iface).unwrap_or_default() {
            if let Some(p) = peer_file(&dir, &st.mac, "fixed_rate") {
                if let Err(e) = fs::write(&p, rate_word(0)) {
                    tracing::warn!(peer = %st.mac, error = %e, "releasing the fixed link rate failed");
                }
            }
        }
    }

    /// Stop the log, release the fixed rate and return the session's account.
    /// Call while the link is still up.
    pub fn finish(mut self) -> LinkRateSummary {
        self.stop();
        let summary = self.state.lock().map(|s| s.finish()).unwrap_or_default();
        tracing::info!(
            lines = summary.lines,
            peers = summary.peers.len(),
            fixed_rate_writes = summary.fixed_rate_writes,
            fixed_rate_errors = summary.fixed_rate_errors,
            "link rate log finished"
        );
        summary
    }
}

impl Drop for RateLog {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh scratch directory; `path()` mirrors the call sites' reading.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("csid-linkrate-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn st(mac: &str, connected: u64, tx: &str, rx: &str) -> StationInfo {
        StationInfo {
            mac: mac.to_string(),
            connected_s: Some(connected),
            signal_avg_dbm: Some(-80),
            tx_bitrate: Some(tx.to_string()),
            rx_bitrate: Some(rx.to_string()),
            ..StationInfo::default()
        }
    }

    #[test]
    fn rs_data_is_parsed() {
        let text = "sta_id 0\nfixed rate 0x15400\nA-MPDU size limit 0\n\
                    valid_tx_ant ANT_A,ANT_B,\n\
                    last tx rate=0x15400 HE 80MHz MCS 0 NSS 1\n";
        let rs = parse_rs_data(text);
        assert_eq!(rs.fixed_rate, Some(0x15400));
        assert_eq!(rs.last_tx.as_deref(), Some("0x15400 HE 80MHz MCS 0 NSS 1"));
        assert_eq!(parse_rs_data("garbage\n"), RsData::default());
    }

    #[test]
    fn the_rate_word_is_hex_with_a_newline() {
        // A zero-length or unterminated write is refused by the driver.
        assert_eq!(rate_word(0x15400), "0x15400\n");
        assert_eq!(rate_word(0), "0x0\n");
    }

    // The driver names a station directory by its MAC, and Windows allows no `:` in a file name.
    #[cfg(not(windows))]
    #[test]
    fn the_peer_file_is_found_in_the_station_or_a_link_directory() {
        let tmp = Scratch::new("find");
        let direct = tmp.path().join("aa:00:00:00:00:01");
        fs::create_dir_all(&direct).unwrap();
        fs::write(direct.join("rs_data"), "").unwrap();
        let linked = tmp.path().join("aa:00:00:00:00:02").join("link-0");
        fs::create_dir_all(&linked).unwrap();
        fs::write(linked.join("rs_data"), "").unwrap();
        assert_eq!(
            peer_file(tmp.path(), "AA:00:00:00:00:01", "rs_data"),
            Some(direct.join("rs_data"))
        );
        assert_eq!(
            peer_file(tmp.path(), "aa:00:00:00:00:02", "rs_data"),
            Some(linked.join("rs_data"))
        );
        assert_eq!(peer_file(tmp.path(), "aa:00:00:00:00:03", "rs_data"), None);
    }

    // The driver names a station directory by its MAC, and Windows allows no `:` in a file name.
    #[cfg(not(windows))]
    #[test]
    fn a_poll_fixes_each_association_once_and_logs_every_peer() {
        let tmp = Scratch::new("fix");
        let mac = "aa:00:00:00:00:01";
        let dir = tmp.path().join(mac);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fixed_rate"), "").unwrap();
        fs::write(
            dir.join("rs_data"),
            "fixed rate 0x15400\nlast tx rate=0x15400 HE 80MHz\n",
        )
        .unwrap();
        let mut out: Vec<u8> = Vec::new();
        let mut state = State::default();
        let fixed = Some(0x15400);

        poll(
            &[st(mac, 5, "a", "b")],
            Some(tmp.path()),
            fixed,
            &mut out,
            &mut state,
            100,
        );
        assert_eq!(
            fs::read_to_string(dir.join("fixed_rate")).unwrap(),
            "0x15400\n"
        );
        // Still associated: no second write.
        fs::write(dir.join("fixed_rate"), "").unwrap();
        poll(
            &[st(mac, 15, "a", "b")],
            Some(tmp.path()),
            fixed,
            &mut out,
            &mut state,
            110,
        );
        assert_eq!(fs::read_to_string(dir.join("fixed_rate")).unwrap(), "");
        // It left and came back between two polls: fixed again.
        poll(
            &[st(mac, 3, "c", "b")],
            Some(tmp.path()),
            fixed,
            &mut out,
            &mut state,
            120,
        );
        assert_eq!(
            fs::read_to_string(dir.join("fixed_rate")).unwrap(),
            "0x15400\n"
        );

        let s = state.finish();
        assert_eq!(
            (s.fixed_rate_writes, s.fixed_rate_errors, s.lines),
            (2, 0, 3)
        );
        assert_eq!(s.peers.len(), 1);
        assert_eq!(s.peers[0].polls, 3);
        assert_eq!(s.peers[0].tx_bitrates.get("a"), Some(&2));
        assert_eq!(s.peers[0].tx_bitrates.get("c"), Some(&1));
        let lines: Vec<RateLine> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].unix, 100);
        assert_eq!(lines[0].rs_fixed_rate.as_deref(), Some("0x15400"));
        assert_eq!(lines[2].tx_bitrate.as_deref(), Some("c"));
    }

    #[test]
    fn a_missing_fixed_rate_file_is_counted_and_the_peer_is_still_logged() {
        let tmp = Scratch::new("missing");
        let mut out: Vec<u8> = Vec::new();
        let mut state = State::default();
        poll(
            &[st("aa:00:00:00:00:09", 1, "a", "b")],
            Some(tmp.path()),
            Some(0x15400),
            &mut out,
            &mut state,
            100,
        );
        let s = state.finish();
        assert_eq!(
            (s.fixed_rate_writes, s.fixed_rate_errors, s.lines),
            (0, 1, 1)
        );
        assert!(s.fixed_rate_last_error.is_some());
    }

    // The driver names a station directory by its MAC, and Windows allows no `:` in a file name.
    #[cfg(not(windows))]
    #[test]
    fn without_a_fixed_rate_nothing_is_written_to_the_driver() {
        let tmp = Scratch::new("none");
        let mac = "aa:00:00:00:00:01";
        let dir = tmp.path().join(mac);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fixed_rate"), "").unwrap();
        let mut out: Vec<u8> = Vec::new();
        let mut state = State::default();
        poll(
            &[st(mac, 5, "a", "b")],
            Some(tmp.path()),
            None,
            &mut out,
            &mut state,
            100,
        );
        assert_eq!(fs::read_to_string(dir.join("fixed_rate")).unwrap(), "");
        assert_eq!(state.finish().fixed_rate_writes, 0);
    }
}

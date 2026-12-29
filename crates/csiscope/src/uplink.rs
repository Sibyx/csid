//! The on-demand stream uplink: send this node's CSI to the lab's NATS server
//! only while somebody listens (monad-knowledge `infra/stream/README.md`).
//!
//! ## Contract
//!
//! - csiscope keeps ONE NATS connection to `stream-nats` on the control host
//!   and subscribes to `demand.<node>`. The lab's demand controller publishes a
//!   lease there while a listener subscribes to `csi.<node>.raw` or
//!   `csi.<node>.summary`.
//! - **No lease, no CSI.** Records are handed to this thread only while a lease
//!   is live, so with nobody listening the uplink costs one atomic load per
//!   record and a heartbeat every few seconds.
//! - **A lease expires on its own** (its `ttl_s`, 15 s from the controller). A
//!   dead controller, control host or tailnet therefore stops the node within
//!   the TTL, without any message reaching it. A dropped connection clears the
//!   lease at once.
//! - **Nothing blocks the ingest thread.** The hand-over is a bounded queue;
//!   when it is full the record is dropped from the uplink and counted. The
//!   console and csid's durable `capture.raw` are unaffected.
//! - **No raw MAC leaves the node.** `src_mac` is replaced by
//!   [`csid::ble::FleetKey::stream_mac`] of the UTC day's fleet key (or a
//!   per-process random key when the key file is unreadable), and the 272-byte
//!   vendor header, which carries the MAC again, is dropped. MACs the operator
//!   lists with `--uplink-clear-mac` (the lab's own injectors) stay in clear.
//!
//! ## Wire
//!
//! | Subject | Payload |
//! |---|---|
//! | `csi.<node>.raw` | one CSIQ live datagram (`CL` v1), MAC pseudonymised |
//! | `csi.<node>.summary` | one JSON object per record |
//! | `stat.<node>` | the heartbeat, every `--uplink-stat-secs` |
//!
//! With `--uplink-ble` the heartbeat also carries, under `ble`, each new live
//! summary of the continuous BLE scan (`csid::ble_live`, one every 10 s): a
//! count, an RSSI median, a rate and a histogram, no address and no
//! pseudonym. It rides on the heartbeat, so it needs no lease, no new subject
//! and no new permission on the server; it is sent once per document and left
//! out when the document is stale.
//!
//! With `--uplink-minutes` the heartbeat carries, under `census_minutes` and
//! `ble_minutes`, each newly closed minute of the frame census and of the BLE
//! scan (`csid::minute_live`): the per-minute counts a live detector reads, by
//! the archive's own definitions. Delivery is at least once: after a reconnect
//! or a restart the minutes still in the files are sent again, so a reader
//! stores them by node, session and minute.
//!
//! The NATS client below speaks the plain text protocol (INFO, CONNECT, SUB,
//! PUB, MSG, PING/PONG) over a blocking `TcpStream`: no TLS, because the path
//! is the tailnet, and no new crate, because csiscope builds as plain Rust.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use csiq::CsiRecord;
use serde_json::json;

use csid::ble::{utc_day, FleetKey, FleetKeyChain};
use csid::ble_live::Summary as BleSummary;
use csid::minute_live::{BleMinute, CensusMinute, Entry};

pub const RAW: u8 = 0b01;
pub const SUMMARY: u8 = 0b10;
const STREAMS: [(u8, &str); 2] = [(RAW, "raw"), (SUMMARY, "summary")];
/// Amplitude groups per chain in a summary record.
pub const AMP_GROUPS: usize = 16;

/// Everything the binary passes in.
#[derive(Debug, Clone)]
pub struct Config {
    /// `nats://host:port` or `host:port`.
    pub url: String,
    pub node: String,
    pub user: String,
    pub password: String,
    pub fleet_key: Option<PathBuf>,
    pub clear_macs: Vec<[u8; 6]>,
    pub queue: usize,
    pub stat_every: Duration,
    /// The BLE scan's live summary to carry on the heartbeat (`--uplink-ble`);
    /// `None` leaves the heartbeat as it was.
    pub ble_live: Option<PathBuf>,
    /// The closed minutes to carry on the heartbeat (`--uplink-minutes`).
    pub minutes: Option<MinutePaths>,
}

/// Where csid writes the closed minutes.
#[derive(Debug, Clone)]
pub struct MinutePaths {
    pub census: PathBuf,
    pub ble: PathBuf,
}

/// What the ingest thread and the publisher share.
pub struct Tap {
    /// Bit mask of streams with a live lease AND a live connection. The ingest
    /// thread reads only this before deciding to hand a record over.
    mask: AtomicU8,
    tx: SyncSender<Item>,
    records_seen: AtomicU64,
    seq_gaps: AtomicU64,
    newest_record_ns: AtomicU64,
    session_uid: AtomicU64,
    dropped: [AtomicU64; 2],
    sent_records: [AtomicU64; 2],
    sent_bytes: [AtomicU64; 2],
}

struct Item {
    session_uid: u64,
    seq: u32,
    rec: Arc<CsiRecord>,
}

static TAP: OnceLock<Arc<Tap>> = OnceLock::new();

fn idx(bit: u8) -> usize {
    if bit == RAW {
        0
    } else {
        1
    }
}

fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Called by the ingest thread for every decoded record. Cheap when no lease
/// is live: counters and one atomic load.
pub fn offer(session_uid: u64, seq: u32, gap: u64, rec: &Arc<CsiRecord>) {
    let Some(tap) = TAP.get() else { return };
    tap.records_seen.fetch_add(1, Ordering::Relaxed);
    if gap > 0 {
        tap.seq_gaps.fetch_add(gap, Ordering::Relaxed);
    }
    tap.newest_record_ns.store(now_unix_ns(), Ordering::Relaxed);
    tap.session_uid.store(session_uid, Ordering::Relaxed);
    let mask = tap.mask.load(Ordering::Relaxed);
    if mask == 0 {
        return;
    }
    let item = Item {
        session_uid,
        seq,
        rec: Arc::clone(rec),
    };
    if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = tap.tx.try_send(item) {
        for (bit, _) in STREAMS {
            if mask & bit != 0 {
                tap.dropped[idx(bit)].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Start the uplink thread. Returns at once; connection failures are retried
/// with backoff in the background and never stop the console.
pub fn spawn(cfg: Config) -> Result<()> {
    let (tx, rx) = sync_channel(cfg.queue.max(16));
    let tap = Arc::new(Tap {
        mask: AtomicU8::new(0),
        tx,
        records_seen: AtomicU64::new(0),
        seq_gaps: AtomicU64::new(0),
        newest_record_ns: AtomicU64::new(0),
        session_uid: AtomicU64::new(0),
        dropped: [AtomicU64::new(0), AtomicU64::new(0)],
        sent_records: [AtomicU64::new(0), AtomicU64::new(0)],
        sent_bytes: [AtomicU64::new(0), AtomicU64::new(0)],
    });
    if TAP.set(Arc::clone(&tap)).is_err() {
        bail!("the stream uplink is already running");
    }
    let pseudo = Pseudonymiser::new(cfg.fleet_key.as_deref(), cfg.clear_macs.clone());
    tracing::info!(url = %cfg.url, node = %cfg.node, key = pseudo.describe(), "stream uplink enabled");
    std::thread::Builder::new()
        .name("csiscope-uplink".into())
        .spawn(move || run(cfg, tap, rx, pseudo))
        .context("spawning the uplink thread")?;
    Ok(())
}

// ── leases ──────────────────────────────────────────────────────────────────

/// When each stream's lease ends. `None`: no lease.
#[derive(Debug, Default, Clone)]
pub struct Leases {
    until: [Option<Instant>; 2],
}

impl Leases {
    /// Apply one `demand.<node>` message. Streams it does not name end now.
    pub fn apply(&mut self, payload: &[u8], now: Instant) -> Result<()> {
        let v: serde_json::Value = serde_json::from_slice(payload).context("lease is not JSON")?;
        let ttl = v["ttl_s"].as_f64().context("lease without ttl_s")?;
        let streams = v["streams"].as_array().context("lease without streams")?;
        let mut next: [Option<Instant>; 2] = [None, None];
        let until = now + Duration::from_secs_f64(ttl.clamp(0.0, 300.0));
        for s in streams {
            match s.as_str() {
                Some("raw") => next[0] = Some(until),
                Some("summary") => next[1] = Some(until),
                _ => {} // a stream this build does not know: ignored, never guessed
            }
        }
        self.until = next;
        Ok(())
    }

    pub fn mask(&self, now: Instant) -> u8 {
        let mut m = 0;
        for (bit, _) in STREAMS {
            if matches!(self.until[idx(bit)], Some(t) if t > now) {
                m |= bit;
            }
        }
        m
    }

    pub fn clear(&mut self) {
        self.until = [None, None];
    }
}

// ── pseudonyms and payloads ─────────────────────────────────────────────────

/// Replaces `src_mac` before a record leaves the node.
pub struct Pseudonymiser {
    chain: Option<FleetKeyChain>,
    /// Used when the fleet key cannot be read: unlinkable across nodes and
    /// across restarts, still never the raw address.
    fallback: FleetKey,
    clear: Vec<[u8; 6]>,
    day: u64,
    key: Option<FleetKey>,
}

impl Pseudonymiser {
    pub fn new(path: Option<&std::path::Path>, clear: Vec<[u8; 6]>) -> Self {
        let chain = path.and_then(|p| match FleetKeyChain::load(p) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "stream uplink: no fleet key, MAC pseudonyms are per process");
                None
            }
        });
        Pseudonymiser {
            chain,
            fallback: random_key(),
            clear,
            day: u64::MAX,
            key: None,
        }
    }

    /// For tests: a chain held in memory.
    pub fn with_chain(chain: FleetKeyChain, clear: Vec<[u8; 6]>) -> Self {
        Pseudonymiser {
            chain: Some(chain),
            fallback: random_key(),
            clear,
            day: u64::MAX,
            key: None,
        }
    }

    fn describe(&self) -> &'static str {
        if self.chain.is_some() {
            "fleet day key"
        } else {
            "per-process random key"
        }
    }

    pub fn map(&mut self, mac: [u8; 6], unix_ns: u64) -> [u8; 6] {
        if self.clear.contains(&mac) {
            return mac;
        }
        let day = utc_day(unix_ns);
        if day != self.day {
            self.day = day;
            // A day before the chain's (a node that booted in the past) has no
            // key: the per-process key covers it rather than a guessed one.
            self.key = self
                .chain
                .as_mut()
                .and_then(|c| c.key_for_day_in_memory(day));
        }
        self.key
            .as_ref()
            .unwrap_or(&self.fallback)
            .stream_mac(day, mac)
    }
}

fn random_key() -> FleetKey {
    use std::hash::{BuildHasher, RandomState};
    let mut bytes = [0u8; 32];
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        chunk.copy_from_slice(&RandomState::new().hash_one(i).to_le_bytes());
    }
    FleetKey::from_bytes(bytes)
}

fn mac_text(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The CSIQ live datagram as published: MAC pseudonymised, vendor header dropped.
pub fn raw_payload(
    session_uid: u64,
    seq: u32,
    rec: &CsiRecord,
    pseudo: &mut Pseudonymiser,
) -> Vec<u8> {
    let mut out = rec.clone();
    out.src_mac = pseudo.map(rec.src_mac, rec.unix_ts_ns);
    out.vendor_hdr = None;
    csiq::live::encode(session_uid, seq, &out)
}

/// The summary record: enough to see and label the channel. About 0.8 KiB
/// whatever the width, so it is SMALLER than raw only on wide channels (a
/// 996-tone 2x2 record is ~16 KiB raw) and larger than a 56-tone raw record
/// (582 B measured 2026-12-03). Its point is readability, not bandwidth.
pub fn summary_payload(
    node: &str,
    session_uid: u64,
    seq: u32,
    rec: &CsiRecord,
    pseudo: &mut Pseudonymiser,
) -> Vec<u8> {
    let chains = (rec.nrx as usize * rec.ntx as usize).min(4);
    let mut amp = Vec::with_capacity(chains);
    for c in 0..chains {
        let Some(h) = rec.chain(c) else { break };
        let n = h.len();
        let groups = AMP_GROUPS.min(n.max(1));
        let mut row = Vec::with_capacity(groups);
        for g in 0..groups {
            let (a, b) = (
                g * n / groups,
                ((g + 1) * n / groups).max(g * n / groups + 1).min(n),
            );
            let mean = h[a..b]
                .iter()
                .map(|(re, im)| (re * re + im * im).sqrt())
                .sum::<f32>()
                / (b - a) as f32;
            row.push((mean * 10.0).round() / 10.0);
        }
        amp.push(row);
    }
    let v = json!({
        "node": node,
        "session_uid": session_uid,
        "seq": seq,
        "unix_ts_ns": rec.unix_ts_ns,
        "ftm": rec.ftm,
        "channel": rec.channel,
        "width": rec.width,
        "src": mac_text(pseudo.map(rec.src_mac, rec.unix_ts_ns)),
        "rssi": rec.rssi,
        "nrx": rec.nrx,
        "ntx": rec.ntx,
        "ntone": rec.ntone,
        "mcs": rec.phy.as_ref().map(|p| p.mcs),
        "loopback": rec.is_own_transmission(),
        "amp": amp,
    });
    serde_json::to_vec(&v).unwrap_or_default()
}

/// The BLE document this heartbeat should carry: the newest one, when it is
/// not stale and was not sent before. `last_sent` is the `unix_s` of the
/// document the previous heartbeats carried.
pub fn ble_to_send(doc: Option<BleSummary>, now_unix_s: u64, last_sent: u64) -> Option<BleSummary> {
    let doc = doc?;
    let fresh = now_unix_s.saturating_sub(doc.unix_s) <= crate::blefile::STALE_AFTER_S;
    (fresh && doc.unix_s != last_sent).then_some(doc)
}

/// A minute that started longer ago than this is not sent: it is what a
/// stopped capture left behind, not news.
pub const MINUTE_STALE_S: u64 = 600;

/// The entries of `minutes` to send now: fresh and not sent on this
/// connection. `sent` keeps only what the file still holds.
pub fn minutes_to_send<T: Entry>(minutes: Vec<T>, now_unix_s: u64, sent: &mut Vec<T>) -> Vec<T> {
    let new = minutes
        .iter()
        .filter(|m| now_unix_s.saturating_sub(m.minute_unix()) <= MINUTE_STALE_S)
        .filter(|m| !sent.contains(m))
        .cloned()
        .collect();
    *sent = minutes;
    new
}

/// What one heartbeat carries besides the counters.
#[derive(Debug, Default)]
struct Extras {
    ble: Option<BleSummary>,
    census_minutes: Vec<CensusMinute>,
    ble_minutes: Vec<BleMinute>,
}

fn stat_payload(tap: &Tap, mask: u8, extras: &Extras) -> Vec<u8> {
    let newest = tap.newest_record_ns.load(Ordering::Relaxed);
    let age = (newest > 0).then(|| (now_unix_ns().saturating_sub(newest)) as f64 / 1e9);
    let per = |a: &[AtomicU64; 2]| json!({"raw": a[0].load(Ordering::Relaxed), "summary": a[1].load(Ordering::Relaxed)});
    let lease: Vec<&str> = STREAMS
        .iter()
        .filter(|(b, _)| mask & b != 0)
        .map(|(_, n)| *n)
        .collect();
    let mut v = json!({
        "records_seen": tap.records_seen.load(Ordering::Relaxed),
        "seq_gaps": tap.seq_gaps.load(Ordering::Relaxed),
        "newest_record_age_s": age.map(|a| (a * 1000.0).round() / 1000.0),
        "sent_records": per(&tap.sent_records),
        "sent_bytes": per(&tap.sent_bytes),
        "dropped": per(&tap.dropped),
        "lease": lease,
        "session_uid": tap.session_uid.load(Ordering::Relaxed),
    });
    if let Some(doc) = &extras.ble {
        v["ble"] = serde_json::to_value(doc).unwrap_or_default();
    }
    if !extras.census_minutes.is_empty() {
        v["census_minutes"] = serde_json::to_value(&extras.census_minutes).unwrap_or_default();
    }
    if !extras.ble_minutes.is_empty() {
        v["ble_minutes"] = serde_json::to_value(&extras.ble_minutes).unwrap_or_default();
    }
    serde_json::to_vec(&v).unwrap_or_default()
}

// ── the NATS client ─────────────────────────────────────────────────────────

/// One server message the reader cares about.
#[derive(Debug, PartialEq, Eq)]
pub enum Inbound {
    Msg { subject: String, payload: Vec<u8> },
    Ping,
    Err(String),
    Other,
}

/// Read one protocol message. `Ok(None)` is end of stream.
pub fn read_inbound(r: &mut impl BufRead) -> Result<Option<Inbound>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let line = line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split_whitespace();
    let op = parts.next().unwrap_or("").to_ascii_uppercase();
    Ok(Some(match op.as_str() {
        "MSG" => {
            // MSG <subject> <sid> [reply-to] <#bytes>
            let fields: Vec<&str> = parts.collect();
            let (subject, n) = match fields.as_slice() {
                [s, _sid, n] | [s, _sid, _, n] => {
                    (s.to_string(), n.parse::<usize>().context("MSG size")?)
                }
                _ => bail!("malformed MSG line: {line}"),
            };
            anyhow::ensure!(n <= 4 * 1024 * 1024, "MSG of {n} bytes refused");
            let mut buf = vec![0u8; n + 2];
            r.read_exact(&mut buf)?;
            buf.truncate(n);
            Inbound::Msg {
                subject,
                payload: buf,
            }
        }
        "PING" => Inbound::Ping,
        "-ERR" => Inbound::Err(line.to_string()),
        _ => Inbound::Other, // INFO, +OK, PONG
    }))
}

fn host_port(url: &str) -> &str {
    url.strip_prefix("nats://")
        .unwrap_or(url)
        .trim_end_matches('/')
}

/// Connect, authenticate and subscribe to the node's demand subject. Returns
/// the writer half and a reader positioned after the handshake.
pub fn connect(cfg: &Config) -> Result<(TcpStream, BufReader<TcpStream>)> {
    let addr = host_port(&cfg.url)
        .to_socket_addrs()
        .with_context(|| format!("resolving {}", cfg.url))?
        .next()
        .with_context(|| format!("{} resolves to nothing", cfg.url))?;
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .with_context(|| format!("connecting to {addr}"))?;
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    // A stalled uplink (wlan0 roaming, eduroam dropping) must not wedge the
    // publisher inside write_all while it holds the writer lock: the reader's
    // PONG waits on that lock and the lease mask is not recomputed meanwhile.
    // 5 s, then the write fails, the connection is dropped, the lease cleared.
    // The socket is shared with the reader's clone, so this covers both.
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    match read_inbound(&mut reader)? {
        Some(Inbound::Other) => {} // INFO
        other => bail!("expected INFO from the server, got {other:?}"),
    }
    let connect = json!({
        "verbose": false, "pedantic": false, "tls_required": false,
        "user": cfg.user, "pass": cfg.password,
        "name": format!("csiscope/{}", cfg.node), "lang": "rust", "version": env!("CARGO_PKG_VERSION"),
        "protocol": 1, "headers": false,
    });
    write!(
        writer,
        "CONNECT {connect}\r\nSUB demand.{} 1\r\nPING\r\n",
        cfg.node
    )?;
    writer.flush()?;
    loop {
        match read_inbound(&mut reader)? {
            None => bail!("the server closed the connection during the handshake"),
            Some(Inbound::Err(e)) => bail!("the server refused us: {e}"),
            Some(Inbound::Ping) => write!(writer, "PONG\r\n")?,
            Some(Inbound::Msg { .. }) => {} // a lease cannot arrive before PONG; ignore if it does
            Some(Inbound::Other) => break,  // PONG (or +OK) ends the handshake
        }
    }
    // The reader thread blocks on reads from now on. Every heartbeat asks the
    // server for a PONG (see [`heartbeat`]), so a 75 s silence is a dead
    // connection.
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(75)))?;
    Ok((writer, reader))
}

fn publish(w: &mut impl Write, subject: &str, payload: &[u8]) -> std::io::Result<()> {
    write!(w, "PUB {subject} {}\r\n", payload.len())?;
    w.write_all(payload)?;
    w.write_all(b"\r\n")
}

/// One heartbeat: the `stat.<node>` message and a client PING. The PING is what
/// keeps the read side alive. The server does not ping a client that publishes,
/// so without it an idle uplink reads nothing, runs into the read timeout and
/// reconnects (every ~82 s on the fleet, 2026-12-06 to 2026-12-29).
fn heartbeat(w: &mut impl Write, subject: &str, payload: &[u8]) -> std::io::Result<()> {
    publish(w, subject, payload)?;
    w.write_all(b"PING\r\n")
}

// ── the thread ──────────────────────────────────────────────────────────────

fn run(cfg: Config, tap: Arc<Tap>, rx: Receiver<Item>, mut pseudo: Pseudonymiser) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match connect(&cfg) {
            Ok((writer, reader)) => {
                tracing::info!(url = %cfg.url, "stream uplink connected");
                backoff = Duration::from_secs(1);
                if let Err(e) = serve(&cfg, &tap, &rx, &mut pseudo, writer, reader) {
                    tracing::warn!(error = %format!("{e:#}"), "stream uplink connection lost");
                }
            }
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), retry_s = backoff.as_secs(), "stream uplink cannot connect")
            }
        }
        // Whatever happened, nothing is leased until a new lease arrives.
        tap.mask.store(0, Ordering::Relaxed);
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

fn serve(
    cfg: &Config,
    tap: &Tap,
    rx: &Receiver<Item>,
    pseudo: &mut Pseudonymiser,
    writer: TcpStream,
    mut reader: BufReader<TcpStream>,
) -> Result<()> {
    let leases = Arc::new(Mutex::new(Leases::default()));
    let dead = Arc::new(AtomicBool::new(false));
    let writer = Arc::new(Mutex::new(std::io::BufWriter::new(writer)));
    let demand = format!("demand.{}", cfg.node);

    let reader_thread = {
        let (leases, dead, writer, demand) = (
            Arc::clone(&leases),
            Arc::clone(&dead),
            Arc::clone(&writer),
            demand.clone(),
        );
        std::thread::Builder::new().name("csiscope-uplink-rx".into()).spawn(move || {
            let result: Result<()> = (|| loop {
                match read_inbound(&mut reader)? {
                    None => bail!("the server closed the connection"),
                    Some(Inbound::Ping) => {
                        let mut w = writer.lock().expect("uplink writer poisoned");
                        w.write_all(b"PONG\r\n")?;
                        w.flush()?;
                    }
                    Some(Inbound::Msg { subject, payload }) if subject == demand => {
                        let mut l = leases.lock().expect("uplink leases poisoned");
                        if let Err(e) = l.apply(&payload, Instant::now()) {
                            tracing::warn!(error = %e, "stream uplink: unreadable lease ignored");
                        }
                    }
                    Some(Inbound::Err(e)) => tracing::warn!(error = %e, "stream uplink: server error"),
                    Some(_) => {}
                }
            })();
            if let Err(e) = result {
                tracing::debug!(error = %format!("{e:#}"), "uplink reader stopped");
            }
            dead.store(true, Ordering::Relaxed);
        })?
    };

    let mut last_stat = Instant::now() - cfg.stat_every;
    let mut last_mask = 0u8;
    let mut last_ble = 0u64;
    let (mut sent_census, mut sent_ble) = (Vec::new(), Vec::new());
    let outcome: Result<()> = (|| loop {
        if dead.load(Ordering::Relaxed) {
            bail!("the reader stopped");
        }
        let now = Instant::now();
        let mask = leases.lock().expect("uplink leases poisoned").mask(now);
        tap.mask.store(mask, Ordering::Relaxed);
        if mask != last_mask {
            tracing::info!(
                raw = mask & RAW != 0,
                summary = mask & SUMMARY != 0,
                "stream uplink lease"
            );
            last_mask = mask;
        }
        if now.duration_since(last_stat) >= cfg.stat_every {
            last_stat = now;
            let now_unix_s = now_unix_ns() / 1_000_000_000;
            let mut extras = Extras {
                ble: cfg
                    .ble_live
                    .as_deref()
                    .and_then(|path| ble_to_send(crate::blefile::read(path), now_unix_s, last_ble)),
                ..Default::default()
            };
            if let Some(doc) = &extras.ble {
                last_ble = doc.unix_s;
            }
            if let Some(p) = &cfg.minutes {
                extras.census_minutes = minutes_to_send(
                    csid::minute_live::read(&p.census),
                    now_unix_s,
                    &mut sent_census,
                );
                extras.ble_minutes =
                    minutes_to_send(csid::minute_live::read(&p.ble), now_unix_s, &mut sent_ble);
            }
            let mut w = writer.lock().expect("uplink writer poisoned");
            heartbeat(
                &mut *w,
                &format!("stat.{}", cfg.node),
                &stat_payload(tap, mask, &extras),
            )?;
            w.flush()?;
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(item) => {
                let mut w = writer.lock().expect("uplink writer poisoned");
                let mut next = Some(item);
                // Drain what is queued under one lock and one flush.
                while let Some(item) = next.take() {
                    for (bit, name) in STREAMS {
                        if mask & bit == 0 {
                            continue;
                        }
                        let body = if bit == RAW {
                            raw_payload(item.session_uid, item.seq, &item.rec, pseudo)
                        } else {
                            summary_payload(
                                &cfg.node,
                                item.session_uid,
                                item.seq,
                                &item.rec,
                                pseudo,
                            )
                        };
                        publish(&mut *w, &format!("csi.{}.{name}", cfg.node), &body)?;
                        tap.sent_records[idx(bit)].fetch_add(1, Ordering::Relaxed);
                        tap.sent_bytes[idx(bit)].fetch_add(body.len() as u64, Ordering::Relaxed);
                    }
                    next = rx.try_recv().ok();
                }
                w.flush()?;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the ingest side is gone"),
        }
    })();
    // Close the socket so the reader thread wakes and exits.
    if let Ok(w) = writer.lock() {
        let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
    }
    let _ = reader_thread.join();
    leases.lock().map(|mut l| l.clear()).ok();
    outcome
}

/// `aa:bb:cc:dd:ee:ff` -> bytes, for `--uplink-clear-mac`.
pub fn parse_mac(s: &str) -> Result<[u8; 6]> {
    let parts: Vec<&str> = s.split([':', '-']).collect();
    anyhow::ensure!(parts.len() == 6, "a MAC has six octets: {s}");
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        out[i] = u8::from_str_radix(p, 16).with_context(|| format!("not a MAC: {s}"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use csiq::Width;
    use std::io::Cursor;

    fn record() -> CsiRecord {
        let ntone = 52u16;
        CsiRecord {
            ftm: 1,
            us: 2,
            unix_ts_ns: 1_796_300_000_000_000_000,
            rnf: 0,
            phy: None,
            bw_antsel: None,
            mono_us: Some(5),
            vendor_hdr: Some(vec![0xaa; 272]),
            radio: Default::default(),
            tones: None,
            node: Default::default(),
            sensing: None,
            seq: 7,
            nrx: 2,
            ntx: 1,
            ntone,
            rssi: vec![-40, -42],
            src_mac: [0x3c, 0x22, 0xfb, 0x01, 0x02, 0x03],
            channel: 11,
            width: Width::from_code(20),
            iq: (0..(2 * ntone as i32 * 2))
                .map(|i| (i % 7) as i16)
                .collect(),
        }
    }

    /// A chain seeded on the record's own UTC day, as every node holds it.
    fn pseudo() -> Pseudonymiser {
        let day = utc_day(record().unix_ts_ns);
        Pseudonymiser::with_chain(
            FleetKeyChain::in_memory(day, FleetKey::from_bytes([7; 32])),
            vec![],
        )
    }

    #[test]
    fn a_day_the_chain_cannot_reach_falls_back_to_the_process_key() {
        let rec = record();
        // A chain 400 days behind the record: past MAX_RATCHET_DAYS, so no key.
        let far = utc_day(rec.unix_ts_ns) - 400;
        let mut a = Pseudonymiser::with_chain(
            FleetKeyChain::in_memory(far, FleetKey::from_bytes([7; 32])),
            vec![],
        );
        let mut b = Pseudonymiser::with_chain(
            FleetKeyChain::in_memory(far, FleetKey::from_bytes([7; 32])),
            vec![],
        );
        let (x, y) = (
            a.map(rec.src_mac, rec.unix_ts_ns),
            b.map(rec.src_mac, rec.unix_ts_ns),
        );
        assert_ne!(x, rec.src_mac);
        assert_ne!(x, y, "per-process keys do not link across processes");
    }

    #[test]
    fn a_lease_lives_for_its_ttl_and_names_its_streams() {
        let t0 = Instant::now();
        let mut l = Leases::default();
        l.apply(
            br#"{"node":"m","streams":["raw","summary"],"ttl_s":15,"issued_unix_ms":0}"#,
            t0,
        )
        .unwrap();
        assert_eq!(l.mask(t0), RAW | SUMMARY);
        assert_eq!(
            l.mask(t0 + Duration::from_secs(16)),
            0,
            "expired without any message"
        );
        l.apply(
            br#"{"node":"m","streams":["summary","video"],"ttl_s":15,"issued_unix_ms":0}"#,
            t0,
        )
        .unwrap();
        assert_eq!(
            l.mask(t0),
            SUMMARY,
            "unnamed streams end, unknown ones are ignored"
        );
        l.apply(
            br#"{"node":"m","streams":[],"ttl_s":0,"issued_unix_ms":0}"#,
            t0,
        )
        .unwrap();
        assert_eq!(l.mask(t0), 0, "an empty lease stops at once");
        assert!(l.apply(b"nonsense", t0).is_err());
    }

    #[test]
    fn the_raw_payload_carries_no_mac_and_no_vendor_header() {
        let rec = record();
        let mut p = pseudo();
        let bytes = raw_payload(9, 3, &rec, &mut p);
        let dg = csiq::live::decode(&bytes).unwrap();
        assert_eq!((dg.session_uid, dg.seq), (9, 3));
        assert_ne!(dg.record.src_mac, rec.src_mac);
        assert_eq!(dg.record.src_mac[0] & 0x03, 0x02);
        assert!(dg.record.vendor_hdr.is_none());
        assert!(
            !bytes.windows(6).any(|w| w == rec.src_mac),
            "the raw MAC appears nowhere in the datagram"
        );
        assert_eq!(dg.record.iq, rec.iq, "the CSI itself is untouched");
    }

    #[test]
    fn clear_macs_stay_and_pseudonyms_are_stable_within_a_day() {
        let rec = record();
        let mut p = Pseudonymiser::with_chain(
            FleetKeyChain::in_memory(0, FleetKey::from_bytes([7; 32])),
            vec![rec.src_mac],
        );
        assert_eq!(p.map(rec.src_mac, rec.unix_ts_ns), rec.src_mac);
        let mut q = pseudo();
        let a = q.map([1, 2, 3, 4, 5, 6], rec.unix_ts_ns);
        assert_eq!(a, q.map([1, 2, 3, 4, 5, 6], rec.unix_ts_ns + 1_000_000_000));
        let mut other_node = pseudo();
        assert_eq!(
            a,
            other_node.map([1, 2, 3, 4, 5, 6], rec.unix_ts_ns),
            "same key, same pseudonym on every node"
        );
    }

    #[test]
    fn the_summary_is_small_and_readable() {
        let rec = record();
        let body = summary_payload("monad03", 9, 3, &rec, &mut pseudo());
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["node"], "monad03");
        assert_eq!(v["amp"].as_array().unwrap().len(), 2);
        assert_eq!(v["amp"][0].as_array().unwrap().len(), AMP_GROUPS);
        assert_ne!(v["src"], "3c:22:fb:01:02:03");
        assert!(body.len() < 1024, "summary is {} bytes", body.len());
    }

    #[test]
    fn the_protocol_reader_parses_msg_ping_and_err() {
        let wire = b"INFO {}\r\nMSG demand.m 1 5\r\nhello\r\nMSG csi.m.raw 2 _INBOX.x 2\r\nhi\r\nPING\r\n-ERR 'Authorization Violation'\r\n";
        let mut r = Cursor::new(&wire[..]);
        assert_eq!(read_inbound(&mut r).unwrap(), Some(Inbound::Other));
        assert_eq!(
            read_inbound(&mut r).unwrap(),
            Some(Inbound::Msg {
                subject: "demand.m".into(),
                payload: b"hello".to_vec()
            })
        );
        assert_eq!(
            read_inbound(&mut r).unwrap(),
            Some(Inbound::Msg {
                subject: "csi.m.raw".into(),
                payload: b"hi".to_vec()
            })
        );
        assert_eq!(read_inbound(&mut r).unwrap(), Some(Inbound::Ping));
        assert!(matches!(
            read_inbound(&mut r).unwrap(),
            Some(Inbound::Err(_))
        ));
        assert_eq!(read_inbound(&mut r).unwrap(), None);
    }

    #[test]
    fn parse_mac_accepts_colons_and_dashes() {
        assert_eq!(
            parse_mac("3c:22:fb:01:02:0a").unwrap(),
            [0x3c, 0x22, 0xfb, 1, 2, 10]
        );
        assert_eq!(
            parse_mac("3C-22-FB-01-02-0A").unwrap(),
            [0x3c, 0x22, 0xfb, 1, 2, 10]
        );
        assert!(parse_mac("3c:22:fb").is_err());
    }

    fn ble_doc(unix_s: u64) -> BleSummary {
        BleSummary {
            schema: csid::ble_live::SCHEMA.into(),
            unix_s,
            interval_s: 10.0,
            devices: 23,
            rssi_median_dbm: Some(-71.0),
            rate_hz: 41.5,
            hist_lo_dbm: -100,
            hist_step_db: 5,
            hist: vec![0, 2, 9, 8, 4],
        }
    }

    fn tap() -> Tap {
        let (tx, _rx) = sync_channel(1);
        Tap {
            mask: AtomicU8::new(0),
            tx,
            records_seen: AtomicU64::new(12),
            seq_gaps: AtomicU64::new(0),
            newest_record_ns: AtomicU64::new(0),
            session_uid: AtomicU64::new(0),
            dropped: [AtomicU64::new(0), AtomicU64::new(0)],
            sent_records: [AtomicU64::new(0), AtomicU64::new(0)],
            sent_bytes: [AtomicU64::new(0), AtomicU64::new(0)],
        }
    }

    /// NATS does not ping a client that publishes. The server here never pings
    /// either; it only answers. The uplink must outlive its own read timeout.
    #[test]
    fn an_idle_uplink_outlives_the_read_timeout_without_a_server_ping() {
        const READ_TIMEOUT: Duration = Duration::from_millis(1000);
        const SERVED: Duration = Duration::from_millis(3000);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let (t0, mut seen, mut buf) = (Instant::now(), Vec::new(), [0u8; 4096]);
            let mut answered = 0;
            while t0.elapsed() < SERVED {
                match std::io::Read::read(&mut s, &mut buf) {
                    Ok(0) => break, // the client gave up
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                    Err(_) => continue,
                }
                let pings = seen.windows(8).filter(|w| w == b"\r\nPING\r\n").count();
                for _ in answered..pings {
                    s.write_all(b"PONG\r\n").unwrap();
                }
                answered = pings;
            }
            (t0.elapsed(), answered)
        });

        let writer = TcpStream::connect(addr).unwrap();
        let reader = BufReader::new(writer.try_clone().unwrap());
        writer.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        let cfg = Config {
            url: addr.to_string(),
            node: "m".into(),
            user: String::new(),
            password: String::new(),
            fleet_key: None,
            clear_macs: vec![],
            queue: 16,
            stat_every: Duration::from_millis(200),
            ble_live: None,
            minutes: None,
        };
        let (_tx, rx) = sync_channel(1);
        let end = serve(&cfg, &tap(), &rx, &mut pseudo(), writer, reader);
        assert!(end.is_err(), "it ends when the server closes");
        let (lived, answered) = server.join().unwrap();
        assert!(lived >= SERVED, "the uplink gave up after {lived:?}");
        assert!(answered >= 3, "{answered} PINGs");
    }

    #[test]
    fn a_new_fresh_ble_document_is_sent_once() {
        let now = 1_797_600_000;
        assert_eq!(ble_to_send(None, now, 0), None);
        let doc = ble_doc(now - 3);
        assert_eq!(ble_to_send(Some(doc.clone()), now, 0), Some(doc.clone()));
        // The same document at the next heartbeat: already sent.
        assert_eq!(ble_to_send(Some(doc.clone()), now + 5, doc.unix_s), None);
        // The scan stopped and left its last document behind.
        let old = ble_doc(now - crate::blefile::STALE_AFTER_S - 1);
        assert_eq!(ble_to_send(Some(old), now, 0), None);
        // A clock that puts the document in the future is not stale.
        assert!(ble_to_send(Some(ble_doc(now + 2)), now, 0).is_some());
    }

    fn ble_minute(minute_unix: u64, devices: u64) -> BleMinute {
        BleMinute {
            minute_unix,
            session_id: "s".into(),
            devices,
            near: 1,
        }
    }

    #[test]
    fn each_closed_minute_is_sent_once_per_connection() {
        let t = 1_797_600_000;
        let mut sent = Vec::new();
        let (a, b) = (ble_minute(t, 5), ble_minute(t + 60, 6));
        assert_eq!(
            minutes_to_send(vec![a.clone()], t + 65, &mut sent),
            vec![a.clone()]
        );
        assert!(minutes_to_send(vec![a.clone()], t + 70, &mut sent).is_empty());
        // Two sessions can close the same minute: both go out.
        let a2 = ble_minute(t, 2);
        assert_eq!(
            minutes_to_send(vec![a.clone(), a2.clone(), b.clone()], t + 125, &mut sent),
            vec![a2, b.clone()]
        );
        // What a stopped capture left behind is not sent.
        assert!(minutes_to_send(vec![a, b], t + 3600, &mut Vec::new()).is_empty());
    }

    #[test]
    fn the_heartbeat_carries_the_minutes() {
        let extras = Extras {
            ble_minutes: vec![ble_minute(1_797_600_000, 5)],
            ..Default::default()
        };
        let v: serde_json::Value =
            serde_json::from_slice(&stat_payload(&tap(), 0, &extras)).unwrap();
        assert_eq!(v["ble_minutes"][0]["devices"], 5);
        assert!(v.get("census_minutes").is_none());
    }

    #[test]
    fn the_heartbeat_carries_ble_only_when_given() {
        let tap = tap();
        let plain: serde_json::Value =
            serde_json::from_slice(&stat_payload(&tap, 0, &Extras::default())).unwrap();
        assert_eq!(plain["records_seen"], 12);
        for key in ["ble", "census_minutes", "ble_minutes"] {
            assert!(plain.get(key).is_none(), "no {key} key without a document");
        }

        let doc = ble_doc(1_797_600_000);
        let extras = Extras {
            ble: Some(doc.clone()),
            ..Default::default()
        };
        let with: serde_json::Value =
            serde_json::from_slice(&stat_payload(&tap, SUMMARY, &extras)).unwrap();
        assert_eq!(with["records_seen"], 12);
        assert_eq!(with["lease"], json!(["summary"]));
        let back: BleSummary = serde_json::from_value(with["ble"].clone()).unwrap();
        assert_eq!(back, doc);
        // No identifier can ride along: the document has none to give.
        let text = with["ble"].to_string();
        for banned in ["mac", "addr", "pseudonym", "vendor"] {
            assert!(!text.contains(banned), "{banned} in {text}");
        }
    }
}

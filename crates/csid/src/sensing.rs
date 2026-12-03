//! 802.11bf-shaped sensing over an associated link (`[sensing]`, csid 0.5.0).
//!
//! IEEE 802.11bf (WLAN sensing) splits a measurement into a setup, paced
//! measurement instances and a termination. Each setup has an ID, each
//! instance has an ID, and one station is the *initiator*, the other the
//! *responder*. In a non-trigger-based instance the initiator sounds the
//! responder (SI2SR) and the responder sounds back (SR2SI). The vocabulary
//! here is the one of Ropitault et al., IEEE Communications Standards Magazine
//! 2024 ("measurement setup ID", "measurement instance ID").
//!
//! # What this is not
//!
//! The standard sounds with NDPs announced by an NDPA, SIFS apart, and it
//! carries setup and report in action frames. All of that is firmware work on
//! the AX210 and none of it is reachable from the host. So this module keeps
//! the *structure* — roles, setup ID, instance ID, the two directions, the
//! termination — and moves it one layer up: every message is a UDP datagram on
//! the managed link, and every sounding is an ordinary QoS data frame whose
//! PHY and width the link's rate control picks. Call it 802.11bf-shaped, never
//! compliant.
//!
//! # What it is for: labels
//!
//! A CSI record carries the transmitter's MAC and the host wall clock at
//! delivery (`unix_ts_ns`), but not the frame body: on a WPA2 link the body is
//! encrypted anyway, and only the two endpoints can read it. So each endpoint
//! writes a ledger of every sensing datagram it sends or receives, stamped
//! with host CLOCK_MONOTONIC and the wall clock right after `recv`. At close
//! the session converts each record's wall time to monotonic time through the
//! ledger's own clock pairs ([`WallMap`]) and joins its CSI records from the
//! peer to the received datagrams by time. A record that
//! joins carries the setup ID, the instance ID and the direction. A record
//! from the peer that does not join is the link's other traffic (ARP, EAPOL,
//! management): it is not a sensing measurement, and the label file says so by
//! leaving it out.
//!
//! The join runs on the monotonic clock because the fleet has no RTC and
//! `chrony` steps the wall clock mid-session. The record's own header clock
//! (`mono_us`) is not that clock on a link: see [`WallMap`].
//!
//! # Several stations (0.6.0)
//!
//! With `[sensing].multi_peer = true` a responder (normally the access point)
//! answers a setup from any station on the link, keeps one setup per station
//! ([`PeerState`], keyed by the station's address), answers each on its own
//! address, and labels each station's records against that station's own
//! datagrams. The ledger names the peer of every line (`peer_ip`), so the join
//! never gives one station's record another station's instance.
//!
//! # A responder that leaves (0.6.0)
//!
//! An initiator with `exchange = "both"` hears an SR2SI for every instance it
//! sends. After `[sensing].responder_lost_s` without one it stops sending
//! instances, takes a new setup ID and repeats its setup request until a
//! responder answers. 0.5.0 kept sending instances into a link nobody answered.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{LinkConfig, SensingConfig};
use crate::util;

/// Magic of every sensing datagram. Distinct from the plain link stream's
/// `CSIDLINK`, so the two can never be confused in a capture.
pub const MAGIC: &[u8; 4] = b"CSBF";
/// Wire version of [`Header`].
pub const VERSION: u8 = 1;
/// Bytes of [`Header`] on the wire.
pub const HEADER_LEN: usize = 32;

/// Ledger file in the session root.
pub const LEDGER_NAME: &str = "sensing.csv";
/// The ledger's header. `peer_ip` (0.6.0) is the other end of the line's
/// datagram; a 0.5.0 ledger has no such column and reads as one peer.
pub const LEDGER_HEADER: &str =
    "event,kind,setup_id,instance_id,mono_ns,unix_ns,peer_tx_unix_ns,aux,peer_ip";
/// Label file in the session root.
pub const LABELS_NAME: &str = "sensing-labels.csv";

/// The message kinds of one measurement setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Kind {
    /// Initiator → responder: the operational parameters of a setup.
    SetupRequest = 1,
    /// Responder → initiator: the setup is accepted.
    SetupResponse = 2,
    /// Initiator → responder sounding of one instance.
    Si2Sr = 3,
    /// Responder → initiator sounding of the same instance.
    Sr2Si = 4,
    /// Initiator → responder: the setup ends.
    Termination = 5,
}

impl Kind {
    pub fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            1 => Kind::SetupRequest,
            2 => Kind::SetupResponse,
            3 => Kind::Si2Sr,
            4 => Kind::Sr2Si,
            5 => Kind::Termination,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::SetupRequest => "setup_request",
            Kind::SetupResponse => "setup_response",
            Kind::Si2Sr => "si2sr",
            Kind::Sr2Si => "sr2si",
            Kind::Termination => "termination",
        }
    }

    pub fn from_name(s: &str) -> Option<Kind> {
        [
            Kind::SetupRequest,
            Kind::SetupResponse,
            Kind::Si2Sr,
            Kind::Sr2Si,
            Kind::Termination,
        ]
        .into_iter()
        .find(|k| k.name() == s)
    }
}

/// Which soundings an instance carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exchange {
    /// Initiator → responder only.
    Si2Sr,
    /// Initiator → responder, then responder → initiator.
    Both,
}

impl Exchange {
    pub fn parse(s: &str) -> Option<Exchange> {
        match s {
            "si2sr" => Some(Exchange::Si2Sr),
            "both" => Some(Exchange::Both),
            _ => None,
        }
    }
    fn code(self) -> u8 {
        match self {
            Exchange::Si2Sr => 1,
            Exchange::Both => 2,
        }
    }
    fn from_code(c: u8) -> Option<Exchange> {
        match c {
            1 => Some(Exchange::Si2Sr),
            2 => Some(Exchange::Both),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Exchange::Si2Sr => "si2sr",
            Exchange::Both => "both",
        }
    }
}

/// The 32-byte header every sensing datagram starts with (little-endian).
///
/// | bytes | field |
/// |---|---|
/// | 0..4 | `b"CSBF"` |
/// | 4 | version (1) |
/// | 5 | [`Kind`] |
/// | 6..8 | measurement setup ID |
/// | 8..16 | measurement instance ID (0 for setup and termination) |
/// | 16..24 | sender's wall clock at send, ns since the epoch (informative) |
/// | 24..32 | `aux`: setup parameters ([`SetupParams`]) or, in an SR2SI, the responder's turnaround in ns |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub setup_id: u16,
    pub instance_id: u64,
    pub tx_unix_ns: u64,
    pub aux: u64,
}

impl Header {
    /// Write the header into the first [`HEADER_LEN`] bytes of `buf`.
    pub fn encode_into(&self, buf: &mut [u8]) {
        buf[0..4].copy_from_slice(MAGIC);
        buf[4] = VERSION;
        buf[5] = self.kind as u8;
        buf[6..8].copy_from_slice(&self.setup_id.to_le_bytes());
        buf[8..16].copy_from_slice(&self.instance_id.to_le_bytes());
        buf[16..24].copy_from_slice(&self.tx_unix_ns.to_le_bytes());
        buf[24..32].copy_from_slice(&self.aux.to_le_bytes());
    }

    /// Parse a datagram. `None` for anything that is not a version-1 sensing
    /// datagram, which the receiver ignores.
    pub fn decode(buf: &[u8]) -> Option<Header> {
        if buf.len() < HEADER_LEN || &buf[0..4] != MAGIC || buf[4] != VERSION {
            return None;
        }
        let u64_at = |o: usize| u64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
        Some(Header {
            kind: Kind::from_u8(buf[5])?,
            setup_id: u16::from_le_bytes([buf[6], buf[7]]),
            instance_id: u64_at(8),
            tx_unix_ns: u64_at(16),
            aux: u64_at(24),
        })
    }
}

/// The operational parameters a setup request carries in `aux`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupParams {
    pub rate_hz: u32,
    pub exchange: Exchange,
    pub payload_bytes: u16,
}

impl SetupParams {
    pub fn to_aux(self) -> u64 {
        u64::from(self.rate_hz)
            | (u64::from(self.exchange.code()) << 32)
            | (u64::from(self.payload_bytes) << 40)
    }
    pub fn from_aux(aux: u64) -> Option<SetupParams> {
        Some(SetupParams {
            rate_hz: (aux & 0xffff_ffff) as u32,
            exchange: Exchange::from_code(((aux >> 32) & 0xff) as u8)?,
            payload_bytes: ((aux >> 40) & 0xffff) as u16,
        })
    }
}

/// Host CLOCK_MONOTONIC in nanoseconds: the ledger's clock. It is NOT the
/// clock of a CSI record's `mono_us` (header offset 200), which is a firmware
/// timer: see [`WallMap`].
#[cfg(unix)]
pub fn mono_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid out-pointer; CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// A monotonic clock where libc has no `clock_gettime` (Windows). It counts
/// from the first call, which is all the ledger needs: the join only compares
/// stamps written by this process. Sensing runs on a link, which only Linux
/// captures; this keeps the crate building on the other CI targets.
#[cfg(not(unix))]
pub fn mono_ns() -> u64 {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

// -- setup state -------------------------------------------------------------

const SETUP_NONE: u8 = 0;
const SETUP_ACCEPTED: u8 = 1;
const SETUP_TIMEOUT: u8 = 2;

#[derive(Default)]
struct Counts {
    sent: [AtomicU64; 6],
    received: [AtomicU64; 6],
}

impl Counts {
    fn map(arr: &[AtomicU64; 6]) -> BTreeMap<String, u64> {
        (1..=5u8)
            .filter_map(|i| {
                let n = arr[i as usize].load(Ordering::Relaxed);
                (n > 0).then(|| (Kind::from_u8(i).unwrap().name().to_string(), n))
            })
            .collect()
    }
}

/// One station's setup, as a multi-peer responder holds it.
#[derive(Debug, Clone, Default)]
struct PeerState {
    setup_id: u16,
    exchange: u8,
    rate_hz: u32,
    terminated: bool,
    /// Datagrams received from this station.
    received: u64,
    /// The station's transmitter address, cached once the neighbour table has it.
    mac: Option<[u8; 6]>,
}

struct Shared {
    sock: UdpSocket,
    peer: SocketAddrV4,
    /// Responder only: answer every station (see the module docs).
    multi_peer: bool,
    /// Multi-peer responder: one setup per station address.
    peers: Mutex<BTreeMap<Ipv4Addr, PeerState>>,
    /// Initiator: host monotonic ns of the last SR2SI (0 = none yet).
    last_sr2si_ns: AtomicU64,
    /// Initiator: setups repeated after the responder was taken as gone.
    resetups: AtomicU64,
    /// Initiator: `[sensing].responder_lost_s`, 0 = never give up on a responder.
    responder_lost: Duration,
    ledger: Mutex<BufWriter<File>>,
    counts: Counts,
    setup_state: AtomicU8,
    setup_id: AtomicU16,
    /// Exchange and rate agreed in the setup (the responder learns them).
    exchange: AtomicU8,
    rate_hz: AtomicU64,
    payload_bytes: usize,
    stop: AtomicBool,
    /// Responder: the initiator's termination arrived.
    terminated: AtomicBool,
    role: String,
    peer_ip: Ipv4Addr,
    link_iface: String,
    ledger_path: PathBuf,
    /// The session root: the ledger and the label file live here.
    root_dir: PathBuf,
    /// `[sensing].join_window_us` as configured.
    window_us: u64,
    /// The peer's transmitter address, once the neighbour table holds it.
    peer_mac_cache: Mutex<Option<[u8; 6]>>,
    label: Mutex<LabelState>,
}

impl Shared {
    /// The peer's MAC, read from the neighbour table once and kept: the
    /// table can lose the entry at teardown, before the last file is labelled.
    fn peer_mac(&self) -> Option<[u8; 6]> {
        let mut c = self
            .peer_mac_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if c.is_none() {
            *c = neighbour_mac(&self.peer_ip, &self.link_iface);
        }
        *c
    }

    fn log(&self, event: &str, h: &Header, mono: u64, unix: u64, peer_tx: u64, peer: Ipv4Addr) {
        let mut w = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(
            w,
            "{event},{},{},{},{mono},{unix},{peer_tx},{},{peer}",
            h.kind.name(),
            h.setup_id,
            h.instance_id,
            h.aux
        );
    }

    fn send(&self, h: Header) {
        self.send_to(h, self.peer);
    }

    fn send_to(&self, h: Header, to: SocketAddrV4) {
        let mut buf = vec![0u8; self.payload_bytes.max(HEADER_LEN)];
        let h = Header {
            tx_unix_ns: util::now_unix_ns(),
            ..h
        };
        h.encode_into(&mut buf);
        let ok = self.sock.send_to(&buf, to).is_ok();
        let mono = mono_ns();
        if ok {
            self.counts.sent[h.kind as usize].fetch_add(1, Ordering::Relaxed);
            self.log("tx", &h, mono, h.tx_unix_ns, 0, *to.ip());
        } else {
            self.log("tx_error", &h, mono, h.tx_unix_ns, 0, *to.ip());
        }
    }

    /// Multi-peer responder: the stations that set up, with their MAC resolved
    /// once (the neighbour table can lose an entry at teardown).
    fn resolved_peers(&self) -> Vec<(Ipv4Addr, PeerState)> {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        for (ip, p) in peers.iter_mut() {
            if p.mac.is_none() {
                p.mac = neighbour_mac(ip, &self.link_iface);
            }
        }
        peers.iter().map(|(ip, p)| (*ip, p.clone())).collect()
    }
}

/// A running sensing setup. [`SensingRun::stop`] ends it and returns what the
/// close-time join needs.
pub struct SensingRun {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

/// What a stopped run hands to [`finish`].
pub struct SensingOutcome {
    pub role: String,
    pub setup: String,
    pub setup_id: Option<u16>,
    pub exchange: Option<String>,
    pub rate_hz: u32,
    pub peer_mac: Option<[u8; 6]>,
    pub sent: BTreeMap<String, u64>,
    pub received: BTreeMap<String, u64>,
    pub ledger_path: PathBuf,
    /// Initiator: setups repeated after a lost responder (0.6.0).
    pub resetups: u64,
}

/// Start a sensing setup on the link. The link address must already be up.
pub fn start(
    cfg: &SensingConfig,
    link: &LinkConfig,
    link_iface: &str,
    dir: &Path,
) -> Result<SensingRun> {
    let local: Ipv4Addr = link
        .address
        .split('/')
        .next()
        .unwrap_or_default()
        .parse()
        .context("link.address")?;
    let peer_ip: Ipv4Addr = link.peer.parse().context("link.peer")?;
    let sock = UdpSocket::bind(SocketAddrV4::new(local, cfg.port))
        .with_context(|| format!("binding the sensing socket to {local}:{}", cfg.port))?;
    sock.set_read_timeout(Some(Duration::from_millis(100)))?;

    let ledger_path = dir.join(LEDGER_NAME);
    let mut w = BufWriter::new(
        File::create(&ledger_path)
            .with_context(|| format!("creating {}", ledger_path.display()))?,
    );
    writeln!(w, "{LEDGER_HEADER}")?;

    let initiator = cfg.role == "initiator";
    let exchange = Exchange::parse(&cfg.exchange).unwrap_or(Exchange::Both);
    let shared = Arc::new(Shared {
        sock,
        peer: SocketAddrV4::new(peer_ip, cfg.port),
        multi_peer: cfg.multi_peer && !initiator,
        peers: Mutex::new(BTreeMap::new()),
        last_sr2si_ns: AtomicU64::new(0),
        resetups: AtomicU64::new(0),
        responder_lost: Duration::from_secs(cfg.responder_lost_s),
        ledger: Mutex::new(w),
        counts: Counts::default(),
        setup_state: AtomicU8::new(SETUP_NONE),
        setup_id: AtomicU16::new(0),
        exchange: AtomicU8::new(if initiator { exchange.code() } else { 0 }),
        rate_hz: AtomicU64::new(if initiator { u64::from(cfg.rate_hz) } else { 0 }),
        payload_bytes: cfg.payload_bytes,
        stop: AtomicBool::new(false),
        terminated: AtomicBool::new(false),
        role: cfg.role.clone(),
        peer_ip,
        link_iface: link_iface.to_string(),
        ledger_path: ledger_path.clone(),
        root_dir: dir.to_path_buf(),
        window_us: cfg.join_window_us,
        peer_mac_cache: Mutex::new(None),
        label: Mutex::new(LabelState::default()),
    });

    let mut threads = Vec::new();
    let rx_shared = shared.clone();
    threads.push(
        thread::Builder::new()
            .name("csid-sensing-rx".into())
            .spawn(move || rx_loop(rx_shared, initiator, peer_ip))
            .context("spawning the sensing receiver")?,
    );
    if initiator {
        // Nonzero, and different from one session to the next.
        let setup_id = ((util::now_unix_ns() >> 10) as u16).max(1);
        shared.setup_id.store(setup_id, Ordering::Relaxed);
        let params = SetupParams {
            rate_hz: cfg.rate_hz,
            exchange,
            payload_bytes: cfg.payload_bytes as u16,
        };
        let tx_shared = shared.clone();
        let timeout = Duration::from_secs(cfg.setup_timeout_s);
        threads.push(
            thread::Builder::new()
                .name("csid-sensing-tx".into())
                .spawn(move || initiator_loop(tx_shared, setup_id, params, timeout))
                .context("spawning the sensing initiator")?,
        );
    }
    tracing::info!(
        role = %cfg.role,
        %local,
        peer = %peer_ip,
        port = cfg.port,
        "802.11bf-shaped sensing started"
    );
    Ok(SensingRun { shared, threads })
}

/// Repeat the setup request until a responder accepts. `deadline` bounds the
/// first setup only; a setup repeated after a lost responder waits for the
/// session's end, because the responder may come back (a rotated access point,
/// a rebooted node). Returns false when the run stopped or timed out.
fn request_setup(
    s: &Shared,
    setup_id: u16,
    params: SetupParams,
    deadline: Option<Instant>,
) -> bool {
    let request = Header {
        kind: Kind::SetupRequest,
        setup_id,
        instance_id: 0,
        tx_unix_ns: 0,
        aux: params.to_aux(),
    };
    while s.setup_state.load(Ordering::Relaxed) != SETUP_ACCEPTED {
        if s.stop.load(Ordering::Relaxed) {
            return false;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            s.setup_state.store(SETUP_TIMEOUT, Ordering::Relaxed);
            tracing::warn!(
                setup_id,
                "sensing setup not accepted within the timeout: no measurement instances"
            );
            return false;
        }
        s.send(request);
        let wait_until = Instant::now() + Duration::from_millis(500);
        while Instant::now() < wait_until && s.setup_state.load(Ordering::Relaxed) != SETUP_ACCEPTED
        {
            thread::sleep(Duration::from_millis(10));
        }
    }
    true
}

/// Whether an initiator should take its responder as gone: instances have run
/// for longer than `lost`, and the last SR2SI (or the start of the instances,
/// if none came) is older than `lost`. `lost` of zero never gives up.
pub fn responder_lost(
    now_ns: u64,
    instances_since_ns: u64,
    last_sr2si_ns: u64,
    lost: Duration,
) -> bool {
    if lost.is_zero() {
        return false;
    }
    let reference = last_sr2si_ns.max(instances_since_ns);
    now_ns.saturating_sub(reference) > lost.as_nanos() as u64
}

fn initiator_loop(s: Arc<Shared>, first_setup_id: u16, params: SetupParams, timeout: Duration) {
    // Setup: repeat the request until the responder accepts. The responder may
    // open its session after this one, so the request is not sent once.
    let mut setup_id = first_setup_id;
    let mut deadline = Some(Instant::now() + timeout);
    let watch_responder = params.exchange == Exchange::Both;
    'setup: loop {
        if !request_setup(&s, setup_id, params, deadline) {
            return;
        }
        tracing::info!(
            setup_id,
            rate_hz = params.rate_hz,
            exchange = params.exchange.name(),
            "sensing setup accepted"
        );

        // Measurement instances: absolute-deadline pacing, a missed slot
        // skipped, never sent late (the injector's rule).
        let period = Duration::from_nanos(1_000_000_000 / u64::from(params.rate_hz.max(1)));
        let start = Instant::now();
        let instances_since = mono_ns();
        let mut slot: u64 = 0;
        while !s.stop.load(Ordering::Relaxed) {
            if watch_responder
                && responder_lost(
                    mono_ns(),
                    instances_since,
                    s.last_sr2si_ns.load(Ordering::Relaxed),
                    s.responder_lost,
                )
            {
                // A new measurement setup, as the standard would start one:
                // a new ID, so no record joins across the gap.
                let resetups = s.resetups.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    setup_id,
                    lost_s = s.responder_lost.as_secs(),
                    resetups,
                    "no SR2SI from the responder: instances stopped, the setup is requested again"
                );
                setup_id = setup_id.wrapping_add(1).max(1);
                s.setup_id.store(setup_id, Ordering::Relaxed);
                s.setup_state.store(SETUP_NONE, Ordering::Relaxed);
                deadline = None;
                continue 'setup;
            }
            let due = start + period.mul_f64(slot as f64);
            let now = Instant::now();
            if due > now {
                thread::sleep((due - now).min(Duration::from_millis(100)));
                continue;
            }
            if now - due > period {
                slot += ((now - due).as_nanos() / period.as_nanos().max(1)) as u64;
                continue;
            }
            s.send(Header {
                kind: Kind::Si2Sr,
                setup_id,
                instance_id: slot + 1,
                tx_unix_ns: 0,
                aux: 0,
            });
            slot += 1;
        }
        break;
    }
    // Termination, repeated: one lost datagram must not leave the responder
    // believing the setup still runs.
    for _ in 0..3 {
        s.send(Header {
            kind: Kind::Termination,
            setup_id,
            instance_id: 0,
            tx_unix_ns: 0,
            aux: 0,
        });
        thread::sleep(Duration::from_millis(20));
    }
}

fn rx_loop(s: Arc<Shared>, initiator: bool, peer_ip: Ipv4Addr) {
    let mut buf = vec![0u8; 2048];
    while !s.stop.load(Ordering::Relaxed) {
        let (n, from) = match s.sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue, // timeout: look at the stop flag again
        };
        let mono = mono_ns();
        let unix = util::now_unix_ns();
        let std::net::SocketAddr::V4(from) = from else {
            continue;
        };
        if !s.multi_peer && *from.ip() != peer_ip {
            continue;
        }
        let Some(h) = Header::decode(&buf[..n]) else {
            continue;
        };
        s.counts.received[h.kind as usize].fetch_add(1, Ordering::Relaxed);
        s.log("rx", &h, mono, unix, h.tx_unix_ns, *from.ip());
        if initiator {
            if h.kind == Kind::SetupResponse && h.setup_id == s.setup_id.load(Ordering::Relaxed) {
                s.setup_state.store(SETUP_ACCEPTED, Ordering::Relaxed);
            }
            if h.kind == Kind::Sr2Si && h.setup_id == s.setup_id.load(Ordering::Relaxed) {
                s.last_sr2si_ns.store(mono, Ordering::Relaxed);
            }
            continue;
        }
        if s.multi_peer {
            respond_multi(&s, &h, from, mono);
            continue;
        }
        match h.kind {
            Kind::SetupRequest => {
                let Some(p) = SetupParams::from_aux(h.aux) else {
                    continue;
                };
                let current = s.setup_id.load(Ordering::Relaxed);
                if current != 0 && current != h.setup_id {
                    tracing::info!(
                        old = current,
                        new = h.setup_id,
                        "sensing setup replaced by a new request"
                    );
                }
                s.setup_id.store(h.setup_id, Ordering::Relaxed);
                s.exchange.store(p.exchange.code(), Ordering::Relaxed);
                s.rate_hz.store(u64::from(p.rate_hz), Ordering::Relaxed);
                if s.setup_state.swap(SETUP_ACCEPTED, Ordering::Relaxed) != SETUP_ACCEPTED
                    || current != h.setup_id
                {
                    tracing::info!(
                        setup_id = h.setup_id,
                        rate_hz = p.rate_hz,
                        exchange = p.exchange.name(),
                        "sensing setup accepted (responder)"
                    );
                }
                // Answered every time: the first response may be the one lost.
                s.send(Header {
                    kind: Kind::SetupResponse,
                    setup_id: h.setup_id,
                    instance_id: 0,
                    tx_unix_ns: 0,
                    aux: h.aux,
                });
            }
            Kind::Si2Sr => {
                if h.setup_id != s.setup_id.load(Ordering::Relaxed)
                    || Exchange::from_code(s.exchange.load(Ordering::Relaxed))
                        != Some(Exchange::Both)
                {
                    continue;
                }
                s.send(Header {
                    kind: Kind::Sr2Si,
                    setup_id: h.setup_id,
                    instance_id: h.instance_id,
                    tx_unix_ns: 0,
                    aux: mono_ns().saturating_sub(mono),
                });
            }
            Kind::Termination => {
                // Sent three times; logged once.
                if h.setup_id == s.setup_id.load(Ordering::Relaxed)
                    && !s.terminated.swap(true, Ordering::Relaxed)
                {
                    tracing::info!(
                        setup_id = h.setup_id,
                        "sensing setup terminated by the initiator"
                    );
                }
            }
            Kind::SetupResponse | Kind::Sr2Si => {}
        }
    }
}

/// A multi-peer responder's answer to one datagram from station `from`.
fn respond_multi(s: &Shared, h: &Header, from: SocketAddrV4, rx_mono: u64) {
    let ip = *from.ip();
    let mut peers = s.peers.lock().unwrap_or_else(|e| e.into_inner());
    let p = peers.entry(ip).or_default();
    p.received += 1;
    match h.kind {
        Kind::SetupRequest => {
            let Some(params) = SetupParams::from_aux(h.aux) else {
                return;
            };
            let fresh = p.setup_id != h.setup_id;
            p.setup_id = h.setup_id;
            p.exchange = params.exchange.code();
            p.rate_hz = params.rate_hz;
            p.terminated = false;
            drop(peers);
            if fresh {
                tracing::info!(
                    station = %ip,
                    setup_id = h.setup_id,
                    rate_hz = params.rate_hz,
                    exchange = params.exchange.name(),
                    "sensing setup accepted (multi-peer responder)"
                );
            }
            // The session-level fields name the latest setup, for the logs; the
            // per-station state is what the labels use.
            s.setup_id.store(h.setup_id, Ordering::Relaxed);
            s.setup_state.store(SETUP_ACCEPTED, Ordering::Relaxed);
            s.send_to(
                Header {
                    kind: Kind::SetupResponse,
                    setup_id: h.setup_id,
                    instance_id: 0,
                    tx_unix_ns: 0,
                    aux: h.aux,
                },
                from,
            );
        }
        Kind::Si2Sr => {
            if h.setup_id != p.setup_id || Exchange::from_code(p.exchange) != Some(Exchange::Both) {
                return;
            }
            drop(peers);
            s.send_to(
                Header {
                    kind: Kind::Sr2Si,
                    setup_id: h.setup_id,
                    instance_id: h.instance_id,
                    tx_unix_ns: 0,
                    aux: mono_ns().saturating_sub(rx_mono),
                },
                from,
            );
        }
        Kind::Termination => {
            if h.setup_id == p.setup_id && !p.terminated {
                p.terminated = true;
                tracing::info!(station = %ip, setup_id = h.setup_id, "sensing setup terminated by the station");
            }
        }
        Kind::SetupResponse | Kind::Sr2Si => {}
    }
}

impl SensingRun {
    /// The handle the segment sealer and the close-time export label with.
    pub fn labeler(&self) -> Labeler {
        Labeler {
            shared: self.shared.clone(),
        }
    }

    /// Stop the threads (the initiator sends its termination first), flush
    /// the ledger and read the peer's MAC off the neighbour table while the
    /// link still exists.
    pub fn stop(mut self) -> SensingOutcome {
        self.shared.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        if let Ok(mut w) = self.shared.ledger.lock() {
            let _ = w.flush();
        }
        let peer_mac = self.shared.peer_mac();
        let s = &self.shared;
        let state = s.setup_state.load(Ordering::Relaxed);
        let setup_id = s.setup_id.load(Ordering::Relaxed);
        SensingOutcome {
            role: self.shared.role.clone(),
            setup: match state {
                SETUP_ACCEPTED => "accepted",
                SETUP_TIMEOUT => "timeout",
                _ => "none",
            }
            .to_string(),
            setup_id: (setup_id != 0).then_some(setup_id),
            exchange: Exchange::from_code(s.exchange.load(Ordering::Relaxed))
                .map(|e| e.name().to_string()),
            rate_hz: s.rate_hz.load(Ordering::Relaxed) as u32,
            peer_mac,
            sent: Counts::map(&s.counts.sent),
            received: Counts::map(&s.counts.received),
            ledger_path: self.shared.ledger_path.clone(),
            resetups: s.resetups.load(Ordering::Relaxed),
        }
    }
}

/// The MAC of `ip` on `iface` from `/proc/net/arp`. On the station it is the
/// access point's BSSID, on the access point the station's address: in both
/// cases the transmitter address of the peer's frames, which is what a CSI
/// record names.
fn neighbour_mac(ip: &Ipv4Addr, iface: &str) -> Option<[u8; 6]> {
    parse_arp(&fs::read_to_string("/proc/net/arp").ok()?, ip, iface)
}

pub fn parse_arp(text: &str, ip: &Ipv4Addr, iface: &str) -> Option<[u8; 6]> {
    let want = ip.to_string();
    text.lines().skip(1).find_map(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() < 6 || f[0] != want || f[5] != iface {
            return None;
        }
        let m = crate::inject::parse_mac(f[3]);
        (m != [0u8; 6]).then_some(m)
    })
}

// -- the close-time join -----------------------------------------------------

/// One received sensing datagram, from the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxEvent {
    pub mono_ns: u64,
    pub kind: Kind,
    pub setup_id: u16,
    pub instance_id: u64,
    /// Host wall clock at receive.
    pub unix_ns: u64,
    /// The sender's wall clock at send, from the datagram header.
    pub peer_tx_unix_ns: u64,
    /// The datagram's sender (0.6.0 ledgers; `None` on a 0.5.0 ledger).
    pub peer_ip: Option<Ipv4Addr>,
}

/// Host wall clock → host CLOCK_MONOTONIC, from the ledger's own pairs.
///
/// Every ledger line samples both clocks within a microsecond. A CSI record
/// carries the host wall clock at delivery (`unix_ts_ns`), so the line nearest
/// in wall time converts it. A `chrony` step shows as a jump in the pairs and
/// moves only the records within one datagram period of it.
///
/// Why not the record's own `mono_us`: in `ap` and `sta` sessions it is not
/// host CLOCK_MONOTONIC. Measured on monad02 and monad03, 2026-12-02: both
/// ends counted microseconds from the same zero, the moment the access point
/// started its BSS (wall minus `mono_us` agreed to 0.04 ms across the two
/// nodes), and it ran 3.6 to 4.5 ppm slow against the host clock. That is
/// the BSS timer, about 14 ms per hour away from the host's clock.
#[derive(Debug, Clone, Default)]
pub struct WallMap {
    /// `(unix_ns, unix_ns − mono_ns)`, sorted by `unix_ns`.
    pts: Vec<(u64, i64)>,
}

impl WallMap {
    pub fn from_pairs(mut pts: Vec<(u64, i64)>) -> Self {
        pts.sort_unstable();
        WallMap { pts }
    }

    /// Host monotonic ns at the host wall time `unix_ns`.
    pub fn to_mono(&self, unix_ns: u64) -> Option<i64> {
        let i = self.pts.partition_point(|p| p.0 < unix_ns);
        [i.checked_sub(1), (i < self.pts.len()).then_some(i)]
            .into_iter()
            .flatten()
            .min_by_key(|&j| self.pts[j].0.abs_diff(unix_ns))
            .map(|j| unix_ns as i64 - self.pts[j].1)
    }
}

/// The part of the ledger one raw file needs.
pub struct LedgerWindow {
    /// Received datagrams whose wall time falls in the window, by time.
    pub events: Vec<RxEvent>,
    /// The clock pairs of every line in the window.
    pub wall: WallMap,
    /// Byte offset of the first line at or after `hi − 2 × margin`: where the
    /// next file's window can start, so the whole session reads the ledger
    /// about once (the `BleCursor` rule of the segment sealer).
    pub next_cursor: u64,
}

/// Read the ledger from byte `from` to byte `to`, keeping the lines whose wall
/// time is in `[lo, hi]`.
pub fn read_ledger_window(
    path: &Path,
    from: u64,
    to: u64,
    lo: u64,
    hi: u64,
) -> Result<LedgerWindow> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    f.seek(SeekFrom::Start(from))?;
    let reader = BufReader::new(f.take(to.saturating_sub(from)));
    let resume_at = hi.saturating_sub(2 * LEDGER_MARGIN_NS);
    let mut events = Vec::new();
    let mut pairs = Vec::new();
    let mut pos = from;
    let mut next_cursor = None;
    for line in reader.split(b'\n') {
        let line = line?;
        let start = pos;
        pos += line.len() as u64 + 1;
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        let f: Vec<&str> = text.split(',').collect();
        if f.len() < 7 {
            continue; // the header, or a line this build cannot read
        }
        let (Ok(mono), Ok(unix)) = (f[4].parse::<u64>(), f[5].parse::<u64>()) else {
            continue;
        };
        if next_cursor.is_none() && unix >= resume_at {
            next_cursor = Some(start);
        }
        if unix < lo || unix > hi {
            continue;
        }
        pairs.push((unix, unix as i64 - mono as i64));
        if f[0] != "rx" {
            continue;
        }
        let (Some(kind), Ok(setup_id), Ok(instance_id), Ok(peer_tx)) = (
            Kind::from_name(f[1]),
            f[2].parse(),
            f[3].parse(),
            f[6].parse(),
        ) else {
            continue;
        };
        events.push(RxEvent {
            mono_ns: mono,
            kind,
            setup_id,
            instance_id,
            unix_ns: unix,
            peer_tx_unix_ns: peer_tx,
            peer_ip: f.get(8).and_then(|v| v.parse().ok()),
        });
    }
    events.sort_by_key(|e| e.mono_ns);
    Ok(LedgerWindow {
        events,
        wall: WallMap::from_pairs(pairs),
        next_cursor: next_cursor.unwrap_or(pos),
    })
}

/// The whole ledger (tests and offline use).
pub fn read_ledger(path: &Path) -> Result<(Vec<RxEvent>, WallMap)> {
    let len = fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    let w = read_ledger_window(path, 0, len, 0, u64::MAX)?;
    Ok((w.events, w.wall))
}

/// A CSI record from the peer, as far as the join needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerRecord {
    /// The record's 0-based index in its raw file (the export's key).
    pub index: u64,
    /// Header offset 200 verbatim (the BSS timer on a link, see [`WallMap`]).
    pub mono_us: u64,
    /// Host wall clock at delivery.
    pub unix_ts_ns: u64,
    pub ntone: u16,
    /// Host CLOCK_MONOTONIC at delivery, from [`WallMap::to_mono`].
    pub host_ns: i64,
}

/// The outcome of the join for one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Label {
    pub record: usize,
    pub event: usize,
    /// Record time minus event time, in ns (not recentred).
    pub offset_ns: i64,
}

/// Join statistics, written to the sidecar.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct JoinStats {
    /// Half-width of the acceptance window around the median offset that the
    /// join used, µs: the configured window, capped below half the agreed
    /// instance period.
    pub window_us: u64,
    /// Median of (record delivery − datagram `recv`), host time, µs. Positive
    /// on all four runs of 2026-12-02 (+79 to +185 µs): the CSI vendor event
    /// reached the host after the datagram did.
    pub offset_median_us: Option<f64>,
    pub offset_p05_us: Option<f64>,
    pub offset_p95_us: Option<f64>,
    /// Records from the peer (own frames looped back excluded).
    pub peer_records: u64,
    /// Of those, records joined to exactly one sensing datagram.
    pub labelled: u64,
    /// Records inside the window of a datagram that a closer record had
    /// already taken. Their cause is not established: on the station side most
    /// were 52-tone legacy frames, which the HE datagram itself is not.
    pub duplicate: u64,
    /// Records outside every window: the link's other traffic.
    pub unlabelled: u64,
    /// Received sensing datagrams that no record joined (no CSI reported).
    pub events_without_record: u64,
    /// `labelled`, by tone count.
    pub labelled_by_tones: BTreeMap<String, u64>,
    /// `unlabelled`, by tone count.
    pub unlabelled_by_tones: BTreeMap<String, u64>,
    /// `duplicate`, by tone count.
    #[serde(default)]
    pub duplicate_by_tones: BTreeMap<String, u64>,
}

fn nearest(events: &[RxEvent], t_ns: i64) -> Option<usize> {
    if events.is_empty() {
        return None;
    }
    let i = events.partition_point(|e| (e.mono_ns as i64) < t_ns);
    let cands = [i.checked_sub(1), (i < events.len()).then_some(i)];
    cands
        .into_iter()
        .flatten()
        .min_by_key(|&j| (events[j].mono_ns as i64 - t_ns).unsigned_abs())
}

fn quantile(sorted: &[i64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    Some(sorted[idx] as f64 / 1000.0)
}

/// Join peer records to received datagrams, one to one.
///
/// Pass one takes, for every record, the nearest datagram and its offset; the
/// median of those offsets is the systematic delay between the CSI event and
/// the socket. Pass two accepts a record only within `window_us` of that
/// median, and gives each datagram to the closest record that claims it.
pub fn join(records: &[PeerRecord], events: &[RxEvent], window_us: u64) -> (Vec<Label>, JoinStats) {
    let mut stats = JoinStats {
        window_us,
        peer_records: records.len() as u64,
        ..JoinStats::default()
    };
    let mut raw: Vec<i64> = records
        .iter()
        .filter_map(|r| nearest(events, r.host_ns).map(|j| r.host_ns - events[j].mono_ns as i64))
        .collect();
    raw.sort_unstable();
    let median = raw.get(raw.len() / 2).copied().unwrap_or(0);
    let window_ns = (window_us * 1000) as i64;

    let mut cands: Vec<(u64, usize, usize, i64)> = Vec::new();
    for (ri, r) in records.iter().enumerate() {
        let t = r.host_ns;
        if let Some(j) = nearest(events, t - median) {
            let off = t - events[j].mono_ns as i64;
            let dev = (off - median).unsigned_abs();
            if dev as i64 <= window_ns {
                cands.push((dev, ri, j, off));
            }
        }
    }
    cands.sort_unstable();
    let mut used_events = HashSet::new();
    let mut used_records = HashSet::new();
    let mut labels = Vec::new();
    let mut offsets = Vec::new();
    for (_, ri, j, off) in cands {
        if used_records.contains(&ri) {
            continue;
        }
        used_records.insert(ri);
        if used_events.insert(j) {
            labels.push(Label {
                record: ri,
                event: j,
                offset_ns: off,
            });
            offsets.push(off);
        } else {
            stats.duplicate += 1;
            *stats
                .duplicate_by_tones
                .entry(records[ri].ntone.to_string())
                .or_default() += 1;
        }
    }
    for (ri, r) in records.iter().enumerate() {
        if !used_records.contains(&ri) {
            stats.unlabelled += 1;
            *stats
                .unlabelled_by_tones
                .entry(r.ntone.to_string())
                .or_default() += 1;
        }
    }
    for l in &labels {
        *stats
            .labelled_by_tones
            .entry(records[l.record].ntone.to_string())
            .or_default() += 1;
    }
    labels.sort_by_key(|l| l.record);
    offsets.sort_unstable();
    stats.labelled = labels.len() as u64;
    stats.events_without_record = (events.len() - used_events.len()) as u64;
    stats.offset_median_us = quantile(&offsets, 0.5);
    stats.offset_p05_us = quantile(&offsets, 0.05);
    stats.offset_p95_us = quantile(&offsets, 0.95);
    (labels, stats)
}

/// The join window actually used: the configured one, capped below half the
/// period of the rate agreed in the setup.
///
/// The profile check bounds `join_window_us` by the profile's own `rate_hz`,
/// which a responder never uses: it learns the rate from the setup request.
/// A responder at the default 2,000 µs facing a 400 Hz initiator would
/// otherwise accept a record of the next instance.
pub fn effective_window_us(configured_us: u64, agreed_rate_hz: u32) -> u64 {
    if agreed_rate_hz == 0 {
        return configured_us;
    }
    let half_period_us = 500_000 / u64::from(agreed_rate_hz);
    configured_us.min(half_period_us.saturating_sub(1)).max(1)
}

/// The sidecar block of a sensing session (`summary.sensing`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SensingSummary {
    /// `initiator` or `responder`.
    pub role: String,
    /// `accepted`, `timeout` (initiator only) or `none` (no request heard).
    pub setup: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_id: Option<u16>,
    /// `si2sr` or `both`, as agreed in the setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange: Option<String>,
    /// Instance rate agreed in the setup.
    pub rate_hz: u32,
    /// Transmitter address of the peer's frames, from the neighbour table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_mac: Option<String>,
    /// Datagrams handed to the socket, per kind (not frames on air).
    pub sent: BTreeMap<String, u64>,
    /// Datagrams received from the peer, per kind.
    pub received: BTreeMap<String, u64>,
    pub ledger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join: Option<JoinStats>,
    /// Why the join did not run on the last file that failed, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_error: Option<String>,
    /// Raw files (segments, or the one root file) whose container was labelled.
    #[serde(default)]
    pub files_labelled: u64,
    /// Raw files whose container was written without labels (`join_error`).
    #[serde(default)]
    pub files_failed: u64,
    /// Initiator: setups repeated after the responder was taken as gone (0.6.0).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub resetups: u64,
    /// Multi-peer responder (0.6.0): one block per station that set up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerSummary>,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// One station of a multi-peer responder, in `summary.sensing.peers`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PeerSummary {
    pub ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    pub setup_id: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange: Option<String>,
    pub rate_hz: u32,
    pub terminated: bool,
    /// Datagrams received from this station.
    pub received: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join: Option<JoinStats>,
}

/// One record of a raw file from the peer: its index and its clocks.
#[derive(Debug, Clone, Copy)]
struct RawPeer {
    index: u64,
    mono_us: u64,
    unix_ts_ns: u64,
    ntone: u16,
}

/// Iterate a raw file the way the export does: every readable record counts
/// towards the index, and an unreadable record ends the file (the export's
/// truncated-tail rule), so an index here is the index the export sees.
fn for_each_raw_record(
    raw: &Path,
    width: csiq::Width,
    mut f: impl FnMut(u64, &csiq::CsiRecord),
) -> Result<()> {
    let file = File::open(raw).with_context(|| format!("opening {}", raw.display()))?;
    let mut r = csiq::raw::RawReader::new(BufReader::new(file), width);
    let mut index = 0u64;
    while let Ok(Some(rec)) = r.next_record() {
        f(index, &rec);
        index += 1;
    }
    Ok(())
}

/// The records of each peer in one raw file, in one pass. `None` in `mono_us`
/// is this node's own frame looped back, never a peer's, so those are left out.
fn raw_records_by_mac(
    raw: &Path,
    width: csiq::Width,
    peers: &[[u8; 6]],
) -> Result<HashMap<[u8; 6], Vec<RawPeer>>> {
    let mut out: HashMap<[u8; 6], Vec<RawPeer>> = peers.iter().map(|m| (*m, Vec::new())).collect();
    for_each_raw_record(raw, width, |index, rec| {
        if let (Some(v), Some(mono_us)) = (out.get_mut(&rec.src_mac), rec.mono_us) {
            v.push(RawPeer {
                index,
                mono_us,
                unix_ts_ns: rec.unix_ts_ns,
                ntone: rec.ntone,
            });
        }
    })?;
    Ok(out)
}

/// Add one join's counts to a running total (the quantiles are not summed).
fn accumulate(t: &mut JoinStats, s: &JoinStats) {
    t.window_us = s.window_us;
    t.peer_records += s.peer_records;
    t.labelled += s.labelled;
    t.duplicate += s.duplicate;
    t.unlabelled += s.unlabelled;
    t.events_without_record += s.events_without_record;
    for (dst, src) in [
        (&mut t.labelled_by_tones, &s.labelled_by_tones),
        (&mut t.unlabelled_by_tones, &s.unlabelled_by_tones),
        (&mut t.duplicate_by_tones, &s.duplicate_by_tones),
    ] {
        for (k, v) in src {
            *dst.entry(k.clone()).or_default() += v;
        }
    }
}

/// Ledger lines this far outside a raw file's record span still join: a
/// record arrives a few hundred µs after its datagram, and the two threads
/// that write the ledger interleave by up to a scheduling quantum.
const LEDGER_MARGIN_NS: u64 = 10_000_000_000;

/// Label header of the root label file. `segment` is empty on an unsegmented
/// session; `unix_ts_ns` + `src_mac` name the record in `capture.raw` and in
/// the container; `mono_us` is header offset 200 verbatim.
const LABELS_HEADER: &str =
    "segment,unix_ts_ns,mono_us,src_mac,ntone,kind,setup_id,instance_id,offset_us,peer_tx_unix_ns";

/// Session totals over every labelled file.
#[derive(Debug, Default)]
struct Totals {
    files: u64,
    files_failed: u64,
    stats: JoinStats,
    /// Offsets (ns) for the session quantiles: every `stride`-th one, halved
    /// whenever it passes [`RESERVOIR_MAX`], so a 48-hour session costs the
    /// same memory as a short one.
    offsets: Vec<i64>,
    stride: u64,
    seen: u64,
    last_error: Option<String>,
}

const RESERVOIR_MAX: usize = 100_000;

impl Totals {
    fn add(&mut self, s: &JoinStats, offsets_ns: &[i64]) {
        self.files += 1;
        accumulate(&mut self.stats, s);
        if self.stride == 0 {
            self.stride = 1;
        }
        for &o in offsets_ns {
            if self.seen % self.stride == 0 {
                self.offsets.push(o);
            }
            self.seen += 1;
            if self.offsets.len() > RESERVOIR_MAX {
                self.offsets = self.offsets.iter().step_by(2).copied().collect();
                self.stride *= 2;
            }
        }
    }

    /// The session's join block, quantiles from the reservoir.
    fn summary(&self) -> Option<JoinStats> {
        if self.files == 0 {
            return None;
        }
        let mut s = self.stats.clone();
        let mut o = self.offsets.clone();
        o.sort_unstable();
        s.offset_median_us = quantile(&o, 0.5);
        s.offset_p05_us = quantile(&o, 0.05);
        s.offset_p95_us = quantile(&o, 0.95);
        Some(s)
    }
}

/// State the labelling keeps between files.
#[derive(Debug, Default)]
struct LabelState {
    /// Byte offset in the ledger where the next file's window can begin.
    cursor: u64,
    csv: Option<BufWriter<File>>,
    totals: Totals,
    /// Multi-peer responder: the totals of each station, by its MAC.
    peer_totals: BTreeMap<String, Totals>,
}

/// What one container says about its own labels: the session block's
/// `sensing_labels` group. Its presence is what tells a reader that the
/// absence of `SENSING` on a record means "not a sensing frame" and not
/// "this writer does not label".
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LabelsMeta {
    /// The record TLV that carries the label: 48 (`0x30`).
    pub tlv: u8,
    /// The `SENSING` value version written.
    pub label_version: u8,
    /// The segment this container holds, `None` on an unsegmented session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<u32>,
    /// `initiator` or `responder`.
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_id: Option<u16>,
    /// The transmitter whose records can carry a label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_mac: Option<String>,
    /// Multi-peer responder (0.6.0): every station whose records can carry a
    /// label in this container. `peer_mac` is then absent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
    /// The join over this container's records; `None` when it did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join: Option<JoinStats>,
    /// Why this container carries no labels, when it carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A handle on a running (or stopped) sensing setup that labels raw files.
///
/// Cloned into the segment sealer, so each segment's container is labelled
/// when it seals, and used once more at close for an unsegmented session.
#[derive(Clone)]
pub struct Labeler {
    shared: Arc<Shared>,
}

impl Labeler {
    /// Join one raw file's peer records to the ledger. Returns the labels for
    /// the export, keyed by record index, and the join over this file; appends
    /// the labelled rows to the root label file and adds the file to the
    /// session totals.
    pub fn label_raw(
        &self,
        raw: &Path,
        width: csiq::Width,
        segment: Option<u32>,
    ) -> Result<(crate::export::Labels, JoinStats)> {
        let s = &self.shared;
        // Who can carry a label: (the ledger lines to use, the transmitter, the
        // agreed rate). One peer reads every line, as 0.5.0 did; a multi-peer
        // responder reads each station's own lines only.
        let targets: Vec<(Option<Ipv4Addr>, [u8; 6], u32)> = if s.multi_peer {
            let peers = s.resolved_peers();
            if peers.is_empty() {
                anyhow::bail!("no station has set up sensing with this responder yet");
            }
            let t: Vec<_> = peers
                .iter()
                .filter_map(|(ip, p)| p.mac.map(|m| (Some(*ip), m, p.rate_hz)))
                .collect();
            if t.is_empty() {
                anyhow::bail!("no station's MAC is in the neighbour table yet");
            }
            t
        } else {
            let peer = s.peer_mac().ok_or_else(|| {
                anyhow::anyhow!(
                    "the peer's MAC is not in the neighbour table yet (no sensing datagram has \
                     crossed the link)"
                )
            })?;
            vec![(None, peer, s.rate_hz.load(Ordering::Relaxed) as u32)]
        };
        let macs: Vec<[u8; 6]> = targets.iter().map(|t| t.1).collect();
        let by_mac = raw_records_by_mac(raw, width, &macs)?;

        // Flush under the lock, read outside it: the sensing threads must not
        // wait on a file read. Everything before `len` is whole lines.
        let len = {
            let mut w = s.ledger.lock().unwrap_or_else(|e| e.into_inner());
            w.flush().context("flushing the sensing ledger")?;
            fs::metadata(&s.ledger_path)
                .with_context(|| format!("reading {}", s.ledger_path.display()))?
                .len()
        };
        let mut st = s.label.lock().unwrap_or_else(|e| e.into_inner());
        let all = || by_mac.values().flatten().map(|r| r.unix_ts_ns);
        let (lo, hi) = match (all().min(), all().max()) {
            (Some(a), Some(b)) => (a.saturating_sub(LEDGER_MARGIN_NS), b + LEDGER_MARGIN_NS),
            _ => (u64::MAX, u64::MAX),
        };
        let window = read_ledger_window(&s.ledger_path, st.cursor, len, lo, hi)?;
        st.cursor = st.cursor.max(window.next_cursor);

        if st.csv.is_none() {
            let path = s.root_dir.join(LABELS_NAME);
            let mut w = BufWriter::new(
                File::create(&path).with_context(|| format!("creating {}", path.display()))?,
            );
            writeln!(w, "{LABELS_HEADER}")?;
            st.csv = Some(w);
        }
        let seg = segment.map(|i| i.to_string()).unwrap_or_default();
        let mut map = crate::export::Labels::new();
        let mut combined = JoinStats::default();
        let mut all_offsets: Vec<i64> = Vec::new();

        for (ip, peer, rate) in &targets {
            let raw_records: &[RawPeer] = by_mac.get(peer).map(Vec::as_slice).unwrap_or(&[]);
            let mut records: Vec<PeerRecord> = raw_records
                .iter()
                .filter_map(|r| {
                    Some(PeerRecord {
                        index: r.index,
                        mono_us: r.mono_us,
                        unix_ts_ns: r.unix_ts_ns,
                        ntone: r.ntone,
                        host_ns: window.wall.to_mono(r.unix_ts_ns)?,
                    })
                })
                .collect();
            records.sort_by_key(|r| r.host_ns);
            let window_us = effective_window_us(s.window_us, *rate);
            // The join sees only the datagrams inside this peer's own record
            // span (plus the window and 5 ms): the ledger window reaches into
            // the neighbouring segments for its clock pairs, and their datagrams
            // would otherwise count here as datagrams without a record.
            let edge = 2 * window_us * 1000 + 5_000_000;
            let events: Vec<RxEvent> = match (
                records.iter().map(|r| r.unix_ts_ns).min(),
                records.iter().map(|r| r.unix_ts_ns).max(),
            ) {
                (Some(a), Some(b)) => window
                    .events
                    .iter()
                    .filter(|e| ip.is_none() || e.peer_ip == *ip)
                    .filter(|e| e.unix_ns + edge >= a && e.unix_ns <= b + edge)
                    .copied()
                    .collect(),
                _ => Vec::new(),
            };
            let (labels, stats) = join(&records, &events, window_us);

            let mac = util::format_mac(peer);
            let mut offsets = Vec::with_capacity(labels.len());
            if let Some(w) = st.csv.as_mut() {
                for l in &labels {
                    let r = records[l.record];
                    let e = events[l.event];
                    let label = csiq::SensingLabel {
                        kind: e.kind as u8,
                        setup_id: e.setup_id,
                        instance_id: e.instance_id,
                        offset_us: (l.offset_ns / 1000).clamp(i32::MIN as i64, i32::MAX as i64)
                            as i32,
                        peer_tx_unix_ns: e.peer_tx_unix_ns,
                    };
                    map.insert(r.index, label);
                    offsets.push(l.offset_ns);
                    writeln!(
                        w,
                        "{seg},{},{},{mac},{},{},{},{},{},{}",
                        r.unix_ts_ns,
                        r.mono_us,
                        r.ntone,
                        e.kind.name(),
                        e.setup_id,
                        e.instance_id,
                        label.offset_us,
                        e.peer_tx_unix_ns
                    )?;
                }
                w.flush()?;
            }
            if s.multi_peer {
                st.peer_totals.entry(mac).or_default().add(&stats, &offsets);
            }
            if targets.len() == 1 {
                combined = stats;
            } else {
                accumulate(&mut combined, &stats);
            }
            all_offsets.extend(offsets);
        }
        if targets.len() > 1 {
            let mut o = all_offsets.clone();
            o.sort_unstable();
            combined.offset_median_us = quantile(&o, 0.5);
            combined.offset_p05_us = quantile(&o, 0.05);
            combined.offset_p95_us = quantile(&o, 0.95);
        }
        st.totals.add(&combined, &all_offsets);
        tracing::info!(
            ?segment,
            peers = targets.len(),
            labelled = combined.labelled,
            peer_records = combined.peer_records,
            unlabelled = combined.unlabelled,
            duplicate = combined.duplicate,
            offset_median_us = ?combined.offset_median_us,
            "sensing labels joined"
        );
        Ok((map, combined))
    }

    /// Record that a file could not be labelled. The session totals say so.
    pub fn note_failure(&self, error: &anyhow::Error) {
        let mut st = self.shared.label.lock().unwrap_or_else(|e| e.into_inner());
        st.totals.files_failed += 1;
        st.totals.last_error = Some(format!("{error:#}"));
    }

    /// The container's `sensing_labels` group for one labelling outcome.
    pub fn meta(&self, segment: Option<u32>, outcome: &Result<JoinStats>) -> LabelsMeta {
        let s = &self.shared;
        let setup_id = s.setup_id.load(Ordering::Relaxed);
        LabelsMeta {
            tlv: csiq::tlv::T_SENSING,
            label_version: csiq::tlv::SENSING_VERSION,
            segment,
            role: s.role.clone(),
            setup_id: (setup_id != 0 && !s.multi_peer).then_some(setup_id),
            peer_mac: if s.multi_peer {
                None
            } else {
                s.peer_mac().as_ref().map(util::format_mac)
            },
            peers: if s.multi_peer {
                s.resolved_peers()
                    .iter()
                    .filter_map(|(_, p)| p.mac.as_ref().map(util::format_mac))
                    .collect()
            } else {
                Vec::new()
            },
            join: outcome.as_ref().ok().cloned(),
            error: outcome.as_ref().err().map(|e| format!("{e:#}")),
        }
    }

    /// Label one raw file and say so: the labels for the export and the
    /// container's `sensing_labels` group. Never fails: a file that cannot be
    /// labelled is exported without labels and its group carries the reason.
    pub fn label_for_export(
        &self,
        raw: &Path,
        width: csiq::Width,
        segment: Option<u32>,
    ) -> (Option<crate::export::Labels>, LabelsMeta) {
        match self.label_raw(raw, width, segment) {
            Ok((labels, stats)) => {
                let meta = self.meta(segment, &Ok(stats));
                (Some(labels), meta)
            }
            Err(e) => {
                tracing::warn!(
                    ?segment,
                    error = %format!("{e:#}"),
                    "sensing labels not joined; the container is written without them"
                );
                self.note_failure(&e);
                (None, self.meta(segment, &Err(e)))
            }
        }
    }
}

/// The session's `summary.sensing`, from the setup and the label totals.
pub fn finish(out: SensingOutcome, labeler: &Labeler) -> SensingSummary {
    let resolved = if labeler.shared.multi_peer {
        labeler.shared.resolved_peers()
    } else {
        Vec::new()
    };
    let st = labeler
        .shared
        .label
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let peers = resolved
        .into_iter()
        .map(|(ip, p)| {
            let mac = p.mac.as_ref().map(util::format_mac);
            PeerSummary {
                ip: ip.to_string(),
                join: mac
                    .as_ref()
                    .and_then(|m| st.peer_totals.get(m))
                    .and_then(Totals::summary),
                mac,
                setup_id: p.setup_id,
                exchange: Exchange::from_code(p.exchange).map(|e| e.name().to_string()),
                rate_hz: p.rate_hz,
                terminated: p.terminated,
                received: p.received,
            }
        })
        .collect();
    SensingSummary {
        resetups: out.resetups,
        peers,
        role: out.role,
        setup: out.setup,
        setup_id: out.setup_id,
        exchange: out.exchange,
        rate_hz: out.rate_hz,
        peer_mac: out.peer_mac.as_ref().map(util::format_mac),
        sent: out.sent,
        received: out.received,
        ledger: LEDGER_NAME.to_string(),
        labels_file: st.csv.is_some().then(|| LABELS_NAME.to_string()),
        join: st.totals.summary(),
        join_error: st.totals.last_error.clone(),
        files_labelled: st.totals.files,
        files_failed: st.totals.files_failed,
    }
}

/// Labels for a re-export (`csid export`) from the label file, matched by
/// `(unix_ts_ns, src_mac)`. The ledger is not needed: the label file holds
/// every label the capture wrote. `segment` selects that segment's rows
/// (`None`: the rows with an empty segment).
pub fn labels_from_csv(
    raw: &Path,
    width: csiq::Width,
    csv: &Path,
    segment: Option<u32>,
) -> Result<crate::export::Labels> {
    let want = segment.map(|i| i.to_string()).unwrap_or_default();
    let mut by_key: HashMap<(u64, [u8; 6]), csiq::SensingLabel> = HashMap::new();
    let f = File::open(csv).with_context(|| format!("opening {}", csv.display()))?;
    for line in BufReader::new(f).lines().skip(1) {
        let line = line?;
        let c: Vec<&str> = line.split(',').collect();
        if c.len() < 10 || c[0] != want {
            continue;
        }
        let (Ok(unix), Some(kind), Ok(setup_id), Ok(instance_id), Ok(offset_us), Ok(peer_tx)) = (
            c[1].parse::<u64>(),
            Kind::from_name(c[5]),
            c[6].parse::<u16>(),
            c[7].parse::<u64>(),
            c[8].parse::<i32>(),
            c[9].parse::<u64>(),
        ) else {
            continue;
        };
        by_key.insert(
            (unix, crate::inject::parse_mac(c[3])),
            csiq::SensingLabel {
                kind: kind as u8,
                setup_id,
                instance_id,
                offset_us,
                peer_tx_unix_ns: peer_tx,
            },
        );
    }
    let mut out = crate::export::Labels::new();
    if by_key.is_empty() {
        return Ok(out);
    }
    for_each_raw_record(raw, width, |index, rec| {
        if let Some(l) = by_key.get(&(rec.unix_ts_ns, rec.src_mac)) {
            out.insert(index, *l);
        }
    })?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips() {
        let h = Header {
            kind: Kind::Sr2Si,
            setup_id: 0xbeef,
            instance_id: 123_456,
            tx_unix_ns: 1_796_000_000_000_000_000,
            aux: 42,
        };
        let mut buf = vec![0u8; 64];
        h.encode_into(&mut buf);
        assert_eq!(&buf[0..4], b"CSBF");
        assert_eq!(Header::decode(&buf), Some(h));
    }

    #[test]
    fn foreign_datagrams_are_ignored() {
        let mut link = vec![0u8; 64];
        link[..8].copy_from_slice(b"CSIDLINK");
        assert_eq!(Header::decode(&link), None);
        let mut v2 = vec![0u8; 64];
        Header {
            kind: Kind::Si2Sr,
            setup_id: 1,
            instance_id: 1,
            tx_unix_ns: 0,
            aux: 0,
        }
        .encode_into(&mut v2);
        v2[4] = 2;
        assert_eq!(
            Header::decode(&v2),
            None,
            "a later wire version is not read as v1"
        );
        assert_eq!(Header::decode(&v2[..16]), None, "short");
    }

    #[test]
    fn setup_params_round_trip() {
        let p = SetupParams {
            rate_hz: 100,
            exchange: Exchange::Both,
            payload_bytes: 200,
        };
        assert_eq!(SetupParams::from_aux(p.to_aux()), Some(p));
        assert_eq!(SetupParams::from_aux(100), None, "no exchange code");
    }

    #[test]
    fn arp_names_the_peer_on_the_link_interface_only() {
        let arp =
            "IP address       HW type     Flags       HW address            Mask     Device\n\
192.168.77.2     0x1         0x2         24:eb:16:e3:6a:39     *        ap0\n\
10.0.0.1         0x1         0x2         aa:bb:cc:dd:ee:ff     *        wlan0\n\
192.168.77.9     0x1         0x0         00:00:00:00:00:00     *        ap0\n";
        let ip: Ipv4Addr = "192.168.77.2".parse().unwrap();
        assert_eq!(
            parse_arp(arp, &ip, "ap0"),
            Some(crate::inject::parse_mac("24:eb:16:e3:6a:39"))
        );
        assert_eq!(parse_arp(arp, &ip, "wlp1s0"), None);
        let incomplete: Ipv4Addr = "192.168.77.9".parse().unwrap();
        assert_eq!(parse_arp(arp, &incomplete, "ap0"), None);
    }

    fn ev(ms: u64, kind: Kind, id: u64) -> RxEvent {
        RxEvent {
            mono_ns: ms * 1_000_000,
            kind,
            setup_id: 7,
            instance_id: id,
            unix_ns: 0,
            peer_tx_unix_ns: 0,
            peer_ip: None,
        }
    }

    /// Records arrive 300 µs before their datagram reaches the socket. Two
    /// records are other traffic, one is a second PPDU of instance 2.
    #[test]
    fn the_join_recentres_on_the_median_and_is_one_to_one() {
        let events: Vec<RxEvent> = (0..10)
            .map(|i| ev(100 + 10 * i, Kind::Si2Sr, i + 1))
            .collect();
        let mut records: Vec<PeerRecord> = (0..10)
            .map(|i| rec((100 + 10 * i) * 1000 - 300, 996))
            .collect();
        records.push(rec(105_000, 52)); // between instances
        records.push(rec(119_900, 242)); // instance 2 again, 100 µs off
        records.push(rec(500_000, 52)); // far away
        records.sort_by_key(|r| r.host_ns);

        let (labels, stats) = join(&records, &events, 1000);
        assert_eq!(stats.labelled, 10);
        assert_eq!(stats.duplicate, 1);
        assert_eq!(stats.unlabelled, 2);
        assert_eq!(stats.events_without_record, 0);
        assert_eq!(stats.offset_median_us, Some(-300.0));
        assert_eq!(stats.labelled_by_tones.get("996"), Some(&10));
        assert_eq!(stats.unlabelled_by_tones.get("52"), Some(&2));
        assert_eq!(stats.duplicate_by_tones.get("242"), Some(&1));
        assert_eq!(stats.unlabelled_by_tones.get("242"), None);
        // Every instance labelled exactly once.
        let mut ids: Vec<u64> = labels.iter().map(|l| events[l.event].instance_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=10).collect::<Vec<_>>());
    }

    #[test]
    fn datagrams_without_csi_are_counted() {
        let events: Vec<RxEvent> = (0..4).map(|i| ev(10 * i, Kind::Sr2Si, i)).collect();
        let records = vec![rec(10_000, 242)];
        let (_, stats) = join(&records, &events, 1000);
        assert_eq!(stats.labelled, 1);
        assert_eq!(stats.events_without_record, 3);
    }

    /// A record at host monotonic time `host_us`, with an unrelated header
    /// clock: the join must not read `mono_us`.
    fn rec(host_us: u64, ntone: u16) -> PeerRecord {
        PeerRecord {
            index: host_us,
            mono_us: host_us / 7 + 42_000_000,
            unix_ts_ns: 0,
            ntone,
            host_ns: (host_us * 1000) as i64,
        }
    }

    // -- end to end: raw + ledger → labels → container → re-export -----------

    const PEER: [u8; 6] = [0x24, 0xeb, 0x16, 0xe3, 0x68, 0x3c];
    const OTHER: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const T0: u64 = 1_796_234_855_000_000_000;
    /// Host wall minus host monotonic in the synthetic ledger.
    const WALL_MINUS_MONO: u64 = 1_796_000_000_000_000_000;

    /// One raw driver record with the fields the join reads.
    fn raw_rec(mac: [u8; 6], unix_ts_ns: u64, mono_us: u64) -> Vec<u8> {
        const HDR: usize = csiq::raw::HEADER_LEN;
        let ntone: u16 = 242;
        let mut hdr = vec![0u8; HDR];
        hdr[8..12].copy_from_slice(&1_000u32.to_le_bytes());
        hdr[46] = 1;
        hdr[47] = 1;
        hdr[52..54].copy_from_slice(&ntone.to_le_bytes());
        hdr[60] = 40;
        hdr[68..74].copy_from_slice(&mac);
        hdr[92..96].copy_from_slice(&0x0400u32.to_le_bytes());
        hdr[200..208].copy_from_slice(&mono_us.to_le_bytes());
        hdr[208..216].copy_from_slice(&unix_ts_ns.to_le_bytes());
        hdr[216] = 149;
        let csi = vec![0u8; ntone as usize * 4];
        let mut out = Vec::new();
        out.extend_from_slice(&((4 + HDR + 4 + csi.len()) as u32).to_be_bytes());
        out.extend_from_slice(&(HDR as u32).to_be_bytes());
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&(csi.len() as u32).to_be_bytes());
        out.extend_from_slice(&csi);
        out
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("csid-sensing-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A labeler over a written ledger, as `start` would build it.
    fn labeler_over(root: &Path, ledger: &str) -> Labeler {
        labeler_with(root, ledger, BTreeMap::new())
    }

    /// The same, as a multi-peer responder holding `peers` when non-empty.
    fn labeler_with(root: &Path, ledger: &str, peers: BTreeMap<Ipv4Addr, PeerState>) -> Labeler {
        let ledger_path = root.join(LEDGER_NAME);
        fs::write(&ledger_path, ledger).unwrap();
        let file = fs::OpenOptions::new()
            .append(true)
            .open(&ledger_path)
            .unwrap();
        Labeler {
            shared: Arc::new(Shared {
                sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
                peer: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9),
                multi_peer: !peers.is_empty(),
                peers: Mutex::new(peers),
                last_sr2si_ns: AtomicU64::new(0),
                resetups: AtomicU64::new(0),
                responder_lost: Duration::from_secs(10),
                ledger: Mutex::new(BufWriter::new(file)),
                counts: Counts::default(),
                setup_state: AtomicU8::new(SETUP_ACCEPTED),
                setup_id: AtomicU16::new(7),
                exchange: AtomicU8::new(Exchange::Both.code()),
                rate_hz: AtomicU64::new(100),
                payload_bytes: 200,
                stop: AtomicBool::new(false),
                terminated: AtomicBool::new(false),
                role: "responder".into(),
                peer_ip: Ipv4Addr::LOCALHOST,
                link_iface: "lo".into(),
                ledger_path,
                root_dir: root.to_path_buf(),
                window_us: 2000,
                peer_mac_cache: Mutex::new(Some(PEER)),
                label: Mutex::new(LabelState::default()),
            }),
        }
    }

    /// Five SI2SR instances 10 ms apart; each peer record arrives 150 µs
    /// after its datagram. One record of another transmitter and one peer
    /// record between instances must stay unlabelled.
    fn fixture(root: &Path) -> (PathBuf, Labeler) {
        let mut ledger =
            String::from("event,kind,setup_id,instance_id,mono_ns,unix_ns,peer_tx_unix_ns,aux\n");
        let mut raw = Vec::new();
        for i in 0..5u64 {
            let unix = T0 + i * 10_000_000;
            ledger.push_str(&format!(
                "rx,si2sr,7,{},{},{unix},{},0\n",
                i + 1,
                unix - WALL_MINUS_MONO,
                unix - 2_000_000
            ));
            ledger.push_str(&format!(
                "tx,sr2si,7,{},{},{},0,5000\n",
                i + 1,
                unix - WALL_MINUS_MONO + 30_000,
                unix + 30_000
            ));
            raw.extend(raw_rec(PEER, unix + 150_000, 42_000_000 + i * 10_000));
            raw.extend(raw_rec(OTHER, unix + 4_000_000, 1));
        }
        raw.extend(raw_rec(PEER, T0 + 45_000_000, 42_100_000)); // between instances
        let raw_path = root.join("capture.raw");
        fs::write(&raw_path, raw).unwrap();
        (raw_path, labeler_over(root, &ledger))
    }

    #[test]
    fn a_raw_file_is_labelled_exported_and_read_back() {
        let root = scratch("e2e");
        let (raw, labeler) = fixture(&root);
        let (labels, stats) = labeler.label_raw(&raw, csiq::Width::W80, None).unwrap();
        assert_eq!(stats.peer_records, 6);
        assert_eq!(stats.labelled, 5);
        assert_eq!(stats.unlabelled, 1);
        assert_eq!(stats.offset_median_us, Some(150.0));
        // Peer records sit at indices 0, 2, 4, 6, 8; the others are OTHER.
        let mut idx: Vec<u64> = labels.keys().copied().collect();
        idx.sort_unstable();
        assert_eq!(idx, vec![0, 2, 4, 6, 8]);
        assert_eq!(labels[&4].instance_id, 3);
        assert_eq!(labels[&4].peer_tx_unix_ns, T0 + 20_000_000 - 2_000_000);

        let out = root.join("capture.csiq.zst");
        crate::export::raw_to_csiq_labelled(
            &raw,
            &out,
            csiq::Width::W80,
            None,
            false,
            Some(&labels),
        )
        .unwrap();
        let mut r = crate::export::open_csiq(&out).unwrap();
        let mut seen = Vec::new();
        while let Some(rec) = r.next_record().unwrap() {
            seen.push(
                rec.sensing
                    .map(|s| (s.kind_name().unwrap(), s.instance_id, s.offset_us)),
            );
        }
        assert_eq!(seen.len(), 11);
        assert_eq!(seen[0], Some(("si2sr", 1, 150)));
        assert_eq!(seen[1], None, "another transmitter is never labelled");
        assert_eq!(
            seen[10], None,
            "a peer record between instances stays unlabelled"
        );

        // The root label file can rebuild the same labels for a re-export.
        let back = labels_from_csv(&raw, csiq::Width::W80, &root.join(LABELS_NAME), None).unwrap();
        assert_eq!(back, labels);

        let summary = finish(
            SensingOutcome {
                role: "responder".into(),
                setup: "accepted".into(),
                setup_id: Some(7),
                exchange: Some("both".into()),
                rate_hz: 100,
                peer_mac: Some(PEER),
                sent: BTreeMap::new(),
                received: BTreeMap::new(),
                ledger_path: root.join(LEDGER_NAME),
                resetups: 0,
            },
            &labeler,
        );
        assert_eq!(summary.files_labelled, 1);
        assert_eq!(summary.join.unwrap().labelled, 5);
        assert_eq!(summary.labels_file.as_deref(), Some(LABELS_NAME));
        fs::remove_dir_all(&root).unwrap();
    }

    /// A re-export (`csid export`) of a labelled directory keeps the labels,
    /// and one whose label file is gone says so in its session block.
    #[test]
    fn a_re_export_keeps_the_labels_or_says_it_lost_them() {
        let root = scratch("reexport");
        let (raw, labeler) = fixture(&root);
        let (labels, stats) = labeler.label_raw(&raw, csiq::Width::W80, None).unwrap();
        let meta = labeler.meta(None, &Ok(stats));
        let sidecar = serde_json::json!({
            "radio": {"width": "80MHz"},
            "sensing_labels": serde_json::to_value(&meta).unwrap(),
        });
        fs::write(root.join("metadata.json"), sidecar.to_string()).unwrap();

        let (out, _) = crate::export::export_session(&root, None).unwrap();
        let mut r = crate::export::open_csiq(&out).unwrap();
        let mut n = 0;
        while let Some(rec) = r.next_record().unwrap() {
            n += rec.sensing.is_some() as usize;
        }
        assert_eq!(n, labels.len());

        fs::remove_file(root.join(LABELS_NAME)).unwrap();
        let (out, _) = crate::export::export_session(&root, None).unwrap();
        let r = crate::export::open_csiq(&out).unwrap();
        let group = &r.session().unwrap()["sensing_labels"];
        assert!(
            group["error"].as_str().unwrap().contains("not recovered"),
            "{group}"
        );
        assert!(group["join"].is_null());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Three files through one labeler read the ledger forward only: the
    /// cursor never moves back, and each file still finds its own events.
    #[test]
    fn the_ledger_cursor_moves_forward_across_files() {
        let root = scratch("cursor");
        let mut ledger =
            String::from("event,kind,setup_id,instance_id,mono_ns,unix_ns,peer_tx_unix_ns,aux\n");
        let mut raws = Vec::new();
        for f in 0..3u64 {
            let mut raw = Vec::new();
            for i in 0..4u64 {
                // Files 1 s apart: each one's ledger window holds its
                // neighbours' datagrams, as adjacent segments' windows do.
                let unix = T0 + f * 1_000_000_000 + i * 10_000_000;
                ledger.push_str(&format!(
                    "rx,si2sr,7,{},{},{unix},0,0\n",
                    f * 10 + i,
                    unix - WALL_MINUS_MONO
                ));
                raw.extend(raw_rec(PEER, unix + 100_000, 1 + i));
            }
            let p = root.join(format!("seg{f}.raw"));
            fs::write(&p, raw).unwrap();
            raws.push(p);
        }
        let labeler = labeler_over(&root, &ledger);
        let mut last_cursor = 0;
        for (f, p) in raws.iter().enumerate() {
            let (labels, stats) = labeler
                .label_raw(p, csiq::Width::W80, Some(f as u32 + 1))
                .unwrap();
            assert_eq!(labels.len(), 4, "file {f}");
            assert_eq!(
                stats.events_without_record, 0,
                "a neighbouring file's datagrams are not this file's misses"
            );
            assert!(labels.values().all(|l| l.instance_id / 10 == f as u64));
            let cursor = labeler.shared.label.lock().unwrap().cursor;
            assert!(cursor >= last_cursor);
            last_cursor = cursor;
        }
        assert!(last_cursor > 0);
        fs::remove_dir_all(&root).unwrap();
    }

    /// Two stations sound one access point, interleaved 5 ms apart. Each
    /// station's records join its own datagrams only, although the other
    /// station's datagram is nearer in time for half of them.
    #[test]
    fn a_multi_peer_responder_labels_each_station_against_its_own_datagrams() {
        let root = scratch("multi");
        let a_ip: Ipv4Addr = "10.149.0.11".parse().unwrap();
        let b_ip: Ipv4Addr = "10.149.0.12".parse().unwrap();
        let mut ledger = format!("{LEDGER_HEADER}\n");
        let mut raw = Vec::new();
        for i in 0..6u64 {
            let ta = T0 + i * 10_000_000;
            let tb = ta + 5_000_000;
            ledger.push_str(&format!(
                "rx,si2sr,7,{},{},{ta},0,0,{a_ip}\n",
                i + 1,
                ta - WALL_MINUS_MONO
            ));
            ledger.push_str(&format!(
                "rx,si2sr,9,{},{},{tb},0,0,{b_ip}\n",
                100 + i,
                tb - WALL_MINUS_MONO
            ));
            // Each record 150 µs after its own station's datagram. With every
            // line as one peer's events, the 10 ms grid of A and B's offset 5 ms
            // grid would both sit inside a 2 ms window of some record.
            raw.extend(raw_rec(PEER, ta + 150_000, 1 + i));
            raw.extend(raw_rec(OTHER, tb + 150_000, 1 + i));
        }
        let raw_path = root.join("capture.raw");
        fs::write(&raw_path, raw).unwrap();
        let mut peers = BTreeMap::new();
        for (ip, mac, setup) in [(a_ip, PEER, 7u16), (b_ip, OTHER, 9u16)] {
            peers.insert(
                ip,
                PeerState {
                    setup_id: setup,
                    exchange: Exchange::Both.code(),
                    rate_hz: 100,
                    terminated: false,
                    received: 6,
                    mac: Some(mac),
                },
            );
        }
        let labeler = labeler_with(&root, &ledger, peers);
        let (labels, stats) = labeler
            .label_raw(&raw_path, csiq::Width::W80, None)
            .unwrap();
        assert_eq!(stats.peer_records, 12);
        assert_eq!(stats.labelled, 12);
        // A's records are the even indices, B's the odd ones.
        for (idx, l) in &labels {
            if idx % 2 == 0 {
                assert_eq!(l.setup_id, 7, "record {idx} belongs to station A");
                assert!((1..=6).contains(&l.instance_id));
            } else {
                assert_eq!(l.setup_id, 9, "record {idx} belongs to station B");
                assert!((100..=105).contains(&l.instance_id));
            }
        }
        let meta = labeler.meta(None, &Ok(stats));
        assert_eq!(meta.peer_mac, None);
        assert_eq!(meta.peers.len(), 2);

        let summary = finish(
            SensingOutcome {
                role: "responder".into(),
                setup: "accepted".into(),
                setup_id: Some(9),
                exchange: Some("both".into()),
                rate_hz: 100,
                peer_mac: None,
                sent: BTreeMap::new(),
                received: BTreeMap::new(),
                ledger_path: root.join(LEDGER_NAME),
                resetups: 0,
            },
            &labeler,
        );
        assert_eq!(summary.peers.len(), 2);
        assert!(summary
            .peers
            .iter()
            .all(|p| p.join.as_ref().map(|j| j.labelled) == Some(6)));
        fs::remove_dir_all(&root).unwrap();
    }

    /// A 0.5.0 ledger has no `peer_ip` column; it still reads, as one peer.
    #[test]
    fn a_ledger_without_the_peer_column_still_reads() {
        let root = scratch("old-ledger");
        let p = root.join(LEDGER_NAME);
        fs::write(
            &p,
            "event,kind,setup_id,instance_id,mono_ns,unix_ns,peer_tx_unix_ns,aux\n\
rx,si2sr,7,1,1000,1,0,0\n",
        )
        .unwrap();
        let (ev, _) = read_ledger(&p).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].peer_ip, None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_initiator_gives_up_on_a_silent_responder_only_after_the_window() {
        let lost = Duration::from_secs(10);
        let s = 1_000_000_000u64;
        // Instances began at 100 s; no SR2SI yet.
        assert!(!responder_lost(105 * s, 100 * s, 0, lost));
        assert!(responder_lost(111 * s, 100 * s, 0, lost));
        // The last SR2SI at 120 s keeps it alive until 130 s.
        assert!(!responder_lost(125 * s, 100 * s, 120 * s, lost));
        assert!(responder_lost(131 * s, 100 * s, 120 * s, lost));
        // 0 keeps the 0.5.0 behaviour.
        assert!(!responder_lost(10_000 * s, 0, 0, Duration::ZERO));
    }

    #[test]
    fn multi_peer_is_a_responder_setting() {
        let mut c = profile("ap", "[sensing]\nenabled = true\nmulti_peer = true\n");
        c.validate().unwrap();
        c.sensing.role = "initiator".into();
        let e = c.validate().unwrap_err().to_string();
        assert!(e.contains("multi_peer"), "{e}");
    }

    #[test]
    fn a_responder_caps_its_window_by_the_agreed_rate() {
        assert_eq!(effective_window_us(2000, 100), 2000);
        assert_eq!(effective_window_us(2000, 400), 1249);
        assert_eq!(
            effective_window_us(2000, 0),
            2000,
            "no setup: nothing to cap by"
        );
    }

    /// The wall clock steps by +2 s between two ledger lines. A record is
    /// converted with the pair nearest to it in wall time, so each side of the
    /// step lands on its own monotonic time.
    #[test]
    fn the_wall_map_follows_a_clock_step() {
        // mono 1.0 s at wall 100.0 s; after the step mono 2.0 s at wall 103.0 s.
        let m = WallMap::from_pairs(vec![
            (100_000_000_000, 99_000_000_000),
            (103_000_000_000, 101_000_000_000),
        ]);
        assert_eq!(m.to_mono(100_010_000_000), Some(1_010_000_000));
        assert_eq!(m.to_mono(103_010_000_000), Some(2_010_000_000));
        assert_eq!(WallMap::default().to_mono(1), None);
    }

    fn profile(mode: &str, extra: &str) -> crate::config::ExperimentConfig {
        toml::from_str(&format!(
            r#"
[radio]
interface = "wlp1s0"
channel = 149
width = "80MHz"

[capture]
mode = "{mode}"
duration = "60s"

[ap]
manage = false
interface = "ap0"

[link]
address = "192.168.77.1/24"
peer = "192.168.77.2"

{extra}
"#
        ))
        .unwrap()
    }

    #[test]
    fn a_sensing_profile_validates() {
        let c = profile(
            "ap",
            "[sensing]\nenabled = true\nrole = \"initiator\"\nrate_hz = 100\n",
        );
        c.validate().unwrap();
        assert_eq!(c.sensing.port, 4950);
        assert_eq!(c.sensing.exchange, "both");
    }

    #[test]
    fn sensing_refuses_what_it_cannot_label() {
        // A second paced stream would put unlabelled frames between instances.
        let c = profile("sta", "[sensing]\nenabled = true\n").clone();
        let mut two = c.clone();
        two.link.traffic_hz = 50;
        assert!(two.validate().is_err());
        // A window wider than half the period reaches the next instance.
        let mut wide = c.clone();
        wide.sensing.rate_hz = 400; // half period 1250 µs
        wide.sensing.join_window_us = 1500;
        assert!(wide.validate().is_err());
        let mut role = c.clone();
        role.sensing.role = "proxy".into();
        assert!(role.validate().is_err());
        let mut no_peer = c;
        no_peer.link.peer.clear();
        assert!(no_peer.validate().is_err());
    }

    /// A long or open-ended sensing session must rotate: an unsegmented one
    /// joins its whole raw file in memory at teardown.
    #[test]
    fn a_long_unsegmented_sensing_session_is_refused() {
        let mut c = profile("sta", "[sensing]\nenabled = true\n");
        c.capture.duration = Some(Duration::from_secs(2 * 3600));
        let e = c.validate().unwrap_err().to_string();
        assert!(e.contains("capture.segment_duration"), "{e}");
        c.capture.duration = None;
        assert!(
            c.validate().is_err(),
            "run until stopped is the longest session of all"
        );
        c.capture.segment_duration = Some(Duration::from_secs(1800));
        c.validate().unwrap();
    }

    #[test]
    fn sensing_needs_a_link() {
        let c: crate::config::ExperimentConfig = toml::from_str(
            "[radio]\ninterface = \"wlp1s0\"\nchannel = 48\nwidth = \"HT20\"\n[capture]\nmode = \"passive\"\n[sensing]\nenabled = true\n",
        )
        .unwrap();
        let e = c.validate().unwrap_err().to_string();
        assert!(e.contains("[sensing] runs over a link"), "{e}");
    }

    #[test]
    fn the_ledger_reads_back_rx_lines_only() {
        let dir = std::env::temp_dir().join(format!("csid-sensing-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(LEDGER_NAME);
        fs::write(
            &p,
            "event,kind,setup_id,instance_id,mono_ns,unix_ns,peer_tx_unix_ns,aux\n\
tx,si2sr,7,1,1000,1,0,0\n\
rx,sr2si,7,1,3000,2,1,500\n\
rx,setup_response,7,0,2000,2,1,0\n\
rx,bogus,7,0,2500,2,1,0\n",
        )
        .unwrap();
        let (ev, wall) = read_ledger(&p).unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].kind, Kind::SetupResponse);
        assert_eq!(ev[1].kind, Kind::Sr2Si);
        // Every line, tx included, contributes a clock pair.
        assert_eq!(wall.pts.len(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }
}

//! Link bring-up for associated captures (`capture.mode = "ap"` and `"sta"`).
//!
//! An associated capture needs a link before it has anything to hear. Until
//! 0.5.0 the link was the operator's: a supplicant somebody else ran. This
//! module lets a session own it instead — an access point on the AX210
//! (`[ap].manage`), a station association (`[sta].manage`), an address on the
//! link interface and a paced datagram stream to the peer (`[link]`).
//!
//! # Why the access point needs a procedure
//!
//! Measured on monad02 on 2026-12-02 (AX210, firmware 78, iax patch 0024 with
//! `options iwlwifi lar_disable=0`):
//!
//! - After a firmware start every 5 GHz channel is NO-IR and `hostapd` refuses
//!   it (`Frequency 5745 (primary) not allowed for AP mode, flags: ... NO-IR`).
//! - One scan on the station interface makes the firmware adopt the country of
//!   the beacons it hears. For SK that opened 5735-5835 MHz (channels 149-165)
//!   and left 5170-5250 MHz NO-IR.
//! - Or the firmware is told the country (`IWL_MVM_VENDOR_CMD_SET_COUNTRY`).
//!   For SK that opened the same five channels.
//! - The firmware restarts when the last interface of the radio goes down. A
//!   country learned from a scan is gone after that; a country set with the
//!   vendor command is replayed by the driver and stays. A reboot clears both.
//! - `hostapd` on the station interface cycles it, so with a scan-learned
//!   country it loses the country before the first beacon. With the station
//!   interface kept up and the access point on a second interface, `hostapd`
//!   reached `AP-ENABLED` every time, on both regulatory paths, from cold.
//!
//! So the order here is fixed: station interface up, AP interface created,
//! regulatory warm-up until the channel may initiate radiation, then `hostapd`.
//!
//! Everything a session starts it also stops. [`LinkGuard`] holds the child
//! processes and the undo commands, and its `Drop` runs them, so a session that
//! fails halfway leaves the radio as it found it.

use std::fs;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::caps::{self, Band, WidthCfg};
use crate::config::{ApConfig, DriverConfig, ExperimentConfig, LinkConfig, StaConfig};
use crate::radio::{self, ObservedLink, Tuning};
use crate::util;

/// UDP discard. Nothing listens there, which is the point: the datagram only
/// has to cross the air.
const TRAFFIC_PORT: u16 = 9;

/// Counters of the paced stream, readable while it runs.
#[derive(Debug, Default)]
pub struct TrafficStats {
    pub sent: AtomicU64,
    pub errors: AtomicU64,
    pub skipped: AtomicU64,
}

struct Traffic {
    stop: Arc<AtomicBool>,
    stats: Arc<TrafficStats>,
    handle: Option<JoinHandle<()>>,
}

/// Where a running dnsmasq keeps its lease file and its log (the workdir).
struct Dhcp {
    leases: PathBuf,
    log: PathBuf,
}

/// The session's copy of dnsmasq's log (errors only, `--quiet-dhcp`).
pub const DHCP_LOG_NAME: &str = "dnsmasq.log";

/// One lease dnsmasq held at close (`[ap].dhcp_range`, 0.7.0). The client's
/// hostname is in the lease file and is deliberately dropped: on a phone it is
/// often the owner's name.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DhcpLease {
    pub mac: String,
    pub ip: String,
    /// Lease expiry, Unix seconds; `None` for an infinite lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<u64>,
}

/// `dnsmasq` as a DHCP-only server on `iface`: no DNS (`--port=0`), an empty
/// router and DNS option, so a client gets an address and no default route,
/// and `--quiet-dhcp`, so no transaction (with its hostname) is logged.
///
/// Privileges: dnsmasq started as root drops to `--user` and `--group`. With
/// `--user=root` it keeps its uid, but any named group makes it call
/// `setgroups`/`setgid`, which need `CAP_SETGID`. `csid@.service` bounds the
/// unit to four capabilities without it, so `--group=root` failed with
/// "failed to change group-id to root: Operation not permitted" (monad02,
/// 2026-12-08). An empty `--group=` names no group, and dnsmasq then skips
/// the group change.
pub fn dnsmasq_args(iface: &str, range: &str, leases: &str, pid: &str) -> Vec<String> {
    [
        "--keep-in-foreground",
        "--log-facility=-",
        "--conf-file=/dev/null",
        "--port=0",
        "--bind-interfaces",
        "--except-interface=lo",
        "--dhcp-authoritative",
        "--quiet-dhcp",
        "--dhcp-option=3",
        "--dhcp-option=6",
        "--user=root",
        "--group=",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([
        format!("--interface={iface}"),
        format!("--dhcp-range={range}"),
        format!("--dhcp-leasefile={leases}"),
        format!("--pid-file={pid}"),
    ])
    .collect()
}

/// dnsmasq's lease file: `<expiry> <mac> <ip> <hostname> <client-id>` per
/// line. The hostname and client id are not kept.
pub fn parse_leases(text: &str) -> Vec<DhcpLease> {
    text.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (expiry, mac, ip) = (f.first()?, f.get(1)?, f.get(2)?);
            let expiry: u64 = expiry.parse().ok()?;
            Some(DhcpLease {
                mac: mac.to_string(),
                ip: ip.to_string(),
                expires_unix: (expiry != 0).then_some(expiry),
            })
        })
        .collect()
}

/// How often an access point session reads its station table and lease file.
pub const CLIENT_POLL: Duration = Duration::from_secs(10);

/// One client of the access point over the whole session (`summary.link_clients`).
///
/// `summary.dhcp_leases` is read at close only, so a phone that left an hour
/// before the close is not in it. This record is
/// built from a poll every [`CLIENT_POLL`] for the whole session, so every
/// client that associated or held a lease is listed with when. The same poll
/// keeps each station's last table row (`summary.link_stations`). Times are Unix
/// seconds on the node clock (no RTC: a clock step moves them). No hostname is
/// read or kept.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LinkClient {
    pub mac: String,
    /// The last address dnsmasq leased to it; absent without `[ap].dhcp_range`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    /// First and last poll that found it in the station table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_assoc_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assoc_unix: Option<u64>,
    /// Polls that found it associated; times [`CLIENT_POLL`] is about the time
    /// it spent associated.
    #[serde(default)]
    pub assoc_polls: u64,
    /// Associations seen: absent at the previous poll, or a `connected time`
    /// below the previous one (it left and came back between two polls).
    #[serde(default)]
    pub associations: u64,
    /// First and last poll that found a lease for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_lease_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_lease_unix: Option<u64>,
    /// Largest `rx packets` the station table showed. The counter restarts at
    /// each association, so with `associations > 1` this is the largest one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_packets_max: Option<u64>,
}

/// The session's client history, fed one poll at a time.
#[derive(Debug, Default)]
pub struct ClientLog {
    clients: std::collections::BTreeMap<String, LinkClient>,
    /// `connected time` per MAC at the previous poll; absent = not associated.
    previous: std::collections::HashMap<String, u64>,
    /// The last station-table row per MAC, stamped with the poll that read it.
    /// `None` until a read of the table succeeds.
    stations: Option<std::collections::BTreeMap<String, StationInfo>>,
}

impl ClientLog {
    fn entry(&mut self, mac: &str) -> &mut LinkClient {
        self.clients
            .entry(mac.to_string())
            .or_insert_with(|| LinkClient {
                mac: mac.to_string(),
                ..LinkClient::default()
            })
    }

    /// Merge one poll: the station table and the leases read at `now_unix`.
    /// `stations` is `None` when the table could not be read. That poll says
    /// nothing about who is associated, so it neither ends an association nor
    /// starts one at the next poll.
    pub fn observe(
        &mut self,
        now_unix: u64,
        stations: Option<&[StationInfo]>,
        leases: &[DhcpLease],
    ) {
        if let Some(stations) = stations {
            self.observe_stations(now_unix, stations);
        }
        for lease in leases {
            let mac = lease.mac.to_ascii_lowercase();
            if mac.is_empty() {
                continue;
            }
            let c = self.entry(&mac);
            c.ip = Some(lease.ip.clone());
            c.first_lease_unix.get_or_insert(now_unix);
            c.last_lease_unix = Some(now_unix);
        }
    }

    fn observe_stations(&mut self, now_unix: u64, stations: &[StationInfo]) {
        let mut seen = std::collections::HashMap::new();
        self.stations.get_or_insert_with(Default::default);
        for st in stations {
            let mac = st.mac.to_ascii_lowercase();
            if mac.is_empty() {
                continue;
            }
            let connected = st.connected_s.unwrap_or(0);
            let new_association = match self.previous.get(&mac) {
                None => true,
                Some(&prev) => connected < prev,
            };
            let c = self.entry(&mac);
            c.first_assoc_unix.get_or_insert(now_unix);
            c.last_assoc_unix = Some(now_unix);
            c.assoc_polls += 1;
            if new_association {
                c.associations += 1;
            }
            if let Some(rx) = st.rx_packets {
                c.rx_packets_max = Some(c.rx_packets_max.map_or(rx, |m| m.max(rx)));
            }
            if let Some(rows) = self.stations.as_mut() {
                rows.insert(
                    mac.clone(),
                    StationInfo {
                        mac: mac.clone(),
                        last_seen_unix: Some(now_unix),
                        ..st.clone()
                    },
                );
            }
            seen.insert(mac, connected);
        }
        self.previous = seen;
    }

    /// Every client seen so far, ordered by MAC.
    pub fn clients(&self) -> Vec<LinkClient> {
        self.clients.values().cloned().collect()
    }

    /// The last row of every station seen so far, ordered by MAC. `None` when
    /// no poll could read the table; `Some(empty)` when it was read and never
    /// listed a station.
    pub fn stations(&self) -> Option<Vec<StationInfo>> {
        self.stations
            .as_ref()
            .map(|rows| rows.values().cloned().collect())
    }
}

/// What the client log of a session leaves in the sidecar.
#[derive(Debug, Default)]
pub struct ClientHistory {
    /// `summary.link_clients`.
    pub clients: Vec<LinkClient>,
    /// `summary.link_stations`, see [`ClientLog::stations`].
    pub stations: Option<Vec<StationInfo>>,
}

/// The running poll of [`ClientLog`] (an access point session).
struct ClientPoll {
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<ClientLog>>,
    handle: Option<JoinHandle<()>>,
    iface: String,
    leases: Option<PathBuf>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One poll: the station table and, with DHCP, the lease file.
fn poll_clients(iface: &str, leases: Option<&std::path::Path>, log: &Mutex<ClientLog>) {
    let stations = read_stations(iface);
    let leases = leases
        .map(|p| parse_leases(&fs::read_to_string(p).unwrap_or_default()))
        .unwrap_or_default();
    if let Ok(mut l) = log.lock() {
        l.observe(unix_now(), stations.as_deref(), &leases);
    }
}

fn parse_cidr(cidr: &str) -> Option<(u32, u32)> {
    let (ip, prefix) = cidr.split_once('/')?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    let prefix: u32 = prefix.parse().ok().filter(|p| *p <= 32)?;
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    Some((u32::from(ip) & mask, mask))
}

/// The first `(interface, address)` in `ip -o -4 addr show` output, on an
/// interface other than `iface` (loopback excluded), whose subnet overlaps
/// `cidr`'s. Two subnets overlap when the wider mask maps both to one network.
pub fn overlapping_address(ip_output: &str, iface: &str, cidr: &str) -> Option<(String, String)> {
    let (net, mask) = parse_cidr(cidr)?;
    for line in ip_output.lines() {
        // `2: wlan0    inet 10.0.0.5/24 brd ... scope global wlan0`
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(dev), Some(pos)) = (f.get(1), f.iter().position(|w| *w == "inet")) else {
            continue;
        };
        let dev = dev.trim_end_matches(':');
        if dev == iface || dev == "lo" {
            continue;
        }
        let Some(addr) = f.get(pos + 1) else { continue };
        let Some((onet, omask)) = parse_cidr(addr) else {
            continue;
        };
        let wide = mask & omask;
        if net & wide == onet & wide {
            return Some((dev.to_string(), addr.to_string()));
        }
    }
    None
}

/// Owns everything a session started for its link, and undoes it on drop.
pub struct LinkGuard {
    children: Vec<(String, Child)>,
    /// Commands to run at teardown, last added first.
    undo: Vec<Vec<String>>,
    workdir: Option<PathBuf>,
    traffic: Option<Traffic>,
    dhcp: Option<Dhcp>,
    clients: Option<ClientPoll>,
}

impl LinkGuard {
    /// A guard that owns nothing yet (observe-only sessions still use it for
    /// the address and the traffic stream).
    pub fn empty() -> Self {
        LinkGuard {
            children: Vec::new(),
            undo: Vec::new(),
            workdir: None,
            traffic: None,
            dhcp: None,
            clients: None,
        }
    }

    /// Poll the access point's station table (and the lease file, when
    /// [`LinkGuard::start_dhcp`] ran first) every [`CLIENT_POLL`] for the
    /// session. Call after `start_dhcp`, so the poll knows the lease file.
    pub fn start_client_log(&mut self, iface: &str) -> Result<()> {
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(ClientLog::default()));
        let leases = self.dhcp.as_ref().map(|d| d.leases.clone());
        let (t_stop, t_log, t_iface, t_leases) =
            (stop.clone(), log.clone(), iface.to_string(), leases.clone());
        let handle = thread::Builder::new()
            .name("csid-link-clients".into())
            .spawn(move || {
                while !t_stop.load(Ordering::Relaxed) {
                    poll_clients(&t_iface, t_leases.as_deref(), &t_log);
                    // Sleep in short steps, so a stop is seen within a second.
                    let until = Instant::now() + CLIENT_POLL;
                    while Instant::now() < until && !t_stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })
            .context("spawning the client poll thread")?;
        tracing::info!(iface, poll_s = CLIENT_POLL.as_secs(), "client log started");
        self.clients = Some(ClientPoll {
            stop,
            log,
            handle: Some(handle),
            iface: iface.to_string(),
            leases,
        });
        Ok(())
    }

    /// Stop the poll, take one last reading and return every client of the
    /// session with its last station-table row. Call while the access point
    /// (and dnsmasq) still run. `None` when no client log was started.
    pub fn finish_clients(&mut self) -> Option<ClientHistory> {
        let mut p = self.clients.take()?;
        p.stop.store(true, Ordering::Relaxed);
        if let Some(h) = p.handle.take() {
            let _ = h.join();
        }
        poll_clients(&p.iface, p.leases.as_deref(), &p.log);
        let history = p
            .log
            .lock()
            .map(|l| ClientHistory {
                clients: l.clients(),
                stations: l.stations(),
            })
            .unwrap_or_default();
        if history.stations.is_none() {
            tracing::warn!(iface = %p.iface, "the station table was never read");
        }
        tracing::info!(clients = history.clients.len(), "client log finished");
        Some(history)
    }

    /// Run dnsmasq on `iface` for the session (`[ap].dhcp_range`). Call after
    /// [`LinkGuard::configure_address`]: `--bind-interfaces` binds to the
    /// interface's address. Stopped with the guard, like `hostapd`.
    pub fn start_dhcp(&mut self, iface: &str, range: &str) -> Result<()> {
        let dir = self.workdir()?;
        let leases = dir.join("dnsmasq.leases");
        let log = dir.join(DHCP_LOG_NAME);
        let pid = dir.join("dnsmasq.pid");
        let args = dnsmasq_args(
            iface,
            range,
            &leases.to_string_lossy(),
            &pid.to_string_lossy(),
        );
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut child = spawn_logged("dnsmasq", &argv, &log)?;
        // A bad range or a busy port ends dnsmasq at once; give it the time
        // to say so, and fail the session with its reason.
        thread::sleep(Duration::from_millis(500));
        if let Ok(Some(status)) = child.try_wait() {
            anyhow::bail!("dnsmasq exited ({status}) on {iface}: {}", log_tail(&log));
        }
        self.children.push(("dnsmasq".to_string(), child));
        self.dhcp = Some(Dhcp { leases, log });
        tracing::info!(iface, range, "DHCP server started");
        Ok(())
    }

    /// The leases held now, and dnsmasq's log copied into `session_dir`.
    /// `None` when the session runs no DHCP server; `Some(empty)` when it ran
    /// and no lease is held.
    pub fn finish_dhcp(&self, session_dir: &std::path::Path) -> Option<Vec<DhcpLease>> {
        let d = self.dhcp.as_ref()?;
        if let Err(e) = fs::copy(&d.log, session_dir.join(DHCP_LOG_NAME)) {
            tracing::warn!(error = %e, "copying the dnsmasq log failed");
        }
        Some(parse_leases(
            &fs::read_to_string(&d.leases).unwrap_or_default(),
        ))
    }

    fn undo_with(&mut self, cmd: &[&str]) {
        self.undo.push(cmd.iter().map(|s| s.to_string()).collect());
    }

    fn workdir(&mut self) -> Result<PathBuf> {
        if let Some(d) = &self.workdir {
            return Ok(d.clone());
        }
        let dir = PathBuf::from(format!("/run/csid/link-{}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The configuration files in here carry a passphrase.
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        self.workdir = Some(dir.clone());
        Ok(dir)
    }

    /// Put `link.address` on `iface` for the session.
    ///
    /// Refused when the link's subnet overlaps an address on any other
    /// interface: the connected route `ip addr` adds for the link would then
    /// shadow that interface's route, and if it is the management link the
    /// node drops off the network for the session. The management network is
    /// whatever `wlan0` roamed to, so this is checked here, per session.
    pub fn configure_address(&mut self, iface: &str, link: &LinkConfig) -> Result<()> {
        if link.address.is_empty() {
            return Ok(());
        }
        let addrs = util::run_opt("ip", &["-o", "-4", "addr", "show"]).unwrap_or_default();
        if let Some((other, cidr)) = overlapping_address(&addrs, iface, &link.address) {
            anyhow::bail!(
                "link.address {} overlaps {cidr} on {other}: its route would shadow {other}'s \
                 and, on the management interface, cut the node off. Pick another subnet.",
                link.address
            );
        }
        util::run("ip", &["addr", "replace", &link.address, "dev", iface])
            .with_context(|| format!("putting {} on {iface}", link.address))?;
        self.undo_with(&["ip", "addr", "del", &link.address, "dev", iface]);
        tracing::info!(iface, address = %link.address, "link address set");
        Ok(())
    }

    /// Start the paced datagram stream to `link.peer` (no-op at 0 Hz).
    pub fn start_traffic(&mut self, link: &LinkConfig) -> Result<()> {
        if link.traffic_hz == 0 {
            return Ok(());
        }
        let local: Ipv4Addr = link
            .address
            .split('/')
            .next()
            .unwrap_or_default()
            .parse()
            .context("link.address")?;
        let peer: Ipv4Addr = link.peer.parse().context("link.peer")?;
        // Bound to the link's own address, so the datagrams cannot leave
        // through the management radio's default route.
        let sock = UdpSocket::bind(SocketAddrV4::new(local, 0))
            .with_context(|| format!("binding the traffic socket to {local}"))?;
        let dest = SocketAddrV4::new(peer, TRAFFIC_PORT);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(TrafficStats::default());
        let (hz, bytes) = (link.traffic_hz, link.payload_bytes);
        let (t_stop, t_stats) = (stop.clone(), stats.clone());
        let handle = thread::Builder::new()
            .name("csid-link-traffic".into())
            .spawn(move || pace(sock, dest, hz, bytes, t_stop, t_stats))
            .context("spawning the traffic thread")?;
        tracing::info!(%peer, rate_hz = hz, payload_bytes = bytes, "link traffic started");
        self.traffic = Some(Traffic {
            stop,
            stats,
            handle: Some(handle),
        });
        Ok(())
    }

    /// `(sent, errors, skipped)` of the paced stream so far.
    pub fn traffic_counts(&self) -> Option<(u64, u64, u64)> {
        self.traffic.as_ref().map(|t| {
            (
                t.stats.sent.load(Ordering::Relaxed),
                t.stats.errors.load(Ordering::Relaxed),
                t.stats.skipped.load(Ordering::Relaxed),
            )
        })
    }
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        // An error path that never reached `finish_clients`: stop the poll.
        if let Some(mut p) = self.clients.take() {
            p.stop.store(true, Ordering::Relaxed);
            if let Some(h) = p.handle.take() {
                let _ = h.join();
            }
        }
        if let Some(mut t) = self.traffic.take() {
            t.stop.store(true, Ordering::Relaxed);
            if let Some(h) = t.handle.take() {
                let _ = h.join();
            }
            tracing::info!(
                sent = t.stats.sent.load(Ordering::Relaxed),
                errors = t.stats.errors.load(Ordering::Relaxed),
                skipped = t.stats.skipped.load(Ordering::Relaxed),
                "link traffic stopped"
            );
        }
        for (name, mut child) in self.children.drain(..).rev() {
            stop_child(&name, &mut child);
        }
        for cmd in self.undo.drain(..).rev() {
            let args: Vec<&str> = cmd[1..].iter().map(String::as_str).collect();
            if let Err(e) = util::run(&cmd[0], &args) {
                tracing::warn!(command = %cmd.join(" "), error = %e, "link teardown step failed (continuing)");
            }
        }
        if let Some(dir) = self.workdir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// SIGTERM, a grace period, then SIGKILL. Both daemons clean their interface
/// state up on SIGTERM, which a plain `kill()` (SIGKILL) would skip.
fn stop_child(name: &str, child: &mut Child) {
    let _ = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    tracing::info!(process = name, "link process stopped");
}

/// Absolute-deadline pacing: a slot that was missed is skipped, never sent
/// late in a bunch (the same rule as the monitor-mode injector).
fn pace(
    sock: UdpSocket,
    dest: SocketAddrV4,
    hz: u32,
    bytes: usize,
    stop: Arc<AtomicBool>,
    stats: Arc<TrafficStats>,
) {
    let period = Duration::from_nanos(1_000_000_000 / u64::from(hz.max(1)));
    let mut payload = vec![0u8; bytes.max(16)];
    payload[..8].copy_from_slice(b"CSIDLINK");
    let start = Instant::now();
    let mut slot: u64 = 0;
    while !stop.load(Ordering::Relaxed) {
        let due = start + period.mul_f64(slot as f64);
        let now = Instant::now();
        if due > now {
            thread::sleep(due - now);
        } else if now - due > period {
            // Late by more than a slot: jump to the current one.
            let behind = ((now - due).as_nanos() / period.as_nanos().max(1)) as u64;
            stats.skipped.fetch_add(behind, Ordering::Relaxed);
            slot += behind;
            continue;
        }
        payload[8..16].copy_from_slice(&slot.to_le_bytes());
        match sock.send_to(&payload, dest) {
            Ok(_) => stats.sent.fetch_add(1, Ordering::Relaxed),
            Err(_) => stats.errors.fetch_add(1, Ordering::Relaxed),
        };
        slot += 1;
    }
}

fn interface_is_up(iface: &str) -> bool {
    fs::read_to_string(format!("/sys/class/net/{iface}/flags"))
        .ok()
        .and_then(|s| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok())
        .is_some_and(|flags| flags & 1 == 1)
}

/// Bring `iface` up, and remember to take it down again if it was down.
fn ensure_up(guard: &mut LinkGuard, iface: &str) -> Result<()> {
    if !radio::interface_exists(iface) {
        anyhow::bail!("interface {iface} does not exist");
    }
    if !interface_is_up(iface) {
        util::run("ip", &["link", "set", iface, "up"])
            .with_context(|| format!("bringing {iface} up"))?;
        guard.undo_with(&["ip", "link", "set", iface, "down"]);
    }
    Ok(())
}

/// May the radio initiate radiation on `freq_mhz`? Read from the text of
/// `iw phy <phy> channels`. `None` when the frequency is not listed at all.
pub fn channel_initiates(channels_text: &str, freq_mhz: u32) -> Option<bool> {
    let needle_a = format!("* {freq_mhz} MHz");
    let needle_b = format!("* {freq_mhz}.0 MHz");
    let mut lines = channels_text.lines();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if !(t.starts_with(&needle_a) || t.starts_with(&needle_b)) {
            continue;
        }
        if t.contains("(disabled)") {
            return Some(false);
        }
        for detail in lines.by_ref() {
            let d = detail.trim_start();
            if d.starts_with('*') || d.starts_with("Band ") {
                break;
            }
            if d.starts_with("No IR") || d.starts_with("Radar detection") {
                return Some(false);
            }
        }
        return Some(true);
    }
    None
}

fn read_channels(wiphy: u32) -> String {
    util::run_opt("iw", &["phy", &format!("phy{wiphy}"), "channels"]).unwrap_or_default()
}

/// Make the firmware permit an access point on `freq_mhz`, or fail.
fn warm_up_regulatory(
    ap: &ApConfig,
    driver: &DriverConfig,
    station: &str,
    wiphy: u32,
    freq_mhz: u32,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(ap.warmup_timeout_s);
    let mut country_sent = false;
    let mut scans = 0u32;
    loop {
        match channel_initiates(&read_channels(wiphy), freq_mhz) {
            Some(true) => {
                tracing::info!(
                    freq_mhz,
                    scans,
                    country_sent,
                    regdomain = ?radio::regdomain(),
                    "regulatory warm-up done: the channel may initiate radiation"
                );
                return Ok(());
            }
            None => anyhow::bail!(
                "{freq_mhz} MHz is not a channel of phy{wiphy} (`iw phy phy{wiphy} channels`)"
            ),
            Some(false) => {}
        }
        if Instant::now() >= deadline || ap.regulatory == "none" {
            anyhow::bail!(
                "{freq_mhz} MHz is still NO-IR (or radar) on phy{wiphy} after {scans} scan(s), \
                 regulatory = {:?}. The AX210 firmware permits an access point only where its \
                 own country table allows initiating radiation; on 2026-12-02 in SK that was \
                 channels 149-165 and not 36-48. Check `iw reg get` for the self-managed phy — \
                 if there is none, the driver runs with the LAR bypass (`lar_disable=1`).",
                ap.regulatory
            );
        }
        if ap.regulatory == "country" && !country_sent {
            crate::source::set_country(driver, station, &ap.country)?;
            country_sent = true;
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        // `scan`, and the fallback of `country` when the firmware's table for
        // that country still keeps the channel passive until it hears beacons.
        scans += 1;
        if let Err(e) = util::run("iw", &["dev", station, "scan"]) {
            tracing::debug!(error = %e, "warm-up scan failed (retrying)");
        }
        thread::sleep(Duration::from_secs(2));
    }
}

/// The `hostapd` configuration for a managed access point.
pub fn hostapd_config(ap: &ApConfig, band: Band, channel: u32, width: WidthCfg) -> Result<String> {
    let freq = caps::channel_to_freq(band, channel)
        .ok_or_else(|| anyhow::anyhow!("channel {channel} has no frequency in this band"))?;
    let (hw_mode, five) = match band {
        Band::Ghz24 => ("g", false),
        Band::Ghz5 => ("a", true),
        Band::Ghz6 => anyhow::bail!("a managed access point on 6 GHz is not implemented"),
    };
    let vht = five && matches!(ap.phy.as_str(), "vht" | "he");
    let he = ap.phy == "he";

    let mut c = String::new();
    let mut put = |k: &str, v: &str| {
        c.push_str(k);
        c.push('=');
        c.push_str(v);
        c.push('\n');
    };
    put("interface", &ap.interface);
    put("driver", "nl80211");
    put("ssid", &ap.ssid);
    put("hw_mode", hw_mode);
    put("channel", &channel.to_string());
    put("beacon_int", "100");
    put("wmm_enabled", "1");
    if ap.ftm_responder {
        put("ftm_responder", "1");
    }

    // The 40 MHz half the primary channel sits in decides HT40+ or HT40-.
    let ht40 = |plus: bool| if plus { "[HT40+]" } else { "[HT40-]" };
    match width {
        WidthCfg::Noht => {}
        WidthCfg::Ht20 => put("ieee80211n", "1"),
        WidthCfg::Ht40Plus | WidthCfg::Ht40Minus => {
            put("ieee80211n", "1");
            put(
                "ht_capab",
                &format!(
                    "{}[SHORT-GI-20][SHORT-GI-40]",
                    ht40(width == WidthCfg::Ht40Plus)
                ),
            );
        }
        WidthCfg::W80 => {
            if !vht {
                anyhow::bail!("an 80 MHz access point needs 5 GHz and ap.phy = \"vht\" or \"he\"");
            }
            let center = caps::center_freq(band, channel, width)?
                .ok_or_else(|| anyhow::anyhow!("no 80 MHz centre for channel {channel}"))?;
            // Primary at -30 or +10 MHz from the centre is the lower channel
            // of its 40 MHz pair.
            let plus = matches!(freq as i64 - center as i64, -30 | 10);
            let seg0 = ((center - 5000) / 5).to_string();
            put("ieee80211n", "1");
            put(
                "ht_capab",
                &format!("{}[SHORT-GI-20][SHORT-GI-40]", ht40(plus)),
            );
            put("vht_oper_chwidth", "1");
            put("vht_oper_centr_freq_seg0_idx", &seg0);
            put("vht_capab", "[SHORT-GI-80]");
            if he {
                put("he_oper_chwidth", "1");
                put("he_oper_centr_freq_seg0_idx", &seg0);
            }
        }
        WidthCfg::W160 | WidthCfg::W320 => anyhow::bail!(
            "a managed access point wider than 80 MHz is not implemented: the 160 MHz blocks \
             of 5 GHz include radar channels, which the AX210 firmware keeps NO-IR"
        ),
    }
    if width != WidthCfg::Noht {
        if vht {
            put("ieee80211ac", "1");
        }
        if he {
            put("ieee80211ax", "1");
        }
    }
    put("wpa", "2");
    put("wpa_key_mgmt", "WPA-PSK");
    put("rsn_pairwise", "CCMP");
    put("wpa_passphrase", &ap.passphrase);
    Ok(c)
}

/// The `wpa_supplicant` configuration for a managed association.
pub fn supplicant_config(sta: &StaConfig, freq_mhz: u32) -> String {
    let mut c = String::from("network={\n");
    c.push_str(&format!("    ssid=\"{}\"\n", sta.ssid));
    c.push_str(&format!("    psk=\"{}\"\n", sta.passphrase));
    c.push_str("    key_mgmt=WPA-PSK\n");
    if !sta.bssid.is_empty() {
        c.push_str(&format!("    bssid={}\n", sta.bssid));
    }
    c.push_str(&format!(
        "    scan_freq={freq_mhz}\n    freq_list={freq_mhz}\n}}\n"
    ));
    c
}

fn write_private(path: &PathBuf, text: &str) -> Result<()> {
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn spawn_logged(program: &str, args: &[&str], log: &PathBuf) -> Result<Child> {
    let out = fs::File::create(log).with_context(|| format!("creating {}", log.display()))?;
    let err = out.try_clone()?;
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .with_context(|| format!("spawning `{program} {}`", args.join(" ")))
}

/// What one cached scan says about a network: the BSS entries on `freq_mhz`,
/// and the first entry that carries `ssid` (its signal in dBm and frequency).
#[derive(Debug, Default, PartialEq)]
pub struct ScanSighting {
    /// How many BSS entries the cache holds on `freq_mhz`. Zero with a
    /// non-empty cache means the radio did not hear that channel at all.
    pub bss_on_freq: u32,
    /// The wanted network was in the cache.
    pub seen: bool,
    pub signal_dbm: Option<f64>,
    pub freq_mhz: Option<u32>,
}

/// Read `iw dev <iface> scan dump` for `ssid` and `freq_mhz`.
pub fn scan_sighting(dump: &str, ssid: &str, freq_mhz: u32) -> ScanSighting {
    let mut out = ScanSighting::default();
    // One block per `BSS <mac>` line; fields are indented under it.
    let mut blocks: Vec<(Option<u32>, Option<f64>, Option<String>)> = Vec::new();
    for line in dump.lines() {
        let t = line.trim();
        if line.starts_with("BSS ") {
            blocks.push((None, None, None));
            continue;
        }
        let Some(b) = blocks.last_mut() else { continue };
        if let Some(v) = t.strip_prefix("freq:") {
            b.0 = v.trim().split('.').next().and_then(|f| f.parse().ok());
        } else if let Some(v) = t.strip_prefix("signal:") {
            b.1 = v.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(v) = t.strip_prefix("SSID:") {
            if b.2.is_none() {
                b.2 = Some(v.trim().to_string());
            }
        }
    }
    for (freq, signal, name) in blocks {
        if freq == Some(freq_mhz) {
            out.bss_on_freq += 1;
        }
        if !out.seen && name.as_deref() == Some(ssid) {
            out.seen = true;
            out.signal_dbm = signal;
            out.freq_mhz = freq;
        }
    }
    out
}

/// Log why a station did not associate, as one structured journald event.
///
/// The supplicant's log lives in the guard's work directory, which the guard
/// deletes when it drops, so without this event the only trace of a failed
/// association is the eight-line tail in the error. On 2026-12-11 that tail was
/// one line ("Successfully initialized wpa_supplicant") and nothing said whether
/// the station had heard the access point. The fields reach Loki as structured
/// metadata through the node's Alloy journal job.
fn log_association_failure(iface: &str, ssid: &str, freq_mhz: u32, log: &PathBuf, why: &str) {
    let supplicant = fs::read_to_string(log).unwrap_or_default();
    let supplicant: String = supplicant
        .lines()
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .take(8000)
        .collect();
    let dump = util::run_opt("iw", &["dev", iface, "scan", "dump"]).unwrap_or_default();
    let sighting = scan_sighting(&dump, ssid, freq_mhz);
    let initiates = radio::phy_index(iface)
        .ok()
        .and_then(|wiphy| channel_initiates(&read_channels(wiphy), freq_mhz));
    let link_now = util::run_opt("iw", &["dev", iface, "link"]).unwrap_or_default();
    tracing::error!(
        iface,
        ssid,
        freq_mhz,
        why,
        bss_seen = sighting.seen,
        bss_signal_dbm = ?sighting.signal_dbm,
        bss_freq_mhz = ?sighting.freq_mhz,
        bss_on_freq = sighting.bss_on_freq,
        channel_initiates = ?initiates,
        regdomain = ?radio::regdomain(),
        link_now = %link_now.lines().next().unwrap_or("").trim(),
        supplicant_log = %supplicant,
        "station association failed"
    );
}

fn log_tail(log: &PathBuf) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(8)..].join(" | ")
}

/// What `iw dev <iface> info` says about an interface in AP mode.
pub fn parse_ap_info(text: &str) -> (bool, Option<String>, Option<String>) {
    let mut is_ap = false;
    let mut ssid = None;
    let mut addr = None;
    for line in text.lines() {
        let t = line.trim();
        if t == "type AP" {
            is_ap = true;
        } else if let Some(s) = t.strip_prefix("ssid ") {
            ssid = Some(s.to_string());
        } else if let Some(a) = t.strip_prefix("addr ") {
            addr = Some(a.to_string());
        }
    }
    (is_ap, ssid, addr)
}

/// Read the access point that runs on `ap.interface`. `None` while it does
/// not beacon (no SSID or no channel yet).
pub fn read_ap(ap: &ApConfig) -> Result<Option<ObservedLink>> {
    let iface = ap.interface.as_str();
    let info_text = util::run_opt("iw", &["dev", iface, "info"]).unwrap_or_default();
    let (is_ap, ssid, addr) = parse_ap_info(&info_text);
    let info = radio::parse_iw_info(&info_text);
    let (Some(freq), Some(bssid), Some(ssid)) = (info.control_freq_mhz, addr, ssid) else {
        return Ok(None);
    };
    if !is_ap {
        return Ok(None);
    }
    let (band, _channel) = caps::freq_to_channel(freq).ok_or_else(|| {
        anyhow::anyhow!("{iface} is on {freq} MHz, which is not a channel this build knows")
    })?;
    let width_mhz = info.width_mhz.unwrap_or(20);
    let width =
        WidthCfg::from_observed(width_mhz, freq, info.center_freq_mhz).ok_or_else(|| {
            anyhow::anyhow!(
                "{iface} reports a {width_mhz} MHz access point this build has no width token for"
            )
        })?;
    Ok(Some(ObservedLink {
        bssid,
        ssid: Some(ssid),
        tuning: Tuning {
            band,
            freq,
            center: width
                .needs_center()
                .then_some(info.center_freq_mhz)
                .flatten(),
            width,
        },
        width_mhz,
    }))
}

/// Read the access point an `ap` session captures on, and refuse the wrong one.
pub fn observe_ap(ap: &ApConfig) -> Result<ObservedLink> {
    let link = read_ap(ap)?.ok_or_else(|| {
        anyhow::anyhow!(
            "{} is not a beaconing access point, so an AP-mode capture has no stations to \
             hear. Start one (hostapd), or set ap.manage = true.",
            ap.interface
        )
    })?;
    if !ap.ssid.is_empty() && link.ssid.as_deref() != Some(ap.ssid.as_str()) {
        anyhow::bail!(
            "{} runs SSID {:?}, and the profile requires {:?}",
            ap.interface,
            link.ssid,
            ap.ssid
        );
    }
    tracing::info!(
        iface = %ap.interface,
        bssid = %link.bssid,
        ssid = ?link.ssid,
        freq = link.tuning.freq,
        width_mhz = link.width_mhz,
        center = ?link.tuning.center,
        "AP-mode capture: channel and width observed off the access point"
    );
    Ok(link)
}

/// Create the AP interface, warm the regulatory state up and run `hostapd`.
pub fn bring_up_ap(cfg: &ExperimentConfig, driver: &DriverConfig) -> Result<LinkGuard> {
    let ap = &cfg.ap;
    let station = cfg.radio.interface.as_str();
    let band = caps::resolve_band(&cfg.radio)?;
    let freq = caps::channel_to_freq(band, cfg.radio.channel)
        .ok_or_else(|| anyhow::anyhow!("channel {} has no frequency", cfg.radio.channel))?;
    let conf = hostapd_config(ap, band, cfg.radio.channel, cfg.radio.width)?;

    let mut guard = LinkGuard::empty();
    // The station interface stays up for the whole session: it is what keeps
    // the firmware, and with it the learned country, alive.
    ensure_up(&mut guard, station)?;
    let wiphy = radio::phy_index(station)?;

    if !radio::interface_exists(&ap.interface) {
        util::run(
            "iw",
            &[
                "dev",
                station,
                "interface",
                "add",
                &ap.interface,
                "type",
                "__ap",
            ],
        )
        .with_context(|| format!("creating the AP interface {} on {station}", ap.interface))?;
        guard.undo_with(&["iw", "dev", &ap.interface, "del"]);
    }

    warm_up_regulatory(ap, driver, station, wiphy, freq)?;

    let dir = guard.workdir()?;
    let conf_path = dir.join("hostapd.conf");
    let log_path = dir.join("hostapd.log");
    write_private(&conf_path, &conf)?;
    let child = spawn_logged("hostapd", &[&conf_path.to_string_lossy()], &log_path)?;
    guard.children.push(("hostapd".to_string(), child));

    // A 40/80 MHz access point scans for overlapping networks before its
    // first beacon, so this takes several seconds.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some((_, child)) = guard.children.last_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                anyhow::bail!(
                    "hostapd exited ({status}) before the access point came up: {}",
                    log_tail(&log_path)
                );
            }
        }
        if read_ap(ap)?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "hostapd did not bring {} up within 30 s: {}",
                ap.interface,
                log_tail(&log_path)
            );
        }
        thread::sleep(Duration::from_millis(500));
    }
    tracing::info!(
        iface = %ap.interface,
        ssid = %ap.ssid,
        freq,
        width = cfg.radio.width.iw_token(),
        phy = %ap.phy,
        "access point up"
    );
    Ok(guard)
}

/// One associated station, from `iw dev <ap> station dump` (0.6.0).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StationInfo {
    pub mac: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_packets: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_packets: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_retries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_failed: Option<u64>,
    /// Last frame's signal, dBm (the first number of the `signal:` line).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_dbm: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_avg_dbm: Option<i32>,
    /// The driver's own wording, e.g. `1200.9 MBit/s 80MHz HE-MCS 11 HE-NSS 2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_bitrate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_bitrate: Option<String>,
    /// 0.13.0, `summary.link_stations` only: the poll that read this row, Unix
    /// seconds on the node clock. The other fields are as of this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_unix: Option<u64>,
}

/// Parse `iw dev <iface> station dump`. Unknown lines are ignored, so a newer
/// `iw` with more fields still parses.
pub fn parse_station_dump(text: &str) -> Vec<StationInfo> {
    let mut out: Vec<StationInfo> = Vec::new();
    let first_num = |v: &str| {
        v.split_whitespace()
            .next()
            .and_then(|n| n.parse::<i64>().ok())
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Station ") {
            out.push(StationInfo {
                mac: rest
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                ..StationInfo::default()
            });
            continue;
        }
        let Some(st) = out.last_mut() else { continue };
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim();
        let u = || first_num(value).and_then(|n| u64::try_from(n).ok());
        match key.trim() {
            "connected time" => st.connected_s = u(),
            "inactive time" => st.inactive_ms = u(),
            "rx packets" => st.rx_packets = u(),
            "tx packets" => st.tx_packets = u(),
            "tx retries" => st.tx_retries = u(),
            "tx failed" => st.tx_failed = u(),
            "signal" => st.signal_dbm = first_num(value).map(|n| n as i32),
            "signal avg" => st.signal_avg_dbm = first_num(value).map(|n| n as i32),
            "tx bitrate" => st.tx_bitrate = Some(value.to_string()),
            "rx bitrate" => st.rx_bitrate = Some(value.to_string()),
            _ => {}
        }
    }
    out
}

/// The stations on `iface` now: `None` when `iw` fails, `Some(empty)` when it
/// lists none.
pub fn read_stations(iface: &str) -> Option<Vec<StationInfo>> {
    util::run_opt("iw", &["dev", iface, "station", "dump"]).map(|t| parse_station_dump(&t))
}

/// `Power save: on` / `off` from `iw dev <iface> get power_save`.
pub fn parse_power_save(text: &str) -> Option<&'static str> {
    match text.trim().strip_prefix("Power save:")?.trim() {
        "on" => Some("on"),
        "off" => Some("off"),
        _ => None,
    }
}

impl LinkGuard {
    /// Fix the transmit power of the link interface and give it back to the
    /// driver (`txpower auto`) at close.
    pub fn set_tx_power(&mut self, iface: &str, dbm: u32) -> Result<()> {
        set_tx_power(iface, dbm)?;
        self.undo_with(&["iw", "dev", iface, "set", "txpower", "auto"]);
        Ok(())
    }
}

/// Fix the transmit power of a link interface, in dBm.
pub fn set_tx_power(iface: &str, dbm: u32) -> Result<()> {
    util::run(
        "iw",
        &[
            "dev",
            iface,
            "set",
            "txpower",
            "fixed",
            &(dbm * 100).to_string(),
        ],
    )
    .with_context(|| format!("setting {dbm} dBm on {iface}"))?;
    tracing::info!(iface, tx_power_dbm = dbm, "link transmit power fixed");
    Ok(())
}

/// The `txpower` line of `iw dev <iface> info`, in dBm.
pub fn parse_tx_power_dbm(info_text: &str) -> Option<f64> {
    info_text.lines().find_map(|l| {
        l.trim()
            .strip_prefix("txpower ")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

/// The transmit power the interface reports now, in dBm.
pub fn read_tx_power_dbm(iface: &str) -> Option<f64> {
    parse_tx_power_dbm(&util::run_opt("iw", &["dev", iface, "info"])?)
}

/// The regulatory lines `iw reg get` prints for one wiphy: whether the phy is
/// self-managed (LAR on) and the country it holds. `None` when the phy has no
/// section of its own, which is what the LAR bypass looks like.
pub fn parse_phy_regdom(reg_text: &str, wiphy: u32) -> Option<(bool, String)> {
    let header = format!("phy#{wiphy}");
    let mut lines = reg_text.lines();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t == header || t.starts_with(&format!("{header} ")) {
            let self_managed = t.contains("self-managed");
            let country = lines
                .next()
                .and_then(|l| l.trim().strip_prefix("country "))
                .map(|c| c.split(':').next().unwrap_or(c).trim().to_string())
                .unwrap_or_default();
            return Some((self_managed, country));
        }
    }
    None
}

/// The regulatory state of one wiphy now (see [`parse_phy_regdom`]).
pub fn phy_regdom(wiphy: u32) -> Option<(bool, String)> {
    parse_phy_regdom(&util::run_opt("iw", &["reg", "get"])?, wiphy)
}

/// Run `wpa_supplicant` on the capture interface and wait for the association.
pub fn bring_up_sta(cfg: &ExperimentConfig) -> Result<LinkGuard> {
    let iface = cfg.radio.interface.as_str();
    let band = caps::resolve_band(&cfg.radio)?;
    let freq = caps::channel_to_freq(band, cfg.radio.channel)
        .ok_or_else(|| anyhow::anyhow!("channel {} has no frequency", cfg.radio.channel))?;

    let mut guard = LinkGuard::empty();
    ensure_up(&mut guard, iface)?;
    let dir = guard.workdir()?;
    let conf_path = dir.join("wpa_supplicant.conf");
    let log_path = dir.join("wpa_supplicant.log");
    write_private(&conf_path, &supplicant_config(&cfg.sta, freq))?;
    let child = spawn_logged(
        "wpa_supplicant",
        &[
            "-i",
            iface,
            "-D",
            "nl80211",
            "-c",
            &conf_path.to_string_lossy(),
        ],
        &log_path,
    )?;
    guard.children.push(("wpa_supplicant".to_string(), child));

    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some((_, child)) = guard.children.last_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                log_association_failure(iface, &cfg.sta.ssid, freq, &log_path, "supplicant exited");
                anyhow::bail!(
                    "wpa_supplicant exited ({status}) before the association: {}",
                    log_tail(&log_path)
                );
            }
        }
        // "Connected" in `iw link` precedes the four-way handshake. The
        // supplicant's own completion line is the one that means "keyed".
        let keyed = fs::read_to_string(&log_path).is_ok_and(|t| t.contains("CTRL-EVENT-CONNECTED"));
        if keyed && radio::read_link(iface)?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            log_association_failure(iface, &cfg.sta.ssid, freq, &log_path, "timeout");
            anyhow::bail!(
                "{iface} did not associate to {:?} on {freq} MHz within 45 s: {}",
                cfg.sta.ssid,
                log_tail(&log_path)
            );
        }
        thread::sleep(Duration::from_millis(500));
    }
    // Set after the association: mac80211 applies the power-save state to the
    // link it has, and a fresh managed interface starts with it on. The state
    // found here is put back at close.
    let ps = if cfg.sta.power_save { "on" } else { "off" };
    let before = util::run_opt("iw", &["dev", iface, "get", "power_save"])
        .and_then(|t| parse_power_save(&t));
    match util::run("iw", &["dev", iface, "set", "power_save", ps]) {
        Ok(_) => {
            if let Some(prev) = before.filter(|p| *p != ps) {
                guard.undo_with(&["iw", "dev", iface, "set", "power_save", prev]);
            }
        }
        Err(e) => tracing::warn!(iface, error = %e, "setting power save {ps} failed (continuing)"),
    }
    tracing::info!(iface, ssid = %cfg.sta.ssid, freq, power_save = ps, "station associated");
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHANNELS: &str = "Band 2:\n\
\t* 5180 MHz [36] \n\
\t  Maximum TX power: 22.0 dBm\n\
\t  No IR\n\
\t  Channel widths: 20MHz HT40+ VHT80 VHT160\n\
\t* 5260 MHz [52] \n\
\t  Maximum TX power: 22.0 dBm\n\
\t  Radar detection\n\
\t  Channel widths: 20MHz HT40+ VHT80 VHT160\n\
\t* 5745 MHz [149] \n\
\t  Maximum TX power: 22.0 dBm\n\
\t  Channel widths: 20MHz HT40+ VHT80\n\
\t* 5765 MHz [153] \n\
\t  Maximum TX power: 22.0 dBm\n\
\t  Channel widths: 20MHz HT40- VHT80\n\
\t* 5885 MHz [177] (disabled)\n";

    /// The shape of `iw dev <iface> scan dump`. Synthetic values, real layout:
    /// one block per BSS, fields indented, `freq` with a `.0` on newer iw.
    const SCAN_DUMP: &str = "BSS 24:eb:16:e3:68:3c(on wlp1s0)\n\
\tlast seen: 120.5s [boottime]\n\
\tfreq: 5745.0\n\
\tsignal: -71.00 dBm\n\
\tSSID: monad-link\n\
BSS 00:11:22:33:44:55(on wlp1s0)\n\
\tfreq: 5745\n\
\tsignal: -83.00 dBm\n\
\tSSID: eduroam\n\
BSS 00:11:22:33:44:66(on wlp1s0)\n\
\tfreq: 5180\n\
\tsignal: -60.00 dBm\n\
\tSSID: monad-link\n";

    #[test]
    fn a_scan_dump_names_the_first_sighting_and_counts_the_channel() {
        let s = scan_sighting(SCAN_DUMP, "monad-link", 5745);
        assert!(s.seen);
        assert_eq!(s.signal_dbm, Some(-71.0));
        assert_eq!(s.freq_mhz, Some(5745));
        assert_eq!(s.bss_on_freq, 2);
    }

    #[test]
    fn a_scan_dump_without_the_network_says_so() {
        let s = scan_sighting(SCAN_DUMP, "absent", 5745);
        assert!(!s.seen);
        assert_eq!(s.signal_dbm, None);
        assert_eq!(s.bss_on_freq, 2);
        assert_eq!(
            scan_sighting("", "monad-link", 5745),
            ScanSighting::default()
        );
    }

    /// The listing is the one monad02 printed on 2026-12-02 after the scan
    /// set country SK: channel 36 stayed NO-IR, channel 149 opened.
    #[test]
    fn a_no_ir_channel_does_not_initiate() {
        assert_eq!(channel_initiates(CHANNELS, 5180), Some(false));
        assert_eq!(channel_initiates(CHANNELS, 5745), Some(true));
        assert_eq!(channel_initiates(CHANNELS, 5765), Some(true));
    }

    #[test]
    fn radar_disabled_and_unknown_channels() {
        assert_eq!(channel_initiates(CHANNELS, 5260), Some(false));
        assert_eq!(channel_initiates(CHANNELS, 5885), Some(false));
        assert_eq!(channel_initiates(CHANNELS, 5500), None);
    }

    /// DHCP only: no DNS, no router, no DNS server, and no transaction log
    /// (it would carry each phone's hostname into the session directory).
    #[test]
    fn dnsmasq_runs_dhcp_only_and_logs_no_transactions() {
        let a = dnsmasq_args(
            "ap0",
            "10.149.0.100,10.149.0.200,255.255.255.0,10m",
            "/run/csid/link-1/dnsmasq.leases",
            "/run/csid/link-1/dnsmasq.pid",
        );
        for want in [
            "--port=0",
            "--dhcp-option=3",
            "--dhcp-option=6",
            "--quiet-dhcp",
            "--bind-interfaces",
            "--interface=ap0",
            "--conf-file=/dev/null",
            "--dhcp-range=10.149.0.100,10.149.0.200,255.255.255.0,10m",
            "--dhcp-leasefile=/run/csid/link-1/dnsmasq.leases",
        ] {
            assert!(a.iter().any(|x| x == want), "missing {want}: {a:?}");
        }
        assert!(!a.iter().any(|x| x == "--log-dhcp"));
    }

    /// The unit has no CAP_SETGID, so dnsmasq must not be asked to change
    /// its group: `--group=` (empty) and never a named group. A named group
    /// made it exit 5 at start on monad02 (2026-12-08).
    #[test]
    fn dnsmasq_changes_no_group_or_user() {
        let a = dnsmasq_args("ap0", "10.149.0.100,10.149.0.200", "/l", "/p");
        assert!(a.iter().any(|x| x == "--group="), "{a:?}");
        assert!(a.iter().any(|x| x == "--user=root"), "{a:?}");
        let named_group = a
            .iter()
            .any(|x| x.starts_with("--group=") && x != "--group=");
        assert!(!named_group, "{a:?}");
    }

    /// The link subnet may not shadow the management link's route.
    #[test]
    fn a_link_subnet_that_overlaps_another_interface_is_found() {
        let ip = "1: lo    inet 127.0.0.1/8 scope host lo\n\
                  3: wlan0    inet 10.149.7.23/16 brd 10.149.255.255 scope global dynamic wlan0\n\
                  4: tailscale0    inet 100.64.0.12/32 scope global tailscale0\n\
                  7: ap0    inet 10.149.0.1/24 scope global ap0\n";
        assert_eq!(
            overlapping_address(ip, "ap0", "10.149.0.1/24"),
            Some(("wlan0".into(), "10.149.7.23/16".into())),
            "a /16 on wlan0 contains the /24"
        );
        let ip_ok = "3: wlan0    inet 147.175.1.9/22 brd 147.175.3.255 scope global wlan0\n\
                     7: ap0    inet 10.149.0.1/24 scope global ap0\n";
        assert_eq!(overlapping_address(ip_ok, "ap0", "10.149.0.1/24"), None);
        assert_eq!(
            overlapping_address(ip_ok, "ap0", "147.175.0.1/16"),
            Some(("wlan0".into(), "147.175.1.9/22".into())),
            "a /16 link around the management /22"
        );
        assert_eq!(overlapping_address("", "ap0", "10.149.0.1/24"), None);
    }

    /// A phone that left early is still listed, with when it was there; a
    /// reassociation between two polls counts; the lease adds the address.
    #[test]
    fn the_client_log_keeps_clients_that_left() {
        let st = |mac: &str, connected: u64, rx: u64| StationInfo {
            mac: mac.into(),
            connected_s: Some(connected),
            rx_packets: Some(rx),
            ..StationInfo::default()
        };
        let lease = |mac: &str, ip: &str| DhcpLease {
            mac: mac.into(),
            ip: ip.into(),
            expires_unix: None,
        };
        let mut log = ClientLog::default();
        log.observe(
            100,
            Some(&[st("AA:00:00:00:00:01", 5, 40)]),
            &[lease("aa:00:00:00:00:01", "10.149.0.101")],
        );
        log.observe(
            110,
            Some(&[
                st("aa:00:00:00:00:01", 15, 900),
                st("aa:00:00:00:00:02", 3, 10),
            ]),
            &[],
        );
        // :01 left; :02 left and came back between polls (connected time fell).
        log.observe(120, Some(&[st("aa:00:00:00:00:02", 2, 5)]), &[]);
        log.observe(130, Some(&[]), &[]);
        let c = log.clients();
        assert_eq!(c.len(), 2);
        let a = &c[0];
        assert_eq!(a.mac, "aa:00:00:00:00:01", "lowercased, one record");
        assert_eq!(a.ip.as_deref(), Some("10.149.0.101"));
        assert_eq!(
            (a.first_assoc_unix, a.last_assoc_unix),
            (Some(100), Some(110))
        );
        assert_eq!((a.assoc_polls, a.associations), (2, 1));
        assert_eq!(
            (a.first_lease_unix, a.last_lease_unix),
            (Some(100), Some(100))
        );
        assert_eq!(a.rx_packets_max, Some(900));
        let b = &c[1];
        assert_eq!((b.assoc_polls, b.associations), (2, 2));
        assert_eq!(
            (b.first_assoc_unix, b.last_assoc_unix),
            (Some(110), Some(120))
        );
        assert_eq!(b.ip, None);
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("hostname"), "{json}");
        // The table was empty at the last poll, and both rows are still there.
        let rows = log.stations().expect("the table was read");
        let row = |i: usize| {
            let r = &rows[i];
            (r.mac.as_str(), r.last_seen_unix, r.rx_packets)
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(row(0), ("aa:00:00:00:00:01", Some(110), Some(900)));
        assert_eq!(row(1), ("aa:00:00:00:00:02", Some(120), Some(5)));
    }

    /// `iw` failing is not an empty table: it is null when no poll succeeded,
    /// and one failed poll does not split an association in two.
    #[test]
    fn a_failed_station_read_is_not_an_empty_table() {
        let mut log = ClientLog::default();
        log.observe(100, None, &[]);
        assert_eq!(log.stations(), None);
        log.observe(110, Some(&[]), &[]);
        assert_eq!(log.stations(), Some(vec![]));

        let st = |connected: u64| StationInfo {
            mac: "aa:00:00:00:00:01".into(),
            connected_s: Some(connected),
            ..StationInfo::default()
        };
        log.observe(120, Some(&[st(5)]), &[]);
        log.observe(130, None, &[]);
        log.observe(140, Some(&[st(25)]), &[]);
        log.observe(150, None, &[]);
        let c = log.clients();
        assert_eq!((c[0].assoc_polls, c[0].associations), (2, 1));
        assert_eq!(log.stations().unwrap()[0].last_seen_unix, Some(140));
    }

    #[test]
    fn leases_drop_the_hostname() {
        let text = "1796300000 aa:bb:cc:dd:ee:01 10.149.0.101 Janas-iPhone 01:aa:bb:cc:dd:ee:01\n\
                    0 aa:bb:cc:dd:ee:02 10.149.0.102 * *\n\
                    garbage\n";
        let l = parse_leases(text);
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].mac, "aa:bb:cc:dd:ee:01");
        assert_eq!(l[0].ip, "10.149.0.101");
        assert_eq!(l[0].expires_unix, Some(1_796_300_000));
        assert_eq!(l[1].expires_unix, None, "0 is dnsmasq's infinite lease");
        let json = serde_json::to_string(&l).unwrap();
        assert!(!json.contains("Janas"), "{json}");
    }

    fn ap(phy: &str) -> ApConfig {
        ApConfig {
            manage: true,
            ssid: "monad-ap-test".into(),
            passphrase: "0123456789".into(),
            phy: phy.into(),
            ..ApConfig::default()
        }
    }

    /// The configuration that reached AP-ENABLED at 80 MHz on monad02.
    #[test]
    fn he80_on_channel_149_centres_on_155() {
        let c = hostapd_config(&ap("he"), Band::Ghz5, 149, WidthCfg::W80).unwrap();
        for line in [
            "interface=ap0",
            "hw_mode=a",
            "channel=149",
            "ht_capab=[HT40+][SHORT-GI-20][SHORT-GI-40]",
            "vht_oper_chwidth=1",
            "vht_oper_centr_freq_seg0_idx=155",
            "he_oper_centr_freq_seg0_idx=155",
            "ieee80211ac=1",
            "ieee80211ax=1",
            "wpa_passphrase=0123456789",
        ] {
            assert!(c.lines().any(|l| l == line), "missing {line:?} in:\n{c}");
        }
    }

    #[test]
    fn the_upper_channel_of_a_pair_is_ht40_minus() {
        let c = hostapd_config(&ap("vht"), Band::Ghz5, 153, WidthCfg::W80).unwrap();
        assert!(c.contains("ht_capab=[HT40-]"));
        assert!(c.contains("vht_oper_centr_freq_seg0_idx=155"));
        assert!(!c.contains("ieee80211ax"));
    }

    #[test]
    fn ht20_offers_no_wide_phy_fields() {
        let c = hostapd_config(&ap("ht"), Band::Ghz5, 149, WidthCfg::Ht20).unwrap();
        assert!(c.contains("ieee80211n=1"));
        assert!(!c.contains("vht_oper") && !c.contains("ieee80211ac"));
    }

    #[test]
    fn wider_than_80_is_refused() {
        assert!(hostapd_config(&ap("he"), Band::Ghz5, 36, WidthCfg::W160).is_err());
    }

    #[test]
    fn supplicant_config_pins_the_frequency() {
        let sta = StaConfig {
            ssid: "monad-ap-test".into(),
            passphrase: "0123456789".into(),
            ..StaConfig::default()
        };
        let c = supplicant_config(&sta, 5745);
        assert!(c.contains("ssid=\"monad-ap-test\""));
        assert!(c.contains("scan_freq=5745"));
        assert!(c.contains("freq_list=5745"));
        assert!(!c.contains("bssid="));
    }

    /// `iw reg get` on monad02, 2026-12-02, after the vendor command set SK.
    const REG: &str = "global\ncountry SK: DFS-ETSI\n\t(2400 - 2483 @ 40), (N/A, 20), (N/A)\n\n\
phy#1 (self-managed)\ncountry SK: DFS-UNSET\n\t(2402 - 2437 @ 40), (6, 22), (N/A), AUTO-BW\n\n\
phy#0\ncountry 99: DFS-UNSET\n\t(2402 - 2482 @ 40), (6, 20), (N/A)\n";

    #[test]
    fn the_phy_regulatory_section_is_read() {
        assert_eq!(parse_phy_regdom(REG, 1), Some((true, "SK".into())));
        assert_eq!(parse_phy_regdom(REG, 0), Some((false, "99".into())));
        assert_eq!(parse_phy_regdom(REG, 2), None);
        // The LAR bypass: the phy has no section of its own.
        assert_eq!(parse_phy_regdom("global\ncountry SK: DFS-ETSI\n", 1), None);
    }

    #[test]
    fn the_ftm_responder_is_offered_only_when_asked() {
        let off = hostapd_config(&ap("he"), Band::Ghz5, 149, WidthCfg::W80).unwrap();
        assert!(!off.contains("ftm_responder"));
        let mut a = ap("he");
        a.ftm_responder = true;
        let on = hostapd_config(&a, Band::Ghz5, 149, WidthCfg::W80).unwrap();
        assert!(on.lines().any(|l| l == "ftm_responder=1"));
    }

    #[test]
    fn the_station_dump_is_read_per_station() {
        let text = "Station 24:eb:16:e3:6a:39 (on ap0)\n\
\tinactive time:\t40 ms\n\
\trx packets:\t2146\n\
\ttx packets:\t2015\n\
\ttx retries:\t3\n\
\ttx failed:\t0\n\
\tsignal:  \t-80 [-82, -84] dBm\n\
\tsignal avg:\t-79 [-81, -83] dBm\n\
\ttx bitrate:\t1200.9 MBit/s 80MHz HE-MCS 11 HE-NSS 2 HE-GI 0 HE-DCM 0\n\
\trx bitrate:\t72.0 MBit/s 20MHz HE-MCS 4 HE-NSS 1\n\
\tconnected time:\t300 seconds\n\
Station 02:00:00:00:00:01 (on ap0)\n\
\tsignal:  \t-60 dBm\n\
\tnew field:\tsomething\n";
        let s = parse_station_dump(text);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].mac, "24:eb:16:e3:6a:39");
        assert_eq!(s[0].rx_packets, Some(2146));
        assert_eq!(s[0].signal_dbm, Some(-80));
        assert_eq!(s[0].signal_avg_dbm, Some(-79));
        assert_eq!(s[0].connected_s, Some(300));
        assert!(s[0].tx_bitrate.as_deref().unwrap().contains("HE-MCS 11"));
        assert_eq!(s[1].signal_dbm, Some(-60));
        assert_eq!(s[1].rx_packets, None);
        assert!(parse_station_dump("command failed: No such device").is_empty());
    }

    #[test]
    fn power_save_state_is_read_off_iw() {
        assert_eq!(parse_power_save("Power save: on\n"), Some("on"));
        assert_eq!(parse_power_save("Power save: off"), Some("off"));
        assert_eq!(parse_power_save("command failed"), None);
    }

    #[test]
    fn transmit_power_is_read_off_iw() {
        let text = "Interface ap0\n\ttype AP\n\ttxpower 13.00 dBm\n";
        assert_eq!(parse_tx_power_dbm(text), Some(13.0));
        assert_eq!(parse_tx_power_dbm("Interface ap0\n"), None);
    }

    #[test]
    fn ap_info_is_read_off_iw() {
        let text = "Interface ap0\n\tifindex 6\n\taddr 24:eb:16:e3:68:3c\n\tssid monad-ap-test\n\ttype AP\n\twiphy 1\n\tchannel 149 (5745 MHz), width: 80 MHz, center1: 5775 MHz\n";
        let (is_ap, ssid, addr) = parse_ap_info(text);
        assert!(is_ap);
        assert_eq!(ssid.as_deref(), Some("monad-ap-test"));
        assert_eq!(addr.as_deref(), Some("24:eb:16:e3:68:3c"));
    }
}

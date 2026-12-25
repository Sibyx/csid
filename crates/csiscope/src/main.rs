//! `csiscope` — a live oscilloscope and operator console for `csid`.
//!
//! One binary that subscribes to the CSIQ live stream, computes every
//! representation the Wi-Fi sensing literature actually uses (waterfall,
//! spectrum bundle, sanitised phase, impulse response, Doppler), and serves
//! them to a browser alongside a read-only description of the node.
//!
//! It is a strict **consumer**. It never touches the radio, never writes to the
//! capture path, and holds nothing the daemon needs. If `csiscope` dies
//! mid-experiment the capture is unaffected — the whole point of `csid`'s
//! best-effort live path.
//!
//! ```console
//! $ csiscope                              # http://127.0.0.1:8088
//! $ csiscope --bind 0.0.0.0:8088          # reachable from a laptop
//! $ csiscope --udp-bind 0.0.0.0:5599      # off-node, via [stream] transport = "udp"
//! ```
//!
//! The console has no write surface: nothing it serves can change the node, the
//! radio or the capture. See [`csiscope::server`].

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;

use csid::config::{DEFAULT_CONFIG, DEFAULT_EXPERIMENT_DIR};
use csiscope::{capture, ingest, server, state, DEFAULT_COEFF_BUDGET, DEFAULT_HISTORY};

#[derive(Parser)]
#[command(
    name = "csiscope",
    version,
    about = "Live CSI oscilloscope and operator console for csid",
    long_about = None
)]
struct Cli {
    /// Address to serve the console on.
    ///
    /// Defaults to loopback: the console is unauthenticated, so exposing it is
    /// a decision the operator makes explicitly.
    #[arg(long, default_value = "127.0.0.1:8088")]
    bind: SocketAddr,

    /// Unix datagram socket to subscribe to (the `csid` v1 stream default).
    #[arg(long, default_value = "/run/csid/live.sock")]
    socket: PathBuf,

    /// Receive the live stream over UDP instead, for an off-node console.
    /// Pair with `[stream] transport = "udp"` in the experiment.
    #[arg(long, value_name = "ADDR")]
    udp_bind: Option<String>,

    /// Node-global configuration file.
    #[arg(long, default_value = DEFAULT_CONFIG)]
    config: PathBuf,

    /// `csid`'s status document (IP-132), read for the capture yield.
    ///
    /// It is the only source of `frames_seen`, and therefore the only way to
    /// tell "the room is quiet" apart from "the channel is busy with traffic
    /// that cannot produce CSI". Absent on an off-node console, where the
    /// capture is on another host — the panel then says so rather than
    /// reporting zero.
    #[arg(long, default_value = "/run/csid/status.json")]
    status: PathBuf,

    /// `csid`'s per-minute airtime file, read for the channel occupancy.
    ///
    /// csid writes it into the node_exporter textfile directory. Absent on a
    /// host that is not a fleet node; the panel then says so.
    #[arg(long, default_value = csiscope::airtime::DEFAULT_PATH)]
    airtime: PathBuf,

    /// The fleet's NIC telemetry file, read for the radio's firmware, die
    /// temperature, tuned channel and the node's own network link.
    #[arg(long, default_value = csiscope::nicfile::DEFAULT_PATH)]
    nic_telemetry: PathBuf,

    /// The live summary `csid-ble` writes at each scan heartbeat, read for the
    /// Bluetooth devices in range. Absent with a csid that does not write it.
    #[arg(long, default_value = csid::ble_live::PATH)]
    ble_live: PathBuf,

    /// Directory holding per-experiment configuration files.
    #[arg(long, default_value = DEFAULT_EXPERIMENT_DIR)]
    experiments: PathBuf,

    /// Accepted and ignored.
    ///
    /// The console has no write surface at all any more — see
    /// [`csiscope::server`] — so there is nothing for this to switch off. It
    /// stays accepted because the fleet's deployed unit files pass it, and a
    /// binary that rejects its own unit's arguments turns a routine upgrade
    /// into every node's console failing to start at once. Ansible removes the
    /// flag on its next configuration pass; this outlives that by one release
    /// and then goes.
    #[arg(long, hide = true)]
    read_only: bool,

    /// The `csid` binary used for `doctor`.
    #[arg(long, default_value = "csid")]
    csid_bin: String,

    /// Default interface for `csid doctor`.
    #[arg(long, default_value = "wlp1s0")]
    interface: String,

    /// Records retained for the windowed views.
    #[arg(long, default_value_t = DEFAULT_HISTORY)]
    history: usize,

    /// I/Q coefficient budget for the retained history.
    #[arg(long, default_value_t = DEFAULT_COEFF_BUDGET)]
    coeff_budget: usize,

    /// Send this node's CSI to the lab's NATS server while somebody listens
    /// (`nats://stream.monad.internal:4222`). Off when absent. The password
    /// comes from `CSISCOPE_UPLINK_PASSWORD`, never from the command line.
    #[arg(long, value_name = "URL")]
    uplink: Option<String>,

    /// Node name in the subjects (`csi.<node>.*`). Default: the hostname.
    #[arg(long)]
    uplink_node: Option<String>,

    /// NATS user. Default: `node-<node>`.
    #[arg(long)]
    uplink_user: Option<String>,

    /// The fleet key the MAC pseudonyms derive from (read only, never written).
    #[arg(long, default_value = csid::ble::DEFAULT_FLEET_KEY_PATH)]
    uplink_fleet_key: PathBuf,

    /// A MAC sent in clear rather than pseudonymised: the lab's own injectors
    /// (repeatable).
    #[arg(long, value_name = "MAC")]
    uplink_clear_mac: Vec<String>,

    /// Records queued for the uplink before it drops (and counts) the newest.
    #[arg(long, default_value_t = 1024)]
    uplink_queue: usize,

    /// Seconds between heartbeats on `stat.<node>`.
    #[arg(long, default_value_t = 5)]
    uplink_stat_secs: u64,

    /// Carry the BLE scan's live summary (`--ble-live`) on the heartbeat, once
    /// per new document: a count, an RSSI median, a rate and a histogram, no
    /// address and no pseudonym. Off when absent.
    #[arg(long)]
    uplink_ble: bool,

    /// Carry each closed minute of the frame census and of the BLE scan on the
    /// heartbeat: counts by the archive's definitions, no address and no
    /// pseudonym. Off when absent.
    #[arg(long)]
    uplink_minutes: bool,

    /// The closed census minutes csid writes.
    #[arg(long, default_value = csid::minute_live::CENSUS_PATH)]
    census_minutes: PathBuf,

    /// The closed BLE minutes csid-ble writes.
    #[arg(long, default_value = csid::minute_live::BLE_PATH)]
    ble_minutes: PathBuf,

    /// Increase log verbosity (repeatable).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

fn main() {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    if let Err(e) = run(cli) {
        tracing::error!("{e:#}");
        eprintln!("csiscope: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    let source = match &cli.udp_bind {
        Some(addr) => ingest::Source::Udp(addr.clone()),
        None => ingest::Source::Unix(cli.socket.clone()),
    };

    // The status reader starts even when the file is absent: a capture may
    // begin after the console does, and polling for it is how the console
    // notices. A missing file is the normal state between sessions.
    let status = capture::CaptureStatus::new(cli.status.clone());
    status.spawn();

    let hub = state::Hub::with_capture_status(
        source.label(),
        cli.history.max(64),
        cli.coeff_budget.max(100_000),
        status,
    );
    ingest::spawn(source, hub.clone())?;
    csiscope::airtime::spawn(hub.clone(), cli.airtime.clone());
    csiscope::nicfile::spawn(hub.clone(), cli.nic_telemetry.clone());
    csiscope::blefile::spawn(hub.clone(), cli.ble_live.clone());

    if let Some(url) = &cli.uplink {
        let node = match &cli.uplink_node {
            Some(n) => n.clone(),
            None => std::fs::read_to_string("/proc/sys/kernel/hostname")
                .or_else(|_| std::fs::read_to_string("/etc/hostname"))
                .context("--uplink needs --uplink-node when the hostname cannot be read")?
                .trim()
                .to_string(),
        };
        let password = std::env::var("CSISCOPE_UPLINK_PASSWORD")
            .context("--uplink needs CSISCOPE_UPLINK_PASSWORD in the environment")?;
        let clear_macs = cli
            .uplink_clear_mac
            .iter()
            .map(|m| csiscope::uplink::parse_mac(m))
            .collect::<Result<Vec<_>>>()?;
        csiscope::uplink::spawn(csiscope::uplink::Config {
            url: url.clone(),
            user: cli
                .uplink_user
                .clone()
                .unwrap_or_else(|| format!("node-{node}")),
            node,
            password,
            fleet_key: Some(cli.uplink_fleet_key.clone()),
            clear_macs,
            queue: cli.uplink_queue,
            stat_every: std::time::Duration::from_secs(cli.uplink_stat_secs.max(1)),
            ble_live: cli.uplink_ble.then(|| cli.ble_live.clone()),
            minutes: cli.uplink_minutes.then(|| csiscope::uplink::MinutePaths {
                census: cli.census_minutes.clone(),
                ble: cli.ble_minutes.clone(),
            }),
        })?;
    }

    if cli.read_only {
        tracing::info!("--read-only is accepted and ignored: the console has no write surface");
    }

    if !cli.bind.ip().is_loopback() {
        // Still worth saying. The console cannot change anything any more, but
        // it does describe the node, its experiments and its journal, and that
        // is a disclosure even when it is not a risk to the capture.
        tracing::warn!(
            bind = %cli.bind,
            "serving an unauthenticated console on a non-loopback address"
        );
    }

    let app = Arc::new(server::App {
        pipeline: csiscope::pipeline::Pipeline::new(hub.clone()),
        hub,
        config_path: cli.config,
        experiment_dir: cli.experiments,
        csid_bin: cli.csid_bin,
        interface: cli.interface,
    });

    // A small runtime: the async side serves HTTP and a handful of WebSockets,
    // while ingest and per-frame analysis both live on their own threads.
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .thread_name("csiscope-rt")
        .build()
        .context("building the tokio runtime")?
        .block_on(server::serve(app, cli.bind))
}

/// Verbosity mirrors `csid`; `CSISCOPE_LOG` overrides it with a full
/// `EnvFilter` directive.
fn init_logging(verbose: u8) {
    use tracing_subscriber::EnvFilter;

    let default = match verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter =
        EnvFilter::try_from_env("CSISCOPE_LOG").unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

//! Session orchestration: set up the radio, run the fan-out, tear down cleanly.
//!
//! Thread layout (see `docs/architecture.md`):
//!
//! ```text
//! [RX thread]  pinned, SCHED_RR — recv + stamp + hand off, nothing else
//!     ├─ byte-bounded queue ─→ [durable thread] → capture.raw (drops counted)
//!     │                                            │ (capture.segment_duration)
//!     │                                            └─→ [sealer thread] → sidecar + .csiq
//!     └─ bounded channel   ─→ [live thread]    → CSIQ datagrams (best-effort)
//! [main thread] sd_notify watchdog, duration bound, stop flag
//! ```
//!
//! Nothing on the live side can apply backpressure to the RX thread: its
//! channel is bounded and the producer uses `try_send`.
//!
//! ## Persisting is a choice, not a property of capturing
//!
//! With `capture.persist = false` the durable branch above does not exist: no
//! thread, no `capture.raw`, no segments, no CSIQ export. Records go to the live
//! socket and nowhere else, and the session still writes its sidecar — what ran,
//! on which channel, from when to when, how many records.
//!
//! That is the shape the `console` profile always wanted and could not express.
//! It declares no `duration`, so it runs for as long as the node is up, and it
//! used to write a `capture.raw` the whole time: 13.34 GB from one session on
//! monad02 by 2026-08-18, on a 58 GB card. The overnight measurement run then
//! ran out of the space a live-view utility had taken, its durable writer failed
//! at hour 13, and the OOM killer took csid during teardown — losing the session
//! CLOSE, which is what seals the sidecar and writes the Parquet.
//!
//! The trade is explicit: with no durable branch, a record the live queue drops
//! is gone. Right for a liveness feed, wrong for a measurement — hence the
//! default is `true`, a session that neither persists nor streams is rejected at
//! validation, and [`refuse_if_spool_is_low`] refuses to OPEN a persisting
//! session that cannot fit.
//!
//! With `capture.segment_duration` set, the durable thread rolls its output
//! file on a wall-clock deadline and hands each sealed file to the sealer,
//! which writes that segment's sidecar and CSIQ export. The rotation itself is
//! only flush + fsync + create, so the expensive export never stalls the
//! writer. See [`crate::segment`] for why a segment is a sibling session
//! directory rather than a nested one.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::ble::{self, BleCounters};
use crate::config::{ExperimentConfig, GlobalConfig};
use crate::debugfs::Knobs;
use crate::segment;
use crate::sidecar::{BleSummary, Sidecar, Status, SummaryMeta, TimesyncSummary};
use crate::sinks::{Counters, DurableSink, LiveSink};
use crate::source::{self, RawCsiMessage};
use crate::timesync::{self, TimesyncCounters};
use crate::util;
use crate::{export, radio};

/// What a finished session produced.
#[derive(Debug)]
pub struct SessionOutcome {
    pub session_id: String,
    pub dir: PathBuf,
    pub status: Status,
    pub summary: SummaryMeta,
}

/// One-line capture status for `systemctl status`: how much has been captured,
/// and how fast it is arriving right now.
///
/// The rate matters as much as the total. A passive session yields nothing when
/// the monitored channel carries no CSI-bearing traffic, so `active (running)`
/// on its own says only that the process is alive — a starving capture pings the
/// watchdog exactly like a healthy one. Reporting `0 rec, 0.0 Hz` here makes the
/// difference visible without opening the spool.
/// `ble` carries `(observations, Hz)` when co-capture is enabled. It is appended
/// rather than interleaved so the CSI half of the line is byte-identical to
/// what it has always been, and absent entirely on a session without BLE.
fn capture_status(session_id: &str, records: u64, rate_hz: f64, ble: Option<(u64, f64)>) -> String {
    let base = format!("capturing {session_id} ({records} rec, {rate_hz:.1} Hz)");
    match ble {
        // A scanner that has stopped producing shows as `0.0 Hz` here, which is
        // the whole point: `active (running)` alone never proved BLE was alive.
        Some((obs, hz)) => format!("{base} · ble {obs} obs, {hz:.1} Hz"),
        None => base,
    }
}

/// Run one capture session to completion.
pub fn run_session(
    global: &GlobalConfig,
    cfg: &ExperimentConfig,
    stop: Arc<AtomicBool>,
) -> Result<SessionOutcome> {
    cfg.validate().context("configuration is invalid")?;

    // -- STA mode: the link owns the channel and the width -----------------
    // Read once, before anything else, so a node that is not associated fails
    // here with the reason rather than opening a session that records nothing.
    // The profile's radio block is then OVERWRITTEN with what was observed, so
    // every downstream reader — sidecar, sealer, summary, export — sees one
    // consistent tuning and the sidecar marks it `observed`.
    //
    // A managed link (`[ap].manage`, `[sta].manage`) is brought up first, and
    // the guard that owns it lives to the end of this function: whatever the
    // session started for its link is stopped on every way out, error paths
    // included.
    let mut link_guard = match cfg.capture.mode.as_str() {
        "ap" if cfg.ap.manage => crate::link::bring_up_ap(cfg, &global.driver)?,
        "sta" if cfg.sta.manage => crate::link::bring_up_sta(cfg)?,
        _ => crate::link::LinkGuard::empty(),
    };
    let sta_link: Option<radio::ObservedLink> = match cfg.capture.mode.as_str() {
        "sta" => Some(observe_sta_link(cfg)?),
        "ap" => Some(crate::link::observe_ap(&cfg.ap)?),
        _ => None,
    };
    if cfg.is_associated() {
        if let Some(dbm) = cfg.link.tx_power_dbm {
            link_guard.set_tx_power(cfg.link_interface(), dbm)?;
        }
        link_guard.configure_address(cfg.link_interface(), &cfg.link)?;
        // After the address: dnsmasq binds to the interface's address.
        if cfg.capture.mode == "ap" && !cfg.ap.dhcp_range.is_empty() {
            link_guard.start_dhcp(&cfg.ap.interface, &cfg.ap.dhcp_range)?;
        }
        // After dnsmasq, so the poll reads its lease file too.
        if cfg.capture.mode == "ap" {
            link_guard.start_client_log(&cfg.ap.interface)?;
        }
        link_guard.start_traffic(&cfg.link)?;
    }
    let observed_cfg: ExperimentConfig;
    let cfg: &ExperimentConfig = match &sta_link {
        Some(link) => {
            let mut c = cfg.clone();
            c.radio.band = Some(link.tuning.band);
            c.radio.channel = crate::caps::freq_to_channel(link.tuning.freq)
                .map(|(_, ch)| ch)
                .unwrap_or(0);
            c.radio.width = link.tuning.width;
            observed_cfg = c;
            &observed_cfg
        }
        None => cfg,
    };
    let tuning = match &sta_link {
        Some(link) => link.tuning,
        None => radio::resolve(&cfg.radio)?,
    };

    // Before the radio, before the directory: can this session's output fit?
    refuse_if_spool_is_low(
        crate::fleet::probe::disk_health(&global.node.spool, None).map(|d| d.free_gb),
        global.node.min_free_gb,
        cfg.capture.persist,
    )?;

    // -- session identity + directory -------------------------------------
    let host = global
        .node
        .hostname
        .clone()
        .or_else(|| util::run_opt("hostname", &[]))
        .unwrap_or_else(|| "unknown".to_string());
    let session_id = format!(
        "{host}_{}_{}",
        cfg.slug(),
        util::compact_stamp(util::now_unix())
    );
    let dir = global.node.spool.join(&session_id);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating session directory {}", dir.display()))?;
    tracing::info!(session_id, dir = %dir.display(), "session opening");

    // -- radio setup -------------------------------------------------------
    // An associated capture creates no monitor interface and commands no
    // tune: the readback is taken off the managed interface as it stands.
    let achieved = match &sta_link {
        Some(_) => radio::read_achieved(cfg.link_interface()),
        None => {
            radio::ensure_monitor(&cfg.radio.interface, &cfg.radio.monitor)?;
            radio::tune(&cfg.radio.monitor, &tuning)?
        }
    };

    let knobs = Knobs::for_interface(&cfg.radio.interface)?;
    knobs.set_interval(cfg.radio.interval_us)?;
    knobs.set_addresses(&cfg.radio.mac_filter)?;
    // The collector filters are written on every session, defaults included:
    // the driver keeps them between sessions, so "unset" must mean "open".
    // The guard puts them back to open on every way out of this function.
    let _filter_reset = crate::debugfs::FilterResetGuard::new(knobs.clone());
    knobs.set_frame_types(crate::config::frame_type_mask(&cfg.radio.frame_types)?)?;
    let (rate_mask, rate_value) =
        crate::config::rate_filter(&cfg.radio.phy_filter, cfg.radio.width_filter)?;
    knobs.set_rate_filter(rate_mask, rate_value)?;
    knobs.set_csi_enabled(true)?;

    // -- channel survey, at open -------------------------------------------
    // On the MANAGEMENT radio, so the capture radio is untouched. Taken before
    // the sidecar is written so the open-time document already says where the
    // access points were when this capture began. Never fails a session: a
    // scan that could not run lands in the sidecar as an error.
    let survey_open = cfg.survey.enabled.then(|| {
        let s = crate::survey::take(&cfg.survey);
        tracing::info!(
            interface = %s.interface,
            bss = s.bss_total,
            link = ?s.link.bssid,
            freq = ?s.link.freq_mhz,
            error = ?s.error,
            "channel survey at open"
        );
        s
    });

    // Sidecar is written *before* capture so a crashed session still has
    // complete provenance on disk.
    let mut sidecar = Sidecar::open(
        &dir,
        session_id.clone(),
        cfg,
        global,
        &tuning,
        Some(&achieved),
        sta_link.as_ref(),
        survey_open,
    )?;
    if cfg.is_associated() {
        sidecar.link = Some(link_meta(cfg));
        sidecar.write()?;
    }

    // The rate log of the link, and the fixed rate when the profile sets one.
    // Before sensing, so the first poll fixes the rate as the soundings start.
    // Never fails a session: a log that cannot open is a warning.
    let rate_log = if cfg.is_associated() {
        match crate::linkrate::start(cfg.link_interface(), &dir, cfg.link.fixed_rate) {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "link rate log not started");
                None
            }
        }
    } else {
        None
    };

    // 802.11bf-shaped sensing over the link. Started after the address is on
    // the link interface (the socket binds to it) and stopped before the link
    // guard drops, so the termination and the neighbour-table read still have
    // a link to use.
    let sensing_run = if cfg.sensing.enabled {
        match crate::sensing::start(&cfg.sensing, &cfg.link, cfg.link_interface(), &dir) {
            Ok(r) => Some(r),
            Err(e) => {
                sidecar.close(Status::Failed, None);
                return Err(e).context("starting [sensing]");
            }
        }
    } else {
        None
    };

    // The volatile counterpart of the sidecar (IP-132): what the capture is
    // doing right now, readable while it runs. Built here so it inherits the
    // sidecar's own run-id resolution rather than repeating it — two answers to
    // "which run is this" is exactly the drift the field exists to remove.
    let status_writer = (!global.node.status_path.as_os_str().is_empty())
        .then(|| crate::status::StatusWriter::new(global.node.status_path.clone()));
    let mut status_snap = crate::status::Snapshot {
        schema: crate::status::SCHEMA.to_string(),
        session_id: session_id.clone(),
        run_id: sidecar.run_id.clone(),
        run_id_generated: sidecar.run_id_generated,
        experiment: cfg.slug().to_string(),
        host: host.clone(),
        state: crate::status::STATE_STARTING.to_string(),
        started_unix_ns: util::now_unix_ns(),
        uptime_s: 0,
        channel: cfg.radio.channel,
        width: cfg.radio.width.iw_token().to_string(),
        band: crate::sidecar::band_label(tuning.band).to_string(),
        control_freq_mhz: tuning.freq,
        center_freq_mhz: tuning.center,
        interval_us: cfg.radio.interval_us,
        records: 0,
        empty_records: 0,
        frames_seen: 0,
        rate_hz: 0.0,
        capture_bytes: 0,
        live_sent: 0,
        live_dropped: 0,
        loss: None,
        ble: cfg.ble.enabled.then(crate::status::BleStatus::default),
    };
    if let Some(w) = &status_writer {
        w.publish(&status_snap);
    }
    // The session's identity for every host-only csid metric to join against
    // (`csid_session_info`). Held to the end of this function; `Drop` unlinks
    // it on every way out, as for the status file. Rewritten on every
    // `capturing` heartbeat, so `node_textfile_mtime_seconds` older than a few
    // heartbeats means a killed process left it behind.
    let session_info = (!global.node.session_textfile_dir.as_os_str().is_empty()).then(|| {
        let f = crate::status::SessionInfoFile::new(&global.node.session_textfile_dir);
        f.publish(&status_snap, &cfg.capture.mode, env!("CARGO_PKG_VERSION"));
        f
    });

    // -- injector (capture.mode = "inject") --------------------------------
    // Spawned before the RX loop so a failed socket open fails the session at
    // setup. Runs on the tuned monitor interface; capture continues unchanged
    // (the driver reports no CSI for locally transmitted frames).
    let inject_counters = Arc::new(crate::inject::InjectCounters::default());
    let injector = if cfg.capture.mode == "inject" {
        match crate::inject::spawn(
            &cfg.radio.monitor,
            &cfg.inject,
            stop.clone(),
            inject_counters.clone(),
        ) {
            Ok(h) => Some(h),
            Err(e) => {
                knobs.set_best_effort(crate::debugfs::knob::CSI_ENABLED, "0");
                sidecar.close(Status::Failed, None);
                return Err(e).context("starting the injector");
            }
        }
    } else {
        None
    };

    // -- time transfer over the illumination stream ------------------------
    // A sibling of the CSI path in exactly the sense the BLE scanner is: its
    // own socket, its own thread, its own file, sharing only the stop flag. It
    // cannot apply backpressure to the RX thread and its failure is recorded
    // rather than propagated (unless the profile declared it required, which a
    // session whose analysis pools nodes should).
    let ts_counters = Arc::new(TimesyncCounters::default());
    let mut ts_error: Option<String> = None;
    let timesync = if cfg.timesync.enabled {
        match timesync::spawn(
            &dir,
            &cfg.radio.monitor,
            &cfg.timesync,
            stop.clone(),
            ts_counters.clone(),
        ) {
            Ok(h) => Some(h),
            Err(e) if cfg.timesync.required => {
                knobs.set_best_effort(crate::debugfs::knob::CSI_ENABLED, "0");
                if let Some(h) = injector {
                    stop.store(true, Ordering::Relaxed);
                    let _ = h.join();
                }
                sidecar.close(Status::Failed, None);
                return Err(e)
                    .context("starting the time-transfer receiver (timesync.required = true)");
            }
            Err(e) => {
                tracing::error!(
                    error = %format!("{e:#}"),
                    "time transfer failed to start; continuing WITHOUT inter-node skew data"
                );
                ts_error = Some(format!("{e:#}"));
                None
            }
        }
    } else {
        None
    };

    // -- frame census --------------------------------------------------------
    // A sibling of the time-transfer receiver on the same kind of socket: its
    // own thread, its own file, sharing only the stop flag. It never fails a
    // session — a census that could not start is recorded, and the capture
    // it was meant to name goes on.
    let census_counters = Arc::new(crate::census::CensusCounters::default());
    let mut census_error: Option<String> = None;
    let census = if cfg.census.enabled {
        match crate::census::spawn(
            &dir,
            &cfg.radio.monitor,
            &host,
            &session_id,
            &cfg.census,
            stop.clone(),
            census_counters.clone(),
            // The live airtime textfile goes where the burst textfile goes, when `[burst]` is on.
            cfg.burst.enabled.then(|| cfg.burst.textfile_dir.clone()),
            crate::minute_live::CensusLive::new(
                Path::new(crate::minute_live::CENSUS_PATH),
                crate::minute_live::Scope {
                    session_id: session_id.clone(),
                    run_id: status_snap.run_id.clone(),
                    experiment: status_snap.experiment.clone(),
                    mode: cfg.capture.mode.clone(),
                    band: status_snap.band.clone(),
                    channel: status_snap.channel,
                    width: status_snap.width.clone(),
                },
            ),
        ) {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::error!(
                    error = %format!("{e:#}"),
                    "frame census failed to start; continuing WITHOUT a transmitter census"
                );
                census_error = Some(format!("{e:#}"));
                None
            }
        }
    } else {
        None
    };

    // -- BLE co-capture (IP-106 R5) ----------------------------------------
    // A sibling of the CSI path, never a dependency of it: the scanner shares
    // only the stop flag and the clock. Its failure mode is chosen by the
    // operator — `ble.required = true` on a calibration session (a capture
    // without BLE anchors is worthless), degrade-and-record otherwise.
    let ble_counters = Arc::new(BleCounters::default());
    let mut ble_error: Option<String> = None;
    let ble = if cfg.ble.enabled {
        match ble::spawn(&dir, &cfg.ble, stop.clone(), ble_counters.clone()) {
            Ok(h) => Some(h),
            Err(e) if cfg.ble.required => {
                knobs.set_best_effort(crate::debugfs::knob::CSI_ENABLED, "0");
                stop.store(true, Ordering::Relaxed);
                if let Some(h) = injector {
                    let _ = h.join();
                }
                // The time-transfer thread holds an AF_PACKET socket; `csid
                // bench` runs sessions back to back, so it must not be left
                // behind.
                if let Some(h) = timesync {
                    h.join();
                }
                sidecar.close(Status::Failed, None);
                return Err(e).context("starting the BLE scanner (ble.required = true)");
            }
            Err(e) => {
                // Loud, recorded, and non-fatal: the CSI capture is worth more
                // than the BLE channel, but a reader must never mistake an
                // absent BLE stream for an empty room.
                tracing::error!(
                    error = %format!("{e:#}"),
                    "BLE co-capture failed to start; continuing WITHOUT a BLE stream"
                );
                ble_error = Some(format!("{e:#}"));
                None
            }
        }
    } else {
        None
    };

    // -- source ------------------------------------------------------------
    // The vendor registration must name the radio; CSI then arrives unicast to
    // this process's netlink portid.
    let wiphy = radio::phy_index(&cfg.radio.interface)?;
    let source = match source::open(&global.driver, wiphy) {
        Ok(s) => s,
        Err(e) => {
            knobs.set_best_effort(crate::debugfs::knob::CSI_ENABLED, "0");
            // The scan thread holds an HCI socket and the time-transfer thread
            // an AF_PACKET one; `csid bench` runs sessions back to back, so
            // neither must be left behind.
            stop.store(true, Ordering::Relaxed);
            if let Some(h) = ble {
                h.join();
            }
            if let Some(h) = timesync {
                h.join();
            }
            sidecar.close(Status::Failed, None);
            return Err(e).context("opening the CSI netlink source");
        }
    };

    let counters = Arc::new(Counters::default());
    let session_uid = util::now_unix();

    // -- channels ----------------------------------------------------------
    // Durable: bounded in bytes, deep enough for a stalled card, every drop
    // counted. Live: bounded in records (best-effort).
    //
    // `capture.persist = false` runs with no durable side at all — see the field
    // docs for why that exists. The channel is still created (an unused pair
    // costs nothing) but the SENDER is dropped, so the RX thread has nothing to
    // hand records to and no receiver to outlive.
    let persist = cfg.capture.persist;
    let queue_limit = if persist {
        u64::from(cfg.capture.max_queue_mb) * 1024 * 1024
    } else {
        0
    };
    let (durable_tx, durable_rx) = crate::sinks::durable_queue(queue_limit, counters.clone());
    let durable_tx = if persist { Some(durable_tx) } else { None };
    // The live thread also feeds the burst writer (`[burst]`), which needs parsed records even when
    // nothing is streamed, so the channel is fed when either consumer is on.
    let live_enabled = cfg.stream.enabled || cfg.burst.enabled;
    let (live_tx, live_rx) = mpsc::sync_channel::<Arc<RawCsiMessage>>(if live_enabled {
        cfg.stream.max_queue
    } else {
        1
    });

    // -- segment sealer ----------------------------------------------------
    // Only spawned when rotation is configured. It turns each sealed segment
    // into a session-shaped directory that `csid-sync` ships and `csid-prune`
    // reclaims *while this session is still running* — see `segment`.
    let segment_duration = cfg.capture.segment_duration;
    let sealer = match segment_duration {
        Some(d) => {
            tracing::info!(
                every = %humantime_serde::re::humantime::format_duration(d),
                "segment rotation enabled — sealed segments sync and prune during the run"
            );
            Some(segment::spawn(
                sidecar.clone(),
                cfg.clone(),
                sensing_run
                    .as_ref()
                    .map(crate::sensing::SensingRun::labeler),
            )?)
        }
        None => None,
    };

    // -- durable writer thread --------------------------------------------
    let durable_counters = counters.clone();
    let durable_dir = dir.clone();
    let durable_session_id = session_id.clone();
    let durable = if !persist {
        drop(durable_rx);
        None
    } else {
        Some(
            thread::Builder::new()
                .name("csid-durable".into())
        .spawn(move || -> Result<Vec<PathBuf>> {
            // With rotation on, the CSI stream never lands in the session root:
            // segment 0001 is a directory in its own right, so the root holds
            // only whole-session artefacts (the sidecar, time transfer, BLE).
            let spool = durable_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| durable_dir.clone());
            let mut index: u32 = 1;
            let mut write_dir = durable_dir.clone();
            if segment_duration.is_some() {
                write_dir = spool.join(segment::segment_dir_name(&durable_session_id, index));
                std::fs::create_dir_all(&write_dir)
                    .with_context(|| format!("creating segment dir {}", write_dir.display()))?;
            }

            let mut sink = DurableSink::create(&write_dir, durable_counters)?;
            let mut deadline = segment_duration.map(|d| Instant::now() + d);

            loop {
                // A short poll rather than a blocking `recv`: a segment must
                // roll on wall-clock time even on a channel so quiet that no
                // record arrives to trigger the check. Otherwise a silent hour
                // produces one oversized segment and nothing ships.
                match durable_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(msg) => sink.write(&msg)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }

                let Some(d) = segment_duration else { continue };
                if deadline.is_some_and(|dl| Instant::now() < dl) {
                    continue;
                }

                index += 1;
                let next_dir = spool.join(segment::segment_dir_name(&durable_session_id, index));
                if let Err(e) = std::fs::create_dir_all(&next_dir) {
                    // Keep capturing into the current segment rather than
                    // losing the stream over a full or read-only spool; the
                    // next tick retries.
                    tracing::error!(
                        error = %e,
                        dir = %next_dir.display(),
                        "creating the next segment dir failed; continuing in the current segment"
                    );
                    deadline = Some(Instant::now() + d);
                    index -= 1;
                    continue;
                }
                let sealed_raw = sink.rotate(&next_dir)?;
                let sealed_dir = sealed_raw
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| spool.clone());
                if let Some(s) = &sealer {
                    s.submit(segment::Sealed {
                        dir: sealed_dir,
                        raw: sealed_raw,
                        index: index - 1,
                    });
                }
                deadline = Some(Instant::now() + d);
            }

            let last = sink.finish()?;
            match sealer {
                // The final partial segment is sealed exactly like the others,
                // so a stopped run leaves no directory that sync would skip.
                // `finish` then drains the queue and hands back every sealed
                // raw in index order — which is the order the session-level
                // summary must walk them in for FTM unwrapping to be continuous.
                Some(s) => {
                    let last_dir = last
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| spool.clone());
                    s.submit(segment::Sealed {
                        dir: last_dir,
                        raw: last,
                        index,
                    });
                    Ok(s.finish())
                }
                None => Ok(vec![last]),
            }
        })
                .context("spawning durable writer thread")?,
        )
    };

    // -- live publisher thread --------------------------------------------
    // The supervisor loop's node readings, handed to the next live record
    // (`nodestate::Pending`). The file keeps them in the session block instead.
    let node_pending = Arc::new(crate::nodestate::Pending::default());
    let live_node = node_pending.clone();
    let live_counters = counters.clone();
    let width = cfg.radio.width.to_csiq();
    let stream_cfg = cfg.stream.clone();
    let burst_cfg = cfg.burst.clone();
    let live = thread::Builder::new()
        .name("csid-live".into())
        .spawn(move || {
            let mut sink = if stream_cfg.enabled {
                let sink = match stream_cfg.transport.as_str() {
                    "udp" => LiveSink::udp(&stream_cfg.targets, session_uid, live_counters),
                    _ => LiveSink::unix(&stream_cfg.unix_socket, session_uid, live_counters),
                };
                match sink {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::error!(error = %e, "live sink unavailable; streaming disabled for this session");
                        None
                    }
                }
            } else {
                None
            };
            let mut burst = burst_cfg.enabled.then(|| {
                crate::burst::BurstWriter::new(&burst_cfg.textfile_dir, burst_cfg.window_s, burst_cfg.min_frames)
            });
            if sink.is_none() && burst.is_none() {
                // Drain so the sender never blocks if it was somehow used.
                while live_rx.recv().is_ok() {}
                return;
            }
            let mut burst_failed = false;
            while let Ok(msg) = live_rx.recv() {
                match csiq::raw::parse_record(&msg.hdr, &msg.csi, width) {
                    Ok(mut rec) => {
                        // Prefer the host stamp taken at delivery.
                        if rec.unix_ts_ns == 0 {
                            rec.unix_ts_ns = msg.unix_ts_ns;
                        }
                        if let Some(s) = sink.as_mut() {
                            // At most one record per reading carries it; every
                            // other record pays one atomic load.
                            if let Some(n) = live_node.take() {
                                rec.node = n;
                            }
                            s.publish(&rec);
                        }
                        if let Some(b) = burst.as_mut() {
                            if let Err(e) = b.observe(rec.unix_ts_ns, &rec.src_mac, &rec.rssi, rec.nrx) {
                                // Best-effort like the stream: warn once, keep capturing.
                                if !burst_failed {
                                    tracing::warn!(error = %e, "burst textfile not written; zone metrics stale");
                                    burst_failed = true;
                                }
                            }
                        }
                    }
                    Err(e) => tracing::debug!(error = %e, "live: unparseable record skipped"),
                }
            }
        })
        .context("spawning live publisher thread")?;

    // -- RX thread ---------------------------------------------------------
    let rx_stop = stop.clone();
    let rx_counters = counters.clone();
    let rx = thread::Builder::new()
        .name("csid-rx".into())
        .spawn(move || {
            apply_realtime_scheduling();
            let mut source = source;
            // The kernel's drop counter costs a syscall, so it is read once a
            // second and once more on the way out, not once a record.
            const SOURCE_STATS_EVERY: Duration = Duration::from_secs(1);
            rx_counters.set_source_stats(source.stats());
            let mut last_stats = Instant::now();
            while !rx_stop.load(Ordering::Relaxed) {
                if last_stats.elapsed() >= SOURCE_STATS_EVERY {
                    rx_counters.set_source_stats(source.stats());
                    last_stats = Instant::now();
                }
                match source.recv() {
                    Ok(Some(msg)) => {
                        let msg = Arc::new(msg);
                        // Counted HERE, where records are produced, not in the
                        // durable sink where it used to live. A non-persisting
                        // session has no sink, and a session reporting 0 records
                        // while streaming hundreds a second would be a sidecar
                        // and a status document that lie in the same breath.
                        //
                        // This does not change what a persisted sidecar says:
                        // `summarize` counts the records IN capture.raw and
                        // overwrites this number. The counter feeds the live
                        // status document, the heartbeat log, and the summary of
                        // a session that has no file to count.
                        rx_counters.records.fetch_add(1, Ordering::Relaxed);
                        // And, of those, how many carried nothing. A frame the
                        // driver delivered with an all-zero I/Q matrix is a
                        // record by every count the daemon keeps and a
                        // measurement by none of them. Counted on the raw bytes
                        // so the check short-circuits and no parse is needed;
                        // see `sinks::payload_is_empty`.
                        if crate::sinks::payload_is_empty(&msg.csi) {
                            rx_counters.empty_records.fetch_add(1, Ordering::Relaxed);
                        }
                        // Durable first — when there is one. A full queue
                        // drops and counts; it never makes this thread wait,
                        // because a wait here moves the loss into the kernel
                        // buffer. The supervisor reports it: this is a realtime
                        // thread and must not write a log line per record.
                        if let Some(tx) = &durable_tx {
                            if tx.offer(msg.clone()) == crate::sinks::Offer::Closed {
                                tracing::error!("durable writer went away; stopping capture");
                                break;
                            }
                        }
                        // Live is strictly best-effort.
                        if live_enabled {
                            if let Err(TrySendError::Full(_)) = live_tx.try_send(msg) {
                                rx_counters.live_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    Ok(None) => continue, // poll timeout; re-check the stop flag
                    Err(e) => {
                        tracing::error!(error = %e, "CSI source failed; stopping capture");
                        break;
                    }
                }
            }
            rx_counters.set_source_stats(source.stats());
            // Dropping the senders ends both consumer threads.
        })
        .context("spawning netlink RX thread")?;

    // -- supervise ---------------------------------------------------------
    let ble_live = cfg.ble.enabled;
    crate::notify::ready();
    crate::notify::status(&capture_status(
        &session_id,
        0,
        0.0,
        ble_live.then_some((0, 0.0)),
    ));
    let deadline = cfg.capture.duration.map(|d| Instant::now() + d);
    // The journal heartbeat and the systemd StatusText refresh on ONE clock,
    // and it is no longer the watchdog's.
    //
    // Until 0.3.1 the cadence was `WATCHDOG_USEC / 3`, so when the fleet raised
    // `WatchdogSec` from 300 to 900 s on 2026-09-06 the heartbeat went from
    // 100 s to 300 s as a side effect. Two things downstream were sized for the
    // old value and nobody was told: the `monad_csi:capture_active:2m` recording
    // rule read zero for three of every five minutes on a healthy node, and the
    // arm playbooks' verify step waited the full 300 s for the first non-zero
    // StatusText. A liveness signal that ticks every five minutes cannot
    // answer "is this node capturing right now". Sixty seconds is one line a
    // minute per session — ten a minute fleet-wide — and the watchdog ping
    // itself is still sent every loop iteration below, so nothing here changes
    // what systemd sees.
    const HEARTBEAT_EVERY: Duration = Duration::from_secs(60);
    let heartbeat_every = crate::notify::watchdog_interval()
        .map_or(HEARTBEAT_EVERY, |w| w.min(HEARTBEAT_EVERY))
        .max(Duration::from_secs(10));
    // Carried on every heartbeat so a Loki reader can group liveness by the
    // run the plan named, not only by unit. `unit` says which PROFILE is up;
    // only `run_id` says whether it is the session the dispatcher armed.
    let heartbeat_run_id = sidecar.run_id.clone();
    let started = Instant::now();
    let mut last_log = Instant::now();
    let mut last_records: u64 = 0;
    let mut last_ble: u64 = 0;
    let mut last_lost: u64 = 0;

    // The status file ticks ten times faster than the journal heartbeat. It is
    // read by a human watching a room, and ten seconds is long enough to walk
    // out of one; the journal line is read afterwards, where it is not.
    const STATUS_EVERY: Duration = Duration::from_secs(1);
    let mut last_status = Instant::now();
    let mut last_status_records: u64 = 0;
    let mut last_status_ble: u64 = 0;

    // Node and host state, sampled in the CAPTURE loop so each reading carries
    // the instant it was taken. The export cannot do this: it runs at teardown
    // and would stamp every reading with the same, wrong, moment.
    let mut node_sampler = (cfg.export.node_state_seconds > 0).then(|| {
        crate::nodestate::Sampler::new(
            global.node.spool.clone(),
            Duration::from_secs(cfg.export.node_state_seconds),
        )
    });
    let mut node_state: Vec<crate::sidecar::NodeStateSample> = Vec::new();
    status_snap.state = crate::status::STATE_CAPTURING.to_string();

    let status = loop {
        thread::sleep(Duration::from_millis(200));

        if stop.load(Ordering::Relaxed) {
            break Status::Stopped;
        }
        if rx.is_finished() {
            break Status::Failed;
        }
        if let Some(d) = deadline {
            if Instant::now() >= d {
                break Status::Complete;
            }
        }

        crate::notify::watchdog();

        if let Some(s) = node_sampler.as_mut() {
            let reading = s.take();
            if !reading.is_empty() {
                node_state.push(crate::sidecar::NodeStateSample {
                    at_s: started.elapsed().as_secs(),
                    temp_mc: reading.temp_mc,
                    throttle_flags: reading.throttle_flags,
                    spool_free_bytes: reading.spool_free_bytes,
                    load_m: reading.load_m,
                    nic_temp_c: reading.nic_temp_c,
                });
                node_pending.put(reading);
            }
        }

        if let Some(w) = &status_writer {
            if last_status.elapsed() >= STATUS_EVERY {
                let window = last_status.elapsed().as_secs_f64();
                let (records, bytes, sent, dropped) = counters.snapshot();
                status_snap.records = records;
                status_snap.empty_records = counters.empty();
                // `frames_seen` is the time-transfer receiver's count of frames
                // the radio delivered, CSI-bearing or not. Without it there is
                // no denominator, and a session with `timesync.enabled = false`
                // honestly reports 0 rather than inventing one.
                status_snap.frames_seen = ts_counters.frames_seen.load(Ordering::Relaxed);
                status_snap.rate_hz = if window > 0.0 {
                    records.saturating_sub(last_status_records) as f64 / window
                } else {
                    0.0
                };
                status_snap.capture_bytes = bytes;
                status_snap.live_sent = sent;
                status_snap.live_dropped = dropped;
                status_snap.loss = Some(counters.loss());
                status_snap.uptime_s = started.elapsed().as_secs();
                if let Some(b) = status_snap.ble.as_mut() {
                    let obs = ble_counters.observations.load(Ordering::Relaxed);
                    b.rate_hz = if window > 0.0 {
                        obs.saturating_sub(last_status_ble) as f64 / window
                    } else {
                        0.0
                    };
                    b.observations = obs;
                    last_status_ble = obs;
                }
                w.publish(&status_snap);
                last_status_records = records;
                last_status = Instant::now();
            }
        }

        if last_log.elapsed() >= heartbeat_every {
            let (records, bytes, sent, dropped) = counters.snapshot();
            // Rate over the interval just elapsed, not since session start: a
            // capture that flowed for an hour and then stalled must not be
            // averaged back into looking healthy.
            let window = last_log.elapsed().as_secs_f64();
            let rate_hz = if window > 0.0 {
                records.saturating_sub(last_records) as f64 / window
            } else {
                0.0
            };
            let ble_now = ble_live.then(|| {
                let obs = ble_counters.observations.load(Ordering::Relaxed);
                let hz = if window > 0.0 {
                    obs.saturating_sub(last_ble) as f64 / window
                } else {
                    0.0
                };
                last_ble = obs;
                (obs, hz)
            });
            let loss = counters.loss();
            if loss.total() > last_lost {
                tracing::warn!(
                    lost = loss.total() - last_lost,
                    socket_overflows = loss.socket_overflows,
                    socket_lost = loss.socket_lost,
                    queue_dropped = loss.queue_dropped,
                    queue_peak_bytes = loss.queue_peak_bytes,
                    run_id = %heartbeat_run_id,
                    session_id = %session_id,
                    "CSI records lost on this node since the last heartbeat"
                );
                last_lost = loss.total();
            }
            tracing::info!(
                records,
                bytes,
                rate_hz,
                live_sent = sent,
                live_dropped = dropped,
                lost = loss.total(),
                queue_peak_bytes = loss.queue_peak_bytes,
                ble_observations = ble_now.map(|(o, _)| o),
                ble_rate_hz = ble_now.map(|(_, h)| h),
                run_id = %heartbeat_run_id,
                session_id = %session_id,
                "capturing"
            );
            crate::notify::status(&capture_status(&session_id, records, rate_hz, ble_now));
            if let Some(f) = &session_info {
                f.publish(&status_snap, &cfg.capture.mode, env!("CARGO_PKG_VERSION"));
            }
            last_records = records;
            last_log = Instant::now();
        }
    };

    // -- teardown ----------------------------------------------------------
    crate::notify::stopping();
    // Say so before the joins rather than after: sealing a segmented capture
    // can take seconds, and during them a console reading the last `capturing`
    // snapshot would report a session that has already stopped.
    if let Some(w) = &status_writer {
        status_snap.state = crate::status::STATE_STOPPING.to_string();
        status_snap.uptime_s = started.elapsed().as_secs();
        w.publish(&status_snap);
    }
    stop.store(true, Ordering::Relaxed);
    if let Some(h) = injector {
        let _ = h.join();
    }
    let _ = rx.join();
    // One entry for an unsegmented session; one per segment, in index order,
    // for a rotated one.
    let raw_paths: Vec<PathBuf> = match durable {
        // Nothing was persisted, so there is nothing to walk. Every consumer of
        // `raw_paths` downstream already handles the empty case: `summarize` is
        // skipped for `base_summary`, the CSIQ export has no input, and the ftm
        // pairing gets an empty tick index and reports null rather than guessing.
        None => Vec::new(),
        Some(h) => match h.join() {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => {
                tracing::error!(error = %e, "durable writer failed");
                Vec::new()
            }
            Err(_) => {
                tracing::error!("durable writer panicked");
                Vec::new()
            }
        },
    };
    // The session root only owns a `capture.raw` when rotation is off; with
    // segments the root keeps just the whole-session artefacts.
    let raw_path: Option<PathBuf> = (cfg.capture.segment_duration.is_none())
        .then(|| raw_paths.first().cloned())
        .flatten();
    let _ = live.join();

    knobs.set_best_effort(crate::debugfs::knob::CSI_ENABLED, "0");
    knobs.reset_filters_best_effort();
    // The capture is over: stop the traffic stream and give the link back now,
    // so the radio is free while the session seals and exports. The counters
    // are read first; the guard owns them.
    let link_traffic = link_guard.traffic_counts();
    // The whole session's clients and the last table row of each, with a last
    // poll while the access point and dnsmasq still run. A read here alone
    // came too late: the stations of a link cell stop before its access point,
    // so the table was empty in every one of those sessions.
    let (link_clients, link_stations) = match link_guard.finish_clients() {
        Some(h) => (Some(h.clients), h.stations),
        None => (None, None),
    };
    // The leases, and dnsmasq's log into the session directory, before the
    // guard stops dnsmasq and removes its working directory.
    let dhcp_leases = link_guard.finish_dhcp(&dir);
    let sensing_labeler = sensing_run
        .as_ref()
        .map(crate::sensing::SensingRun::labeler);
    let sensing_outcome = sensing_run.map(crate::sensing::SensingRun::stop);
    // After the soundings stop and while the link is up: the fixed rate is
    // given back to the firmware through the peers' debugfs files.
    let link_rates = rate_log.map(crate::linkrate::RateLog::finish);
    drop(link_guard);

    // The time-transfer log has to be closed BEFORE the raw walk, because the
    // transmitters it saw are what scope that walk: `capture.raw` on a busy
    // channel is millions of records, and only the ones from a transmitter we
    // actually took a stamp from can ever be paired.
    //
    // Only the DISTINCT MACS are needed here, and reading them costs one
    // streaming pass rather than a resident copy of the log. Materialising it
    // (`read_log`) is what put ~2.4 GB on a 2.07 GB node with no swap on
    // 2026-08-17 and got all six OOM-killed mid-teardown — see
    // `timesync::for_each_batch`.
    let ts_log: Option<PathBuf> = timesync.map(|h| h.join());
    // The census holds the other AF_PACKET socket; it is joined here, before
    // the raw walk, for the same reason the time-transfer log is closed first.
    let census_outcome = census.map(|h| h.join());
    let ts_macs: std::collections::HashSet<[u8; 6]> = ts_log
        .as_ref()
        .map(|p| {
            timesync::distinct_tx_macs(p).unwrap_or_else(|e| {
                tracing::error!(error = %format!("{e:#}"), "reading the time-transfer log failed");
                Default::default()
            })
        })
        .unwrap_or_default();

    // Close-time summary is best effort — it must never invalidate the capture.
    // The same single pass over `capture.raw` yields the `ftm` ticks, so time
    // transfer costs the teardown nothing extra and the hot path nothing at all.
    let (mut summary, ticks) = if raw_paths.is_empty() {
        (base_summary(&counters), timesync::TickIndex::default())
    } else {
        summarize(&raw_paths, cfg, &counters, &ts_macs)
    };

    // The series the capture loop measured. Attached here rather than inside
    // `summarize`, which reads `capture.raw` and has no access to a clock that
    // ran while the capture did.
    summary.node_state = node_state;

    // A persisted session gets its rate from the FTM span across `capture.raw`,
    // which is the better clock. A stream-only session has no file to span, so
    // without this its sidecar would report the records it captured beside a rate
    // of zero — the same half-truth that moving the record counter fixed. Wall
    // clock is the only axis available here, and it is stated as such.
    if !persist && summary.records > 0 {
        let elapsed = started.elapsed().as_secs_f64();
        if elapsed > 0.0 {
            summary.mean_rate_hz = summary.records as f64 / elapsed;
        }
    }

    if cfg.timesync.enabled {
        summary.timesync = Some(finish_timesync(
            &dir,
            &session_id,
            &host,
            cfg,
            ts_log.as_deref(),
            &ticks,
            &ts_counters,
            ts_error,
        ));
    }

    if let Some((sent, errors, skipped)) = link_traffic {
        summary.link_traffic = Some(crate::sidecar::LinkTrafficSummary {
            sent,
            errors,
            skipped,
        });
    }
    summary.link_stations = link_stations;
    summary.link_clients = link_clients;
    summary.link_rates = link_rates;
    summary.dhcp_leases = dhcp_leases;

    // Sensing labels. A segmented session labelled each segment as it sealed
    // (`segment::seal_one`); an unsegmented one has one raw file, labelled
    // here, before the summary, so the totals include it and the root
    // container below carries the labels.
    let mut close_labels: Option<export::Labels> = None;
    if let (Some(labeler), Some(p)) = (&sensing_labeler, &raw_path) {
        let (labels, meta) = labeler.label_for_export(p, cfg.radio.width.to_csiq(), None);
        sidecar.sensing_labels = Some(meta);
        close_labels = labels;
    }
    if let (Some(out), Some(labeler)) = (sensing_outcome, &sensing_labeler) {
        summary.sensing = Some(crate::sensing::finish(out, labeler));
    }

    if cfg.capture.mode == "inject" {
        let (sent, errors, skipped) = inject_counters.snapshot();
        summary.inject = Some(crate::sidecar::InjectSummary {
            sent,
            errors,
            skipped,
        });
    }

    if cfg.ble.enabled {
        summary.ble = Some(finish_ble(
            &dir,
            &session_id,
            &host,
            cfg,
            ble,
            &ble_counters,
            ble_error,
        ));
    }

    if cfg.census.enabled {
        summary.census = Some(finish_census(
            census_outcome,
            &census_counters,
            census_error,
        ));
    }

    // -- channel survey, at close --------------------------------------------
    // The pair to the open-time survey: an access point that moved during the
    // session shows as a different frequency here, and one that did not shows
    // as the same. Without the pair neither reading can be made.
    if cfg.survey.enabled {
        let s = crate::survey::take(&cfg.survey);
        tracing::info!(
            interface = %s.interface,
            bss = s.bss_total,
            link = ?s.link.bssid,
            freq = ?s.link.freq_mhz,
            error = ?s.error,
            "channel survey at close"
        );
        sidecar.set_survey_close(s);
    }

    sidecar.close(status, Some(summary.clone()));

    // Optional CSIQ export. The sidecar is already closed above, so the
    // in-memory value IS the finalised block — taking it directly rather than
    // re-reading the file it was just written from removes a failure mode and
    // keeps this path identical to the segment sealer's.
    if cfg.export.on_close {
        if let Some(p) = &raw_path {
            let session = serde_json::to_value(&sidecar).ok();
            match export::raw_to_csiq_labelled(
                p,
                &dir.join(export::CSIQ_NAME),
                cfg.radio.width.to_csiq(),
                session.as_ref(),
                cfg.export.keep_vendor_hdr,
                close_labels.as_ref(),
            ) {
                Ok(n) => tracing::info!(records = n, "exported capture.csiq"),
                Err(e) => tracing::error!(error = %e, "CSIQ export failed (raw capture is intact)"),
            }
        }
    }

    tracing::info!(
        session_id,
        ?status,
        records = summary.records,
        empty_records = summary.empty_records,
        lost = summary.loss.map_or(0, |l| l.total()),
        bytes = summary.capture_bytes,
        "session closed"
    );

    Ok(SessionOutcome {
        session_id,
        dir,
        status,
        summary,
    })
}

/// The sidecar's record of an associated capture's link, read back off the
/// radio after setup.
fn link_meta(cfg: &ExperimentConfig) -> crate::sidecar::LinkMeta {
    let iface = cfg.link_interface();
    let regdom = radio::phy_index(&cfg.radio.interface)
        .ok()
        .and_then(crate::link::phy_regdom);
    let ap = cfg.capture.mode == "ap";
    let managed = if ap { cfg.ap.manage } else { cfg.sta.manage };
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    crate::sidecar::LinkMeta {
        role: cfg.capture.mode.clone(),
        interface: iface.to_string(),
        managed,
        phy: (ap && managed).then(|| cfg.ap.phy.clone()),
        regulatory: (ap && managed).then(|| cfg.ap.regulatory.clone()),
        ftm_responder: (ap && managed).then_some(cfg.ap.ftm_responder),
        self_managed: regdom.as_ref().map(|(m, _)| *m),
        country: regdom.map(|(_, c)| c),
        power_save: (!ap && managed).then_some(cfg.sta.power_save),
        tx_power_dbm_set: cfg.link.tx_power_dbm,
        tx_power_dbm: crate::link::read_tx_power_dbm(iface),
        fixed_rate_set: cfg.link.fixed_rate.map(|r| format!("0x{r:X}")),
        address: some(&cfg.link.address),
        peer: some(&cfg.link.peer),
        traffic_hz: cfg.link.traffic_hz,
        payload_bytes: cfg.link.payload_bytes,
    }
}

/// Read the association a STA-mode session will capture on, and refuse the
/// ones the profile said to refuse.
fn observe_sta_link(cfg: &ExperimentConfig) -> Result<radio::ObservedLink> {
    let iface = cfg.radio.interface.as_str();
    // `require_assoc = false` waits for the supplicant rather than failing on
    // the first look: a unit started beside the supplicant may reach here
    // before the four-way handshake completes. The bound is a minute; past
    // it a capture with nothing to hear is refused either way.
    let deadline = Instant::now() + Duration::from_secs(if cfg.sta.require_assoc { 0 } else { 60 });
    let link = loop {
        match radio::read_link(iface)? {
            Some(l) => break l,
            None if Instant::now() < deadline => thread::sleep(Duration::from_secs(2)),
            None => anyhow::bail!(
                "{iface} is not associated, so a STA-mode capture has nothing to hear; \
                 an empty capture that looks like a quiet channel is exactly the failure \
                 this refuses (sta.require_assoc = {})",
                cfg.sta.require_assoc
            ),
        }
    };
    if !cfg.sta.ssid.is_empty() && link.ssid.as_deref() != Some(cfg.sta.ssid.as_str()) {
        anyhow::bail!(
            "{iface} is associated to SSID {:?}, and the profile requires {:?}",
            link.ssid,
            cfg.sta.ssid
        );
    }
    if !cfg.sta.bssid.is_empty() && !link.bssid.eq_ignore_ascii_case(&cfg.sta.bssid) {
        anyhow::bail!(
            "{iface} is associated to {}, and the profile requires {}",
            link.bssid,
            cfg.sta.bssid
        );
    }
    tracing::info!(
        iface,
        bssid = %link.bssid,
        ssid = ?link.ssid,
        freq = link.tuning.freq,
        width_mhz = link.width_mhz,
        center = ?link.tuning.center,
        "STA-mode capture: channel and width observed off the association"
    );
    Ok(link)
}

/// Compose the census block of the summary from the thread's outcome and the
/// live counters. Never fails: a census that did not run says so.
fn finish_census(
    outcome: Option<crate::census::CensusOutcome>,
    counters: &crate::census::CensusCounters,
    setup_error: Option<String>,
) -> crate::sidecar::CensusSummary {
    let load = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
    let mut s = crate::sidecar::CensusSummary {
        status: "failed".to_string(),
        error: setup_error,
        frames_seen: load(&counters.frames_seen),
        own_transmissions: load(&counters.own_transmissions),
        mgmt: load(&counters.mgmt),
        ctrl: load(&counters.ctrl),
        data: load(&counters.data),
        ext: load(&counters.ext),
        protected: load(&counters.protected),
        vht_bfi: load(&counters.vht_bfi),
        he_bfi: load(&counters.he_bfi),
        ndpa: load(&counters.ndpa),
        malformed: load(&counters.malformed),
        rows_written: load(&counters.rows_written),
        ..Default::default()
    };
    if let Some(o) = outcome {
        s.socket_lost = Some(load(&counters.socket_lost));
        s.socket_buffer_bytes = Some(load(&counters.socket_buffer_bytes));
        s.distinct_transmitters = o.distinct_transmitters;
        s.distinct_capped = o.distinct_capped;
        s.top = o.top;
        s.beacons = o.beacons;
        if let Some((recorded, dropped, bytes)) = o.bfi {
            s.bfi_recorded = Some(recorded);
            s.bfi_dropped = Some(dropped);
            s.bfi_bytes = Some(bytes);
        }
        s.status = match (&o.error, s.frames_seen) {
            (Some(_), _) => "degraded",
            (None, 0) => "degraded",
            (None, _) => "ok",
        }
        .to_string();
        if s.error.is_none() {
            s.error = o.error;
        }
    }
    s
}

/// Join the scan thread, export `ble_rssi.parquet`, and grade the channel.
///
/// Every failure here is recorded rather than propagated: by this point the CSI
/// capture is on disk and closing it out is worth more than any BLE artefact.
/// The grade is what a reader looks at — `failed` and `degraded` both mean
/// "do not treat this BLE stream as a clean observation of the room".
#[allow(clippy::too_many_arguments)]
fn finish_ble(
    dir: &std::path::Path,
    session_id: &str,
    host: &str,
    cfg: &ExperimentConfig,
    handle: Option<crate::ble::BleHandle>,
    counters: &BleCounters,
    startup_error: Option<String>,
) -> BleSummary {
    let (observations, mean_rate_hz) = counters.snapshot();
    let mut s = BleSummary {
        status: "failed".to_string(),
        error: startup_error,
        observations,
        mean_rate_hz,
        max_gap_s: counters.max_gap_ms.load(Ordering::Relaxed) as f64 / 1000.0,
        gaps_over_alert: counters.gaps_over_alert.load(Ordering::Relaxed),
        gap_alert_s: cfg.ble.gap_alert_s,
        scan_restarts: counters.scan_restarts.load(Ordering::Relaxed),
        adapter_errors: counters.adapter_errors.load(Ordering::Relaxed),
        unparsed_events: counters.unparsed_events.load(Ordering::Relaxed),
        rssi_unavailable: counters.rssi_unavailable.load(Ordering::Relaxed),
        ..BleSummary::default()
    };

    let Some(handle) = handle else {
        return s; // never started; `error` already says why
    };
    let ndjson = handle.join();

    let ctx = crate::ble::ParquetContext {
        host: host.to_string(),
        session_id: session_id.to_string(),
        adapter: cfg.ble.adapter.clone(),
        lab_namespace_uuid: cfg
            .ble
            .lab_matcher()
            .ok()
            .flatten()
            .map(|m| m.namespace().to_string()),
        scan_interval_ms: cfg.ble.scan_interval_ms,
        scan_window_ms: cfg.ble.scan_window_ms,
        hash_bytes: cfg.ble.hash_bytes,
        salt_scope: crate::ble::SaltScope::Session,
    };
    match crate::ble::export_parquet(&ndjson, &dir.join(crate::ble::PARQUET_NAME), &ctx) {
        Ok(stats) => {
            s.parquet_rows = stats.rows;
            s.distinct_device_hashes = stats.distinct_device_hashes;
            s.malformed_log_lines = stats.malformed_lines;
            s.lab_frames = stats.lab_frames;
            s.distinct_lab_participants = stats.distinct_lab_participants;
            tracing::info!(
                rows = stats.rows,
                devices = stats.distinct_device_hashes,
                lab_frames = stats.lab_frames,
                lab_participants = stats.distinct_lab_participants,
                "exported {}",
                crate::ble::PARQUET_NAME
            );
        }
        Err(e) => {
            tracing::error!(
                error = %format!("{e:#}"),
                "BLE parquet export failed ({} is intact)",
                crate::ble::NDJSON_NAME
            );
            s.error.get_or_insert_with(|| format!("{e:#}"));
        }
    }

    s.status = if s.observations == 0 {
        "failed"
    } else if s.scan_restarts > 0
        || s.adapter_errors > 0
        || s.gaps_over_alert > 0
        || s.parquet_rows != s.observations
    {
        "degraded"
    } else {
        "ok"
    }
    .to_string();
    s
}

/// Join the receive thread, attribute an `ftm` to each row, and export the
/// contract artefact.
///
/// Every failure here is recorded rather than propagated: by this point the CSI
/// capture is on disk, and closing it out is worth more than any time-transfer
/// artefact. `status` is what a reader looks at first.
#[allow(clippy::too_many_arguments)]
fn finish_timesync(
    dir: &std::path::Path,
    session_id: &str,
    host: &str,
    cfg: &ExperimentConfig,
    log: Option<&std::path::Path>,
    ticks: &timesync::TickIndex,
    counters: &TimesyncCounters,
    startup_error: Option<String>,
) -> TimesyncSummary {
    let (n_rows, mean_rate_hz) = counters.snapshot();
    let mut s = TimesyncSummary {
        status: "failed".to_string(),
        error: startup_error,
        rx_stamp_source: "none".to_string(),
        mean_rate_hz,
        frames_seen: counters.frames_seen.load(Ordering::Relaxed),
        own_transmissions: counters.own_transmissions.load(Ordering::Relaxed),
        protected_frames: counters.protected.load(Ordering::Relaxed),
        unrecognised_frames: counters.no_stamp.load(Ordering::Relaxed),
        ..TimesyncSummary::default()
    };

    let Some(log) = log else {
        return s; // never started; `error` already says why
    };
    s.socket_lost = Some(counters.socket_lost.load(Ordering::Relaxed));
    s.socket_buffer_bytes = Some(counters.socket_buffer_bytes.load(Ordering::Relaxed));

    // The index refuses to pair when it overflowed its memory budget, because a
    // partial pairing is indistinguishable in the output from frames that
    // genuinely had no CSI. Say so in the sidecar rather than shipping a column
    // that silently means two things.
    if ticks.overflowed() {
        tracing::error!(
            ticks = ticks.len(),
            "too many CSI ticks to pair within the memory budget — ftm will be null for every row"
        );
        s.error.get_or_insert_with(|| {
            format!(
                "ftm pairing skipped: the tick index hit its {} -tick budget",
                ticks.len()
            )
        });
    }

    // STREAMED, not materialised. Pair each batch, note its stamp sources, hand
    // it to the parquet sink, and drop it. Peak memory is one batch instead of
    // the whole session — the fix for the 2026-08-17 teardown OOM.
    let mut sink = match timesync::ParquetSink::create(
        &dir.join(timesync::PARQUET_NAME),
        timesync::ParquetContext {
            host: host.to_string(),
            session_id: session_id.to_string(),
        },
    ) {
        Ok(sink) => sink,
        Err(e) => {
            tracing::error!(
                error = %format!("{e:#}"),
                "opening the time-transfer parquet failed ({} is intact)",
                timesync::NDJSON_NAME
            );
            s.error.get_or_insert_with(|| format!("{e:#}"));
            return s;
        }
    };

    let tolerance_ns = cfg.timesync.ftm_tolerance_ns();
    let mut paired = 0usize;
    // A userspace-stamped session carries the scheduler's wake-up jitter in
    // every stamp; a MIXED one has two jitter causes in one file. Both are
    // reported rather than assumed away.
    let mut kernel = false;
    let mut userspace = false;

    let parquet_path = dir.join(timesync::PARQUET_NAME);
    let export = timesync::for_each_batch(log, timesync::TIMESYNC_BATCH_ROWS, |batch| {
        paired += ticks.pair(batch.as_mut_slice(), tolerance_ns);
        for r in batch.iter() {
            match r.rx_stamp_src {
                timesync::StampSource::Kernel => kernel = true,
                timesync::StampSource::Userspace => userspace = true,
            }
        }
        sink.write_batch(batch)
    })
    .and_then(|malformed| sink.finish().map(|stats| (stats, malformed)));

    // A streamed writer opens the file FIRST, so a mid-stream failure leaves an
    // artefact behind where the all-at-once writer would have left none. Two bad
    // outcomes to avoid: a footerless file, which no reader can open, and a
    // footered file holding the rows that happened to be written before the
    // error, which every reader opens happily and which is short. Both are worse
    // than nothing, because `time_transfer.parquet` existing is what a consumer
    // takes as "this session exported". The durable log is intact either way, so
    // the recovery is `csid timesync export`.
    if export.is_err() {
        match std::fs::remove_file(&parquet_path) {
            Ok(()) => tracing::warn!(
                path = %parquet_path.display(),
                "removed the partial time-transfer parquet; rebuild it with `csid timesync export`"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::error!(
                error = %e,
                path = %parquet_path.display(),
                "could not remove the partial time-transfer parquet — treat it as invalid"
            ),
        }
    }

    s.ftm_paired = paired as u64;
    s.rx_stamp_source = match (kernel, userspace) {
        (true, true) => "mixed",
        (true, false) => "kernel",
        (false, true) => "userspace",
        (false, false) => "none",
    }
    .to_string();

    match export {
        Ok((stats, malformed)) => {
            s.malformed_log_lines = malformed;
            s.rows = stats.rows;
            s.rows_csid = stats.rows_csid;
            s.rows_app = stats.rows_app;
            s.distinct_transmitters = stats.distinct_transmitters;
            tracing::info!(
                rows = stats.rows,
                csid = stats.rows_csid,
                app = stats.rows_app,
                ftm_paired = paired,
                "exported {}",
                timesync::PARQUET_NAME
            );
        }
        Err(e) => {
            tracing::error!(
                error = %format!("{e:#}"),
                "time-transfer parquet export failed ({} is intact)",
                timesync::NDJSON_NAME
            );
            s.error.get_or_insert_with(|| format!("{e:#}"));
        }
    }

    // `degraded` is the honest grade for a receiver that ran and produced
    // nothing usable: an encrypted SSID, the wrong channel, or a silent
    // illuminator all land here, and the counters distinguish them.
    s.status = if n_rows == 0 {
        "failed"
    } else if s.rows_csid == 0 || s.malformed_log_lines > 0 || s.rx_stamp_source == "mixed" {
        "degraded"
    } else {
        "ok"
    }
    .to_string();
    s
}

/// Refuse to open a persisting session on a spool that is nearly full.
///
/// Separated from [`run_session`] so the decision is testable without a
/// filesystem: `free` is `None` when the platform cannot answer, which must
/// PERMIT the session rather than block it — a missing measurement is not
/// evidence of a full disk, and refusing on it would make csid unusable
/// anywhere `statvfs` is unavailable.
fn refuse_if_spool_is_low(free_gb: Option<f64>, min_free_gb: f64, persist: bool) -> Result<()> {
    if !persist || min_free_gb <= 0.0 {
        return Ok(());
    }
    let Some(free) = free_gb else {
        return Ok(());
    };
    if free < min_free_gb {
        anyhow::bail!(
            "only {free:.2} GB free on the spool, below the {min_free_gb:.2} GB floor \
             (node.min_free_gb). A capture that runs out of disk does not stop cleanly: it \
             loses the session CLOSE, so the sidecar is never sealed, time_transfer.parquet is \
             never written and csid-sync skips the directory forever. Reclaim space first — \
             `systemctl start csid-prune` — or set capture.persist = false if this session's \
             records only need to reach the live socket."
        );
    }
    Ok(())
}

fn base_summary(counters: &Counters) -> SummaryMeta {
    let (records, bytes, _sent, dropped) = counters.snapshot();
    SummaryMeta {
        capture_bytes: bytes,
        records,
        empty_records: counters.empty(),
        mean_rate_hz: 0.0,
        live_dropped: dropped,
        loss: Some(counters.loss()),
        tone_counts: Vec::new(),
        inject: None,
        link_traffic: None,
        link_stations: None,
        link_clients: None,
        link_rates: None,
        dhcp_leases: None,
        sensing: None,
        ble: None,
        timesync: None,
        // Session level: the root's own census would restate what the segments
        // already carry, and on an unsegmented session there is no mid-run
        // reader to serve. Left to the segments, which is where it answers a
        // question that could not otherwise be answered before teardown.
        transmitters: None,
        // Filled by the caller once the census thread has been joined.
        census: None,
        // Filled by the caller from the capture loop's own sampler; this
        // constructor has no clock and must not invent one.
        node_state: Vec::new(),
        segments_from_sidecar: None,
    }
}

/// Walk the raw capture to produce the close-time summary.
///
/// `ftm_macs` scopes the second return value: the `(unix_ts_ns, ftm, src_mac)`
/// triples the time-transfer pairing needs. Passing an empty set collects
/// nothing, so a session without `[timesync]` walks the file exactly as it
/// always did and allocates nothing extra.
/// Session-level summary over the whole CSI stream.
///
/// Takes a *list* because a segmented session's stream is spread across
/// `<session_id>-segNNNN/capture.raw` files. They are walked in index order
/// with a single [`csiq::FtmUnwrapper`]: the FTM counter is a free-running
/// hardware value that wraps, so unwrapping it per segment and summing would
/// mis-measure the span at every boundary. One unwrapper across the
/// concatenation is the only correct reading, and it is why segment order is
/// part of the contract rather than an implementation detail.
///
/// A segment whose `capture.raw` is gone is counted from its own sealed
/// sidecar (see [`SummaryMeta::segments_from_sidecar`]). `csid-prune`'s
/// pressure pass strips shipped segments of a running session by design, and
/// skipping them made the root `records` short while the data sat on S3. The
/// FTM span cannot be unwrapped across a missing segment, so when any segment
/// came from its sidecar the session rate is `records` over the SUM of the
/// per-segment spans instead of one span across the concatenation.
pub(crate) fn summarize(
    raws: &[PathBuf],
    cfg: &ExperimentConfig,
    counters: &Counters,
    ftm_macs: &std::collections::HashSet<[u8; 6]>,
) -> (SummaryMeta, timesync::TickIndex) {
    let mut summary = base_summary(counters);
    let mut ticks = timesync::TickIndex::new(timesync::TIMESYNC_TICK_BUDGET);

    let mut tones: Vec<u16> = Vec::new();
    let mut count: u64 = 0;
    let mut empty: u64 = 0;
    let mut first_ftm: Option<u32> = None;
    let mut unwrapper = csiq::FtmUnwrapper::new();
    let mut last_unwrapped: u64 = 0;
    // Per-segment spans, summed. Used only when a segment came from its sidecar.
    let mut span_sum_s: f64 = 0.0;
    let mut from_sidecar: u32 = 0;

    for raw in raws {
        let Ok(file) = std::fs::File::open(raw) else {
            match segment::sealed_counts(raw) {
                Some(c) => {
                    count += c.records;
                    empty += c.empty_records;
                    for t in c.tone_counts {
                        if !tones.contains(&t) {
                            tones.push(t);
                        }
                    }
                    span_sum_s += c.span_s;
                    from_sidecar += 1;
                    tracing::warn!(
                        path = %raw.display(),
                        records = c.records,
                        "summary: segment raw already pruned; counted from its sealed sidecar (no time-transfer ticks for it)"
                    );
                }
                None => {
                    tracing::warn!(path = %raw.display(), "summary: segment unreadable and no sealed sidecar; skipping");
                }
            }
            continue;
        };
        let reader = std::io::BufReader::new(file);
        let mut rr = csiq::raw::RawReader::new(reader, cfg.radio.width.to_csiq());
        let mut seg_unwrapper = csiq::FtmUnwrapper::new();
        let mut seg_first: Option<u32> = None;
        let mut seg_last: u64 = 0;

        while let Ok(Some(rec)) = rr.next_record() {
            let su = seg_unwrapper.push(rec.ftm);
            if seg_first.is_none() {
                seg_first = Some(rec.ftm);
            }
            seg_last = su;
            count += 1;
            // Recounted from the file rather than trusted from the RX counter,
            // for the same reason `records` is: the raw stream is the artefact
            // an analysis will actually read.
            if rec.iq.is_empty() || rec.iq.iter().all(|&v| v == 0) {
                empty += 1;
            }
            if !tones.contains(&rec.ntone) {
                tones.push(rec.ntone);
            }
            let u = unwrapper.push(rec.ftm);
            if first_ftm.is_none() {
                first_ftm = Some(rec.ftm);
            }
            last_unwrapped = u;

            // A record with no wallclock cannot be matched to a received frame,
            // and one from a transmitter we never stamped can never be needed.
            if rec.unix_ts_ns != 0 && ftm_macs.contains(&rec.src_mac) {
                ticks.push(rec.unix_ts_ns, rec.ftm, rec.src_mac);
            }
        }
        if let Some(first) = seg_first {
            span_sum_s += csiq::ftm_to_seconds(seg_last.saturating_sub(first as u64));
        }
    }

    ticks.seal();
    tones.sort_unstable();
    summary.records = count;
    summary.empty_records = empty;
    summary.tone_counts = tones;

    if from_sidecar > 0 {
        summary.segments_from_sidecar = Some(from_sidecar);
        if span_sum_s > 0.0 {
            summary.mean_rate_hz = count as f64 / span_sum_s;
        }
    } else if let Some(first) = first_ftm {
        let span_ticks = last_unwrapped.saturating_sub(first as u64);
        let span_s = csiq::ftm_to_seconds(span_ticks);
        if span_s > 0.0 {
            summary.mean_rate_hz = count as f64 / span_s;
        }
    }
    (summary, ticks)
}

/// Give the RX thread realtime scheduling so a scheduler stall cannot push the
/// delivery-jitter tail out (measured baseline: p50 19 µs, p99.9 5.4 ms).
///
/// Failure is non-fatal — an unprivileged run simply keeps default scheduling.
#[cfg(target_os = "linux")]
fn apply_realtime_scheduling() {
    let param = libc::sched_param { sched_priority: 50 };
    let rc = unsafe { libc::sched_setscheduler(0, libc::SCHED_RR, &param) };
    if rc != 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "could not set SCHED_RR on the RX thread; continuing with default scheduling"
        );
    } else {
        tracing::debug!("RX thread running SCHED_RR priority 50");
    }
}

#[cfg(not(target_os = "linux"))]
fn apply_realtime_scheduling() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard exists to turn "died at hour thirteen" into "refused at second
    /// zero, with the number in the message".
    #[test]
    fn a_nearly_full_spool_refuses_a_persisting_session() {
        let err = refuse_if_spool_is_low(Some(1.9), 5.0, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1.90 GB free"), "{err}");
        assert!(err.contains("5.00 GB floor"), "{err}");
        // It must say what to DO, not merely that it refused.
        assert!(err.contains("csid-prune"), "{err}");
    }

    #[test]
    fn a_roomy_spool_permits_it() {
        refuse_if_spool_is_low(Some(28.1), 5.0, true).unwrap();
    }

    /// A stream-only session writes its sidecar and nothing else, so no amount
    /// of disk pressure should stop csiscope getting a feed.
    #[test]
    fn a_stream_only_session_is_never_refused() {
        refuse_if_spool_is_low(Some(0.0), 5.0, false).unwrap();
    }

    /// An UNMEASURABLE disk must permit. A missing reading is not evidence of a
    /// full one, and refusing on it would make csid unusable wherever statvfs is
    /// unavailable.
    #[test]
    fn an_unmeasurable_spool_permits_rather_than_blocks() {
        refuse_if_spool_is_low(None, 5.0, true).unwrap();
    }

    #[test]
    fn a_zero_floor_disables_the_check() {
        refuse_if_spool_is_low(Some(0.0), 0.0, true).unwrap();
    }
}

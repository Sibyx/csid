//! Room environment: a Sensirion SCD4x CO₂ / temperature / humidity sensor on
//! the node's I²C bus, recorded continuously and independently of Wi-Fi arms.
//!
//! ## Why it is in `csid`
//!
//! CO₂ responds to people, not to phones, so it is a witness to the crowd that
//! the BLE census cannot be. It has to share the node's clock and segment
//! grammar with the CSI and BLE streams to be joined against them, which is the
//! same argument that put the BLE scanner here.
//!
//! ## Protocol source
//!
//! Every command code, timing and conversion below is taken from the Sensirion
//! SCD4x datasheet, Version 1.5, July 2023 (read 2026-11-02):
//!
//! | Fact | Datasheet |
//! |---|---|
//! | I²C address 0x62 | §3.3, Table 8 |
//! | Command codes, execution times, "during measurement" column | §3.4, Table 9 |
//! | Signal update interval 5 s in periodic mode | §3.5.1 |
//! | CO₂ = word0, T = −45 + 175·word1/(2¹⁶−1), RH = 100·word2/(2¹⁶−1) | §3.5.2, Table 11 |
//! | Only `read_measurement`, `get_data_ready_status`, `stop_periodic_measurement`, ambient pressure commands while measuring | §3.5 |
//! | 500 ms before the sensor answers after `stop_periodic_measurement` | §3.5.3 |
//! | Data ready ⇔ low 11 bits of the status word ≠ 0 | §3.8.2, Table 23 |
//! | ASC on by default; set/get 0x2416 / 0x2313; persistence needs `persist_settings` | §3.7.2, §3.7.3 |
//! | ASC assumes 400 ppm air at least once a week | §3.7 |
//! | EEPROM rated for at least 2000 writes | §3.9.1 |
//! | Serial = word0<<32 · word1<<16 · word2 | §3.9.2, Table 25 |
//! | CRC-8: poly 0x31, init 0xFF, no reflection, final XOR 0; CRC(0xBEEF) = 0x92 | §3.11, Table 37 (two example CRCs elsewhere are typos; see the tests) |
//! | Power-up ≤ 30 ms; SCL ≤ 400 kHz | §2.4, Table 7 |
//!
//! ## Settings this reader changes, and does not
//!
//! ASC is set from the command line at every start and NEVER persisted:
//! `persist_settings` writes EEPROM, which has a finite write budget, and a
//! power cycle that silently returns the sensor to ASC-on is visible in every
//! seal (`asc_enabled` is read back from the sensor, not assumed). Altitude,
//! pressure and the temperature offset are read and recorded, not set.
//!
//! ## Ownership of the bus
//!
//! The continuous daemon is the only process that talks to the sensor. It
//! also writes the node_exporter textfile itself, after each sample, because a
//! second process opening the bus mid-transaction would corrupt both reads.
//!
//! ## No sensor is not a failure
//!
//! A node can be enabled before its sensor is wired, and a cable can come
//! loose. The daemon then waits: it logs why once, publishes
//! `csid_env_sensor_up 0` and looks again every 30 s. It exits non-zero only
//! when its own segment root cannot be written.
//! `csid env-probe` exists for bring-up and refuses nothing: run it only while
//! `csid-env.service` is stopped.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::util::{now_unix_ns, rfc3339_utc};

/// Seal schema of one sealed segment directory.
pub const SEAL_SCHEMA: &str = "env-continuous/1";
/// Row schema of `samples.jsonl`.
pub const ROWS_SCHEMA: &str = "env-sample/1";
pub const ROWS_NAME: &str = "samples.jsonl";
/// The SCD4x I²C address (datasheet §3.3).
pub const SCD4X_ADDR: u16 = 0x62;
pub const DEFAULT_BUS: &str = "/dev/i2c-1";

/// SCD4x commands (datasheet Table 9).
pub mod cmd {
    pub const START_PERIODIC: u16 = 0x21b1;
    pub const READ_MEASUREMENT: u16 = 0xec05;
    pub const STOP_PERIODIC: u16 = 0x3f86;
    pub const GET_TEMPERATURE_OFFSET: u16 = 0x2318;
    pub const GET_SENSOR_ALTITUDE: u16 = 0x2322;
    pub const SET_ASC_ENABLED: u16 = 0x2416;
    pub const GET_ASC_ENABLED: u16 = 0x2313;
    pub const GET_DATA_READY: u16 = 0xe4b8;
    pub const GET_SERIAL: u16 = 0x3682;
}

/// Sensirion CRC-8 over one data word (datasheet §3.11).
pub fn crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0xff;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x31
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Split a response of `3·n` bytes into `n` words, checking every CRC.
pub fn decode_words(buf: &[u8]) -> Result<Vec<u16>> {
    anyhow::ensure!(
        buf.len() % 3 == 0,
        "SCD4x response of {} bytes is not whole words",
        buf.len()
    );
    buf.chunks(3)
        .enumerate()
        .map(|(i, c)| {
            let got = crc8(&c[..2]);
            anyhow::ensure!(
                got == c[2],
                "SCD4x CRC mismatch in word {i}: computed 0x{got:02x}, received 0x{:02x}",
                c[2]
            );
            Ok(u16::from_be_bytes([c[0], c[1]]))
        })
        .collect()
}

/// A command with one argument word: command, word, CRC (datasheet §3.3).
pub fn encode_write(command: u16, word: u16) -> [u8; 5] {
    let [c0, c1] = command.to_be_bytes();
    let [w0, w1] = word.to_be_bytes();
    [c0, c1, w0, w1, crc8(&[w0, w1])]
}

/// One periodic measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measurement {
    pub co2_ppm: u16,
    pub temperature_c: f64,
    pub rh_pct: f64,
}

impl Measurement {
    /// Datasheet §3.5.2, Table 11.
    pub fn from_words(w: &[u16]) -> Result<Self> {
        anyhow::ensure!(
            w.len() == 3,
            "read_measurement returns 3 words, got {}",
            w.len()
        );
        Ok(Self {
            co2_ppm: w[0],
            temperature_c: -45.0 + 175.0 * f64::from(w[1]) / 65535.0,
            rh_pct: 100.0 * f64::from(w[2]) / 65535.0,
        })
    }
}

/// The raw byte channel to the sensor. One `write` or `read` is one I²C
/// transaction (START … STOP).
pub trait Bus {
    fn write(&mut self, bytes: &[u8]) -> Result<()>;
    fn read(&mut self, buf: &mut [u8]) -> Result<()>;
}

/// The SCD4x command set this reader uses.
pub struct Scd4x<B: Bus> {
    bus: B,
    sleep: fn(Duration),
}

impl<B: Bus> Scd4x<B> {
    pub fn new(bus: B) -> Self {
        Self {
            bus,
            sleep: std::thread::sleep,
        }
    }

    /// A sensor whose waits are replaced, for tests.
    pub fn with_sleep(bus: B, sleep: fn(Duration)) -> Self {
        Self { bus, sleep }
    }

    fn send(&mut self, command: u16) -> Result<()> {
        self.bus.write(&command.to_be_bytes())
    }

    fn read_words(&mut self, command: u16, n: usize, exec: Duration) -> Result<Vec<u16>> {
        self.send(command)?;
        (self.sleep)(exec);
        let mut buf = vec![0u8; 3 * n];
        self.bus.read(&mut buf)?;
        decode_words(&buf)
    }

    /// Stop a running periodic measurement. Safe when none runs (§3.4: the
    /// command is allowed during measurement, and a sensor in idle ignores it).
    pub fn stop_periodic(&mut self) -> Result<()> {
        self.send(cmd::STOP_PERIODIC)?;
        (self.sleep)(Duration::from_millis(500));
        Ok(())
    }

    pub fn start_periodic(&mut self) -> Result<()> {
        self.send(cmd::START_PERIODIC)
    }

    /// The 48-bit serial (§3.9.2). Also the presence check: a missing sensor
    /// NACKs here.
    pub fn serial(&mut self) -> Result<u64> {
        let w = self.read_words(cmd::GET_SERIAL, 3, Duration::from_millis(1))?;
        Ok((u64::from(w[0]) << 32) | (u64::from(w[1]) << 16) | u64::from(w[2]))
    }

    /// Set ASC in RAM only. Never followed by `persist_settings`.
    pub fn set_asc(&mut self, enabled: bool) -> Result<()> {
        self.bus
            .write(&encode_write(cmd::SET_ASC_ENABLED, u16::from(enabled)))?;
        (self.sleep)(Duration::from_millis(1));
        Ok(())
    }

    pub fn asc_enabled(&mut self) -> Result<bool> {
        Ok(self.read_words(cmd::GET_ASC_ENABLED, 1, Duration::from_millis(1))?[0] != 0)
    }

    /// Temperature offset in °C (§3.6.2).
    pub fn temperature_offset_c(&mut self) -> Result<f64> {
        let w = self.read_words(cmd::GET_TEMPERATURE_OFFSET, 1, Duration::from_millis(1))?;
        Ok(f64::from(w[0]) * 175.0 / 65535.0)
    }

    /// Sensor altitude in metres (§3.6.4).
    pub fn altitude_m(&mut self) -> Result<u16> {
        Ok(self.read_words(cmd::GET_SENSOR_ALTITUDE, 1, Duration::from_millis(1))?[0])
    }

    pub fn data_ready(&mut self) -> Result<bool> {
        Ok(self.read_words(cmd::GET_DATA_READY, 1, Duration::from_millis(1))?[0] & 0x07ff != 0)
    }

    pub fn read_measurement(&mut self) -> Result<Measurement> {
        Measurement::from_words(&self.read_words(
            cmd::READ_MEASUREMENT,
            3,
            Duration::from_millis(1),
        )?)
    }
}

/// What a seal records about the sensor. Read from the sensor, never assumed.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorInfo {
    pub serial: u64,
    pub asc_enabled: bool,
    pub temperature_offset_c: f64,
    pub altitude_m: u16,
}

/// Idle the sensor, read its identity and settings, set ASC, start measuring.
pub fn bring_up<B: Bus>(s: &mut Scd4x<B>, asc: bool) -> Result<SensorInfo> {
    s.stop_periodic()
        .context("stopping a previous periodic measurement")?;
    let serial = s
        .serial()
        .context("reading the SCD4x serial: no sensor answers at 0x62 on this bus")?;
    s.set_asc(asc)?;
    let info = SensorInfo {
        serial,
        asc_enabled: s.asc_enabled()?,
        temperature_offset_c: s.temperature_offset_c()?,
        altitude_m: s.altitude_m()?,
    };
    anyhow::ensure!(
        info.asc_enabled == asc,
        "asked for ASC {} but the sensor reports {}",
        on_off(asc),
        on_off(info.asc_enabled)
    );
    s.start_periodic()?;
    Ok(info)
}

fn on_off(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

// --- Linux I²C character device ------------------------------------------------

#[cfg(target_os = "linux")]
pub struct I2cDev {
    file: std::fs::File,
}

#[cfg(target_os = "linux")]
impl I2cDev {
    /// `I2C_SLAVE` from `<linux/i2c-dev.h>`.
    const I2C_SLAVE: libc::c_ulong = 0x0703;

    pub fn open(path: &Path, addr: u16) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| {
                format!(
                    "opening {}. If it does not exist, the i2c-dev module is not loaded \
                     (`modprobe i2c-dev`) or dtparam=i2c_arm=on is missing from config.txt",
                    path.display()
                )
            })?;
        // SAFETY: a plain ioctl on a file descriptor we own; the argument is an integer.
        let rc = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                Self::I2C_SLAVE as _,
                libc::c_ulong::from(addr),
            )
        };
        if rc < 0 {
            anyhow::bail!(
                "I2C_SLAVE 0x{addr:02x} on {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        Ok(Self { file })
    }
}

#[cfg(target_os = "linux")]
impl Bus for I2cDev {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write;
        let n = self
            .file
            .write(bytes)
            .context("I2C write (NACK or bus error)")?;
        anyhow::ensure!(n == bytes.len(), "short I2C write: {n} of {}", bytes.len());
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<()> {
        use std::io::Read;
        let n = self
            .file
            .read(buf)
            .context("I2C read (NACK or bus error)")?;
        anyhow::ensure!(n == buf.len(), "short I2C read: {n} of {}", buf.len());
        Ok(())
    }
}

// --- the rotating, sealed archive -------------------------------------------------

fn segment_index(unix_ns: u64, segment_s: u64) -> u64 {
    unix_ns / 1_000_000_000 / segment_s
}

/// CLOCK_MONOTONIC in nanoseconds: survives the chrony step these RTC-less
/// nodes take after boot, so a reader can see a seam the wall clock hides.
#[cfg(unix)]
pub fn mono_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes into the timespec we pass and nothing else.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

/// Off Unix (a Windows dev build; no sensor bus exists there) there is no
/// CLOCK_MONOTONIC: nanoseconds since the first call, still monotonic, but not
/// comparable with a Linux node's value.
#[cfg(not(unix))]
pub fn mono_ns() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
}

/// Wall-clock aligned 30-minute (configurable) segments, the BLE grammar:
/// `{host}_env-continuous_{started_ns}/` holding `samples.jsonl` and, once
/// sealed, `session.json`. A segment is shippable only when sealed.
pub struct EnvLog {
    root: PathBuf,
    host: String,
    sensor: SensorInfo,
    segment_s: u64,
    index: u64,
    started_ns: u64,
    dir: PathBuf,
    rows: u64,
    read_errors: u64,
    out: std::io::BufWriter<std::fs::File>,
}

impl EnvLog {
    pub fn open(root: &Path, host: &str, sensor: SensorInfo, segment: Duration) -> Result<Self> {
        let segment_s = segment.as_secs();
        anyhow::ensure!(segment_s >= 60, "env segments must be at least 60 seconds");
        anyhow::ensure!(
            86_400 % segment_s == 0,
            "env segment length must divide a day (e.g. 5m, 15m, 30m, 1h); got {segment_s} s"
        );
        Self::open_at(root, host, sensor, segment_s, now_unix_ns())
    }

    fn open_at(
        root: &Path,
        host: &str,
        sensor: SensorInfo,
        segment_s: u64,
        at_ns: u64,
    ) -> Result<Self> {
        let dir = root.join(format!("{host}_env-continuous_{at_ns}"));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(ROWS_NAME))?;
        Ok(Self {
            root: root.to_owned(),
            host: host.to_owned(),
            sensor,
            segment_s,
            index: segment_index(at_ns, segment_s),
            started_ns: at_ns,
            dir,
            rows: 0,
            read_errors: 0,
            out: std::io::BufWriter::new(file),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Append one sample, rotating first if `ts` has left this segment.
    pub fn append(&mut self, m: &Measurement, ts_ns: u64, mono: u64) -> Result<()> {
        self.rotate_at(ts_ns)?;
        let row = serde_json::json!({
            "schema": ROWS_SCHEMA,
            "ts_unix_ns": ts_ns,
            "mono_ns": mono,
            "co2_ppm": m.co2_ppm,
            "temperature_c": (m.temperature_c * 100.0).round() / 100.0,
            "rh_pct": (m.rh_pct * 100.0).round() / 100.0,
        });
        serde_json::to_writer(&mut self.out, &row)?;
        self.out.write_all(b"\n")?;
        // One line per 5 s: flushing each one costs nothing and bounds the loss
        // on a pulled plug to the line being written.
        self.out.flush()?;
        self.rows += 1;
        Ok(())
    }

    pub fn note_read_error(&mut self) {
        self.read_errors += 1;
    }

    /// Rotate when the wall clock has left this segment, so a sensor that
    /// stops answering still seals on time.
    pub fn rotate_if_due(&mut self) -> Result<()> {
        self.rotate_at(now_unix_ns())
    }

    fn rotate_at(&mut self, ts_ns: u64) -> Result<()> {
        if segment_index(ts_ns, self.segment_s) == self.index {
            return Ok(());
        }
        let next = Self::open_at(
            &self.root,
            &self.host,
            self.sensor.clone(),
            self.segment_s,
            ts_ns,
        )?;
        let old = std::mem::replace(self, next);
        old.seal()
    }

    /// Write `session.json` (tmp, fsync, rename): the one signal that the
    /// segment is complete and may ship.
    pub fn seal(mut self) -> Result<()> {
        self.out.flush()?;
        self.out.get_ref().sync_all()?;
        let ended_ns = now_unix_ns();
        let nominal = self.index * self.segment_s;
        let seal = serde_json::json!({
            "schema": SEAL_SCHEMA, "rows_schema": ROWS_SCHEMA, "rows_file": ROWS_NAME,
            "session_id": self.dir.file_name().map(|s| s.to_string_lossy().into_owned()),
            "host": self.host,
            "started_utc": rfc3339_utc(self.started_ns / 1_000_000_000),
            "ended_utc": rfc3339_utc(ended_ns / 1_000_000_000),
            "started_unix_ns": self.started_ns, "ended_unix_ns": ended_ns,
            "segment_s": self.segment_s, "segment_index": self.index,
            "nominal_start_utc": rfc3339_utc(nominal),
            "nominal_end_utc": rfc3339_utc(nominal + self.segment_s),
            "rows": self.rows, "read_errors": self.read_errors,
            "sensor": {
                "model": "SCD4x", "i2c_address": format!("0x{SCD4X_ADDR:02x}"),
                "serial": self.sensor.serial,
                "asc_enabled": self.sensor.asc_enabled, "asc_persisted": false,
                "temperature_offset_c": (self.sensor.temperature_offset_c * 100.0).round() / 100.0,
                "altitude_m": self.sensor.altitude_m,
                "mode": "periodic", "update_interval_s": 5,
            },
            "csid_version": crate::VERSION,
        });
        let tmp = self.dir.join("session.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&seal)?)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .sync_all()?;
        std::fs::rename(&tmp, self.dir.join("session.json"))?;
        tracing::info!(session_id = %self.dir.display(), rows = self.rows, "env segment sealed");
        Ok(())
    }
}

// --- node_exporter textfile ----------------------------------------------------------

/// The last sample as textfile-collector input. Absent readings emit no
/// sample: a missing series is visibly missing, a zero ppm is a lie.
pub fn prometheus_text(
    info: &SensorInfo,
    last: Option<(&Measurement, u64)>,
    read_errors: u64,
) -> String {
    let l = format!("serial=\"{}\"", info.serial);
    let mut s = String::new();
    let mut gauge = |name: &str, help: &str, value: String| {
        s.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name}{{{l}}} {value}\n"
        ));
    };
    gauge("csid_env_sensor_up", SENSOR_UP_HELP, "1".to_string());
    if let Some((m, ts_ns)) = last {
        gauge(
            "csid_env_co2_ppm",
            "SCD4x CO2 concentration.",
            m.co2_ppm.to_string(),
        );
        gauge(
            "csid_env_temperature_celsius",
            "SCD4x temperature (self-heating not removed).",
            format!("{:.2}", m.temperature_c),
        );
        gauge(
            "csid_env_relative_humidity_percent",
            "SCD4x relative humidity.",
            format!("{:.2}", m.rh_pct),
        );
        gauge(
            "csid_env_last_sample_unix_seconds",
            "Wall time of the last SCD4x sample.",
            format!("{:.3}", ts_ns as f64 / 1e9),
        );
    }
    gauge(
        "csid_env_asc_enabled",
        "SCD4x automatic self-calibration, read back from the sensor.",
        u8::from(info.asc_enabled).to_string(),
    );
    s.push_str(&format!(
        "# HELP csid_env_read_errors_total SCD4x reads that failed since the daemon started.\n\
         # TYPE csid_env_read_errors_total counter\ncsid_env_read_errors_total{{{l}}} {read_errors}\n"
    ));
    s
}

const SENSOR_UP_HELP: &str =
    "1 while an SCD4x answers on the bus, 0 while the daemon waits for one.";

/// The textfile while no sensor answers: only `csid_env_sensor_up 0`. No serial
/// label, because no sensor has told us one.
pub fn prometheus_absent() -> String {
    format!(
        "# HELP csid_env_sensor_up {SENSOR_UP_HELP}\n# TYPE csid_env_sensor_up gauge\ncsid_env_sensor_up 0\n"
    )
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("prom.tmp");
    std::fs::write(&tmp, text.as_bytes()).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("installing {}", path.display()))?;
    Ok(())
}

/// The textfile is telemetry, not the record: a failed write is logged and the
/// recording goes on.
fn publish(opts: &ContinuousOptions, text: &str) {
    if let Some(p) = &opts.textfile {
        if let Err(e) = write_atomic(p, text) {
            tracing::warn!("could not write the env textfile: {e:#}");
        }
    }
}

// --- the daemon loop -------------------------------------------------------------------

/// Consecutive failed polls after which the sensor counts as gone. At one poll
/// a second, about a minute. The segment is then sealed and the daemon goes
/// back to waiting for a sensor; it does not exit.
pub const MAX_CONSECUTIVE_ERRORS: u32 = 60;

/// How often the daemon looks for a sensor while none answers.
pub const ABSENT_RETRY: Duration = Duration::from_secs(30);

pub struct ContinuousOptions {
    pub root: PathBuf,
    pub segment: Duration,
    pub asc: bool,
    pub textfile: Option<PathBuf>,
    /// Data-ready poll interval. 1 s against the sensor's 5 s update.
    pub poll: Duration,
    /// Retry interval while no sensor answers ([`ABSENT_RETRY`]).
    pub absent_retry: Duration,
}

/// Sleep `d`, waking early when `stop` is set.
fn sleep_unless_stopped(d: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(200);
    let mut left = d;
    while !left.is_zero() && !stop.load(Ordering::Relaxed) {
        let nap = left.min(step);
        std::thread::sleep(nap);
        left -= nap;
    }
}

/// Run until `stop`, whatever the hardware does.
///
/// A node is enabled before its sensor is wired, and a cable can come loose
/// mid-run, so "no sensor" is a state, not an error. With no bus or no sensor
/// the daemon logs the reason once, publishes `csid_env_sensor_up 0` and tries
/// `open` again every `absent_retry`. A sensor that stops answering for
/// [`MAX_CONSECUTIVE_ERRORS`] polls has its segment sealed, and the daemon goes
/// back to waiting. The only error it returns is a local one: the segment root
/// cannot be written, which no retry fixes.
pub fn run_continuous<B: Bus>(
    mut open: impl FnMut() -> Result<Scd4x<B>>,
    host: &str,
    opts: &ContinuousOptions,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut last_reason: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        let attached = open().and_then(|mut s| bring_up(&mut s, opts.asc).map(|info| (s, info)));
        match attached {
            Ok((mut sensor, info)) => {
                last_reason = None;
                record(&mut sensor, info, host, opts, &stop)?;
            }
            Err(e) => {
                let reason = format!("{e:#}");
                if last_reason.as_deref() != Some(reason.as_str()) {
                    tracing::warn!(
                        "no SCD4x answering; looking again every {} s: {reason}",
                        opts.absent_retry.as_secs()
                    );
                    last_reason = Some(reason);
                }
                publish(opts, &prometheus_absent());
                sleep_unless_stopped(opts.absent_retry, &stop);
            }
        }
    }
    Ok(())
}

/// Record from one attached sensor until `stop` or until it stops answering.
fn record<B: Bus>(
    sensor: &mut Scd4x<B>,
    info: SensorInfo,
    host: &str,
    opts: &ContinuousOptions,
    stop: &AtomicBool,
) -> Result<()> {
    tracing::info!(
        serial = info.serial,
        asc = on_off(info.asc_enabled),
        temperature_offset_c = info.temperature_offset_c,
        altitude_m = info.altitude_m,
        "SCD4x measuring"
    );
    let mut log = EnvLog::open(&opts.root, host, info.clone(), opts.segment)?;
    publish(opts, &prometheus_text(&info, None, 0));
    let mut errors_total = 0u64;
    let mut consecutive = 0u32;
    while !stop.load(Ordering::Relaxed) {
        sleep_unless_stopped(opts.poll, stop);
        let polled = sensor.data_ready().and_then(|ready| {
            if ready {
                sensor.read_measurement().map(Some)
            } else {
                Ok(None)
            }
        });
        match polled {
            Ok(Some(m)) => {
                consecutive = 0;
                let ts = now_unix_ns();
                log.append(&m, ts, mono_ns())?;
                publish(opts, &prometheus_text(&info, Some((&m, ts)), errors_total));
            }
            Ok(None) => consecutive = 0,
            Err(e) => {
                errors_total += 1;
                consecutive += 1;
                log.note_read_error();
                tracing::warn!("SCD4x poll failed ({consecutive} in a row): {e:#}");
                if consecutive >= MAX_CONSECUTIVE_ERRORS {
                    tracing::warn!(
                        serial = info.serial,
                        "SCD4x stopped answering; sealing the segment and waiting for a sensor"
                    );
                    log.seal()?;
                    publish(opts, &prometheus_absent());
                    return Ok(());
                }
            }
        }
        log.rotate_if_due()?;
    }
    // Stopped: seal what we have, then idle the sensor.
    log.seal()?;
    if let Err(e) = sensor.stop_periodic() {
        tracing::warn!("could not stop the SCD4x periodic measurement: {e:#}");
    }
    Ok(())
}

/// Bring-up check: identity, settings and `seconds` of samples, printed.
pub fn probe<B: Bus>(sensor: &mut Scd4x<B>, asc: bool, seconds: u64, json: bool) -> Result<()> {
    let info = bring_up(sensor, asc)?;
    let mut samples = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(1));
        if sensor.data_ready()? {
            let m = sensor.read_measurement()?;
            if !json {
                println!(
                    "{}  CO2 {:>5} ppm  T {:>6.2} °C  RH {:>5.1} %",
                    rfc3339_utc(now_unix_ns() / 1_000_000_000),
                    m.co2_ppm,
                    m.temperature_c,
                    m.rh_pct
                );
            }
            samples.push(m);
        }
    }
    sensor.stop_periodic()?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "serial": info.serial, "asc_enabled": info.asc_enabled,
                "temperature_offset_c": info.temperature_offset_c, "altitude_m": info.altitude_m,
                "samples": samples.iter().map(|m| serde_json::json!({
                    "co2_ppm": m.co2_ppm, "temperature_c": m.temperature_c, "rh_pct": m.rh_pct,
                })).collect::<Vec<_>>(),
            })
        );
    } else {
        println!(
            "serial {}  ASC {}  T offset {:.2} °C  altitude {} m  samples {}",
            info.serial,
            on_off(info.asc_enabled),
            info.temperature_offset_c,
            info.altitude_m,
            samples.len()
        );
    }
    anyhow::ensure!(
        !samples.is_empty(),
        "the sensor answered but produced no sample in {seconds} s (needs ≥ 6 s)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// The datasheet's normative vector (Table 37) and every example CRC that
    /// is consistent with it. Two printed examples are not, and they cannot
    /// both be right: Table 17 prints 0x42 and Table 18 prints 0xb6 for the
    /// SAME word 0x03db. The Table 37 algorithm gives 0x42, and it also gives
    /// 0x33 (not the printed 0x7b) for Table 11's 0x01f4. 16 of 18 printed
    /// CRCs match, so the two are typos in v1.5 (checked 2026-11-02).
    #[test]
    fn crc_matches_the_datasheet_algorithm_and_its_consistent_examples() {
        let vectors: [(u16, u8, &str); 16] = [
            (0xbeef, 0x92, "Table 37"),
            (0x6667, 0xa2, "Table 11 T"),
            (0x5eb9, 0x3c, "Table 11 RH"),
            (0x07e6, 0x48, "Table 13"),
            (0x0912, 0x63, "Table 14"),
            (0x079e, 0x09, "Table 15"),
            (0x044c, 0x42, "Table 16"),
            (0x03db, 0x42, "Table 17"),
            (0x01e0, 0xb4, "Table 19 in"),
            (0x7fce, 0x7b, "Table 19 out"),
            (0x0001, 0xb0, "Table 20"),
            (0x0000, 0x81, "Table 21"),
            (0x8000, 0xa2, "Table 23"),
            (0xf896, 0x31, "Table 25"),
            (0x9f07, 0xc2, "Table 25"),
            (0x3bbe, 0x89, "Table 25"),
        ];
        for (word, crc, at) in vectors {
            assert_eq!(crc8(&word.to_be_bytes()), crc, "{at}: 0x{word:04x}");
        }
        // The two printed typos, pinned so nobody "fixes" the algorithm to them.
        assert_eq!(crc8(&[0x01, 0xf4]), 0x33, "Table 11 prints 0x7b");
        assert_eq!(crc8(&[0x03, 0xdb]), 0x42, "Table 18 prints 0xb6");
    }

    #[test]
    fn the_table_11_example_decodes_to_500_ppm_25_c_37_pct() {
        // CO2 word with the algorithm's CRC (0x33); see the test above.
        let w = decode_words(&[0x01, 0xf4, 0x33, 0x66, 0x67, 0xa2, 0x5e, 0xb9, 0x3c]).unwrap();
        let m = Measurement::from_words(&w).unwrap();
        assert_eq!(m.co2_ppm, 500);
        assert!((m.temperature_c - 25.0).abs() < 0.01, "{}", m.temperature_c);
        assert!((m.rh_pct - 37.0).abs() < 0.01, "{}", m.rh_pct);
    }

    #[test]
    fn a_corrupt_crc_is_an_error_not_a_reading() {
        let err = decode_words(&[0x01, 0xf4, 0x7c]).unwrap_err().to_string();
        assert!(err.contains("CRC mismatch"), "{err}");
    }

    #[test]
    fn writing_asc_off_carries_the_crc_of_zero() {
        assert_eq!(
            encode_write(cmd::SET_ASC_ENABLED, 0),
            [0x24, 0x16, 0x00, 0x00, 0x81]
        );
    }

    /// A scripted sensor: records every write, answers reads from a queue.
    struct FakeBus {
        writes: Vec<Vec<u8>>,
        replies: VecDeque<Vec<u8>>,
    }

    impl Bus for FakeBus {
        fn write(&mut self, bytes: &[u8]) -> Result<()> {
            self.writes.push(bytes.to_vec());
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8]) -> Result<()> {
            let r = self
                .replies
                .pop_front()
                .context("NACK: no scripted reply")?;
            anyhow::ensure!(
                r.len() == buf.len(),
                "scripted {} bytes, asked {}",
                r.len(),
                buf.len()
            );
            buf.copy_from_slice(&r);
            Ok(())
        }
    }

    fn word(w: u16) -> Vec<u8> {
        let b = w.to_be_bytes();
        vec![b[0], b[1], crc8(&b)]
    }

    fn no_sleep(_: Duration) {}

    /// Table 25: 0xf896 0x9f07 0x3bbe is serial 273'325'796'834'238.
    #[test]
    fn bring_up_reads_the_serial_sets_asc_off_and_starts() {
        let mut serial = word(0xf896);
        serial.extend(word(0x9f07));
        serial.extend(word(0x3bbe));
        let bus = FakeBus {
            writes: vec![],
            replies: VecDeque::from(vec![serial, word(0), word(0x0912), word(0)]),
        };
        let mut s = Scd4x::with_sleep(bus, no_sleep);
        let info = bring_up(&mut s, false).unwrap();
        assert_eq!(info.serial, 273_325_796_834_238);
        assert!(!info.asc_enabled);
        assert!((info.temperature_offset_c - 6.2).abs() < 0.01); // Table 14
        let sent: Vec<&[u8]> = s.bus.writes.iter().map(|w| w.as_slice()).collect();
        assert_eq!(sent[0], &[0x3f, 0x86]); // stop first
        assert_eq!(sent[2], &[0x24, 0x16, 0x00, 0x00, 0x81]); // ASC off, RAM only
        assert_eq!(*sent.last().unwrap(), &[0x21, 0xb1]); // then start
        assert!(
            !s.bus.writes.iter().any(|w| w.as_slice() == [0x36, 0x15]),
            "persist_settings must never be sent"
        );
    }

    #[test]
    fn a_sensor_that_ignores_asc_off_fails_bring_up() {
        let mut serial = word(1);
        serial.extend(word(2));
        serial.extend(word(3));
        let bus = FakeBus {
            writes: vec![],
            replies: VecDeque::from(vec![serial, word(1), word(0), word(0)]),
        };
        let err = bring_up(&mut Scd4x::with_sleep(bus, no_sleep), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ASC off but the sensor reports on"), "{err}");
    }

    #[test]
    fn no_sensor_on_the_bus_names_the_address() {
        let bus = FakeBus {
            writes: vec![],
            replies: VecDeque::new(),
        };
        let err = format!(
            "{:#}",
            bring_up(&mut Scd4x::with_sleep(bus, no_sleep), false).unwrap_err()
        );
        assert!(err.contains("0x62"), "{err}");
    }

    fn info() -> SensorInfo {
        SensorInfo {
            serial: 42,
            asc_enabled: false,
            temperature_offset_c: 4.0,
            altitude_m: 0,
        }
    }

    fn tmp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("csid-env-{tag}-{}", now_unix_ns()))
    }

    const SEG: u64 = 60;
    const T0: u64 = (1_790_000_040 / SEG) * SEG * 1_000_000_000;
    const M: Measurement = Measurement {
        co2_ppm: 612,
        temperature_c: 22.5,
        rh_pct: 41.0,
    };

    #[test]
    fn segments_rotate_on_the_wall_clock_and_seal_with_the_sensor_identity() {
        let root = tmp_root("rotate");
        let mut log = EnvLog::open_at(&root, "monad02", info(), SEG, T0 + 1).unwrap();
        let first = log.dir().to_owned();
        log.append(&M, T0 + 2, 7).unwrap();
        log.append(&M, T0 + SEG * 1_000_000_000 - 1, 8).unwrap();
        assert!(
            !first.join("session.json").exists(),
            "an open segment must not ship"
        );
        log.append(&M, T0 + SEG * 1_000_000_000, 9).unwrap();
        let second = log.dir().to_owned();
        assert_ne!(first, second);
        log.seal().unwrap();

        let seal: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(first.join("session.json")).unwrap())
                .unwrap();
        assert_eq!(seal["schema"], SEAL_SCHEMA);
        assert_eq!(seal["rows"], 2);
        assert_eq!(seal["host"], "monad02");
        assert_eq!(seal["sensor"]["serial"], 42);
        assert_eq!(seal["sensor"]["asc_enabled"], false);
        assert_eq!(seal["sensor"]["asc_persisted"], false);
        assert!(
            seal["ended_utc"].is_string(),
            "the shipper keys on ended_utc"
        );
        let rows = std::fs::read_to_string(first.join(ROWS_NAME)).unwrap();
        let row: serde_json::Value = serde_json::from_str(rows.lines().next().unwrap()).unwrap();
        assert_eq!(row["co2_ppm"], 612);
        assert_eq!(row["mono_ns"], 7);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_segment_that_does_not_divide_a_day_is_refused() {
        let err = EnvLog::open(&tmp_root("bad"), "n", info(), Duration::from_secs(420))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("divide a day"), "{err}");
    }

    #[test]
    fn the_textfile_omits_readings_it_does_not_have() {
        let none = prometheus_text(&info(), None, 3);
        assert!(!none.contains("csid_env_co2_ppm"));
        assert!(none.contains("csid_env_read_errors_total{serial=\"42\"} 3"));
        let some = prometheus_text(&info(), Some((&M, 1_000_000_000)), 0);
        assert!(some.contains("csid_env_co2_ppm{serial=\"42\"} 612"));
        assert!(some.contains("csid_env_asc_enabled{serial=\"42\"} 0"));
        assert!(some.contains("csid_env_sensor_up{serial=\"42\"} 1"));
        assert!(prometheus_absent().contains("\ncsid_env_sensor_up 0\n"));
    }

    fn opts(root: &Path) -> ContinuousOptions {
        ContinuousOptions {
            root: root.to_owned(),
            segment: Duration::from_secs(1800),
            asc: false,
            textfile: Some(root.join("csid_env.prom")),
            poll: Duration::ZERO,
            absent_retry: Duration::ZERO,
        }
    }

    /// An enabled node with nothing wired: the daemon waits and says so. It
    /// returns only when told to stop, and returns Ok.
    #[test]
    fn no_bus_is_a_wait_not_an_exit() {
        let root = tmp_root("absent");
        std::fs::create_dir_all(&root).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, mut tries) = (stop.clone(), 0);
        let open = || -> Result<Scd4x<FakeBus>> {
            tries += 1;
            if tries == 3 {
                flag.store(true, Ordering::Relaxed);
            }
            anyhow::bail!("opening /dev/i2c-1: No such file or directory")
        };
        run_continuous(open, "monad02", &opts(&root), stop).unwrap();
        assert_eq!(tries, 3, "it kept looking");
        let prom = std::fs::read_to_string(root.join("csid_env.prom")).unwrap();
        assert!(prom.contains("csid_env_sensor_up 0"), "{prom}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A cable that comes loose: the open segment is sealed with what it has,
    /// and the daemon goes back to waiting instead of exiting.
    #[test]
    fn a_sensor_that_stops_answering_seals_its_segment_and_waits() {
        let root = tmp_root("lost");
        std::fs::create_dir_all(&root).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, mut opened) = (stop.clone(), 0);
        let open = || -> Result<Scd4x<FakeBus>> {
            opened += 1;
            if opened > 1 {
                flag.store(true, Ordering::Relaxed);
                anyhow::bail!("NACK at 0x62");
            }
            let mut serial = word(0xf896);
            serial.extend(word(0x9f07));
            serial.extend(word(0x3bbe));
            let mut sample = word(0x01f4);
            sample.extend(word(0x6667));
            sample.extend(word(0x5eb9));
            let replies = vec![serial, word(0), word(0), word(0), word(1), sample];
            Ok(Scd4x::with_sleep(
                FakeBus {
                    writes: vec![],
                    replies: VecDeque::from(replies),
                },
                no_sleep,
            ))
        };
        run_continuous(open, "monad02", &opts(&root), stop).unwrap();
        assert_eq!(opened, 2, "it looked for the sensor again");
        let dirs: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(dirs.len(), 1);
        let seal: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dirs[0].path().join("session.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(seal["rows"], 1);
        assert_eq!(seal["read_errors"], MAX_CONSECUTIVE_ERRORS);
        assert_eq!(seal["sensor"]["serial"], 273_325_796_834_238u64);
        let prom = std::fs::read_to_string(root.join("csid_env.prom")).unwrap();
        assert!(prom.contains("csid_env_sensor_up 0"), "{prom}");
        std::fs::remove_dir_all(root).unwrap();
    }
}

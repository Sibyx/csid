//! Scattered power per injector link, live: the thesis statistic on the node.
//!
//! A port of `monad_knowledge/csi/scattered.py` (the monad-knowledge package)
//! with the block recipe of
//! `notebooks/studies/2026-11-26-scattered-power/fullday.py`, which produced the
//! thesis's 30-s series. Definitions, in the package's words:
//!
//! - The frames of one block are restricted to one channel **state**: the
//!   medoid of the block by a gauge-free similarity, and frames below a cut are
//!   dropped (`state_share` says how many stayed).
//! - The kept frames are **aligned**: unit power per frame, one delay slope and
//!   one phase per chain fitted to the block mean, chain order tested.
//! - **Noise** comes from each frame and the next injector frame: half the mean
//!   squared difference.
//! - The **incoherent share** in sub-blocks of 10 s and 30 s: mean per-tone
//!   variance inside each sub-block, minus the noise, over the mean power minus
//!   the noise. 0 = a static channel, 1 = nothing static.
//! - **Scattered power** = incoherent share × received power, in natural-log
//!   units: `ln(max(share_10, 1e-5)) + ln(10)/10 · mean(RSSI_a, RSSI_b)`.
//!
//! Block recipe: injector frames only (`02:6d:6f:6e:*`, 52 tones, 2 chains,
//! legacy OFDM), 30-s blocks on the wallclock grid, the four lowest tones
//! dropped (`EDGE_DROP`), every 10th frame of the block with its next frame, and
//! a block needs at least 900 frames.
//!
//! Two differences from the offline reduction, both deliberate:
//!
//! - The block is keyed by the full transmitter MAC. `fullday.py` pools every
//!   injector MAC of a capture, which is the same thing on the reference arm,
//!   where one injector sounds the channel. With two injectors, pooling would
//!   pair a frame with the *other* injector's next frame and read the link
//!   difference as noise.
//! - A block never spans a capture restart in the offline reduction (one
//!   segment file at a time). Live, the block simply continues.
//!
//! The arithmetic is f64 throughout; the package mixes complex64 and
//! complex128. `tests::matches_the_package_statistic` pins the agreement on a
//! fixture that the package itself computed.
//!
//! Grounding for the split into static and affected power:
//! Patwari & Wilson 2011 (`patwari2011_a21d`) and Wilson & Patwari 2011
//! (`wilson2011_f62c`) model a link as static multipath plus the multipath a
//! moving person affects. Measured in this project, the series is proportional
//! to the Bluetooth devices in range of the receiver. It is not a head count.

use std::collections::{HashMap, VecDeque};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use csiq::CsiRecord;
use rustfft::num_complex::{Complex32, Complex64};
use serde::Serialize;

/// The fleet injector's MAC prefix, `02:6d:6f:6e` ("\x02mon").
pub const INJECTOR_PREFIX: [u8; 4] = [0x02, 0x6d, 0x6f, 0x6e];
/// Tones dropped at the low edge of a 52-tone 20 MHz record (subcarriers −26..−23).
pub const EDGE_DROP: usize = 4;
/// Delivered tones of the legacy 20 MHz record.
pub const NTONE: usize = 52;
/// Tones the statistic reads.
pub const TONES: usize = NTONE - EDGE_DROP;
/// Receive chains the statistic reads.
pub const CHAINS: usize = 2;
/// Block length, seconds, on the wallclock grid.
pub const BLOCK_S: u64 = 30;
/// Every `STEP`-th frame of a block, paired with its next frame.
pub const STEP: u64 = 10;
/// Fewest injector frames a block needs (`3 * STEP * 30` in `fullday.py`).
pub const MIN_FRAMES: u64 = 3 * STEP * 30;
/// Sub-block lengths, seconds.
pub const SUB_SECONDS: [f64; 2] = [10.0, 30.0];
/// Blocks kept per link: six hours.
pub const HISTORY: usize = 720;
/// The floor under the share before the logarithm.
const FLOOR: f64 = 1e-5;
const FRAME: usize = CHAINS * TONES;

type C = Complex64;

/// `k` of the tones the statistic reads: −22..−1, 1..26.
pub fn subcarriers() -> [f64; TONES] {
    let mut k = [0.0; TONES];
    let all = (-26..=-1).chain(1..=26);
    for (slot, v) in k.iter_mut().zip(all.skip(EDGE_DROP)) {
        *slot = v as f64;
    }
    k
}

/// numpy's `linspace(start, stop, n)`: `start + i * step`, the last point exact.
fn linspace(start: f64, stop: f64, n: usize) -> Vec<f64> {
    let step = (stop - start) / (n - 1) as f64;
    let mut v: Vec<f64> = (0..n).map(|i| start + i as f64 * step).collect();
    v[n - 1] = stop;
    v
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n == 0 {
        return f64::NAN;
    }
    if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    }
}

/// `steer[s][t] = exp(-i · slope_s · k_t)`.
fn steering(slopes: &[f64], k: &[f64; TONES]) -> Vec<[C; TONES]> {
    slopes
        .iter()
        .map(|&sl| {
            let mut row = [C::new(0.0, 0.0); TONES];
            for (r, &kt) in row.iter_mut().zip(k) {
                *r = C::from_polar(1.0, -sl * kt);
            }
            row
        })
        .collect()
}

/// Largest `|Σ_t p_t · steer[s][t]|` over the slopes, and its first index.
fn best_slope(p: &[C; TONES], steer: &[[C; TONES]]) -> (f64, usize) {
    let mut best = (f64::NEG_INFINITY, 0);
    for (j, row) in steer.iter().enumerate() {
        let mut acc = C::new(0.0, 0.0);
        for t in 0..TONES {
            acc += p[t] * row[t];
        }
        let v = acc.norm();
        if v > best.0 {
            best = (v, j);
        }
    }
    best
}

fn norm(x: &[C]) -> f64 {
    x.iter().map(|c| c.norm_sqr()).sum::<f64>().sqrt()
}

/// Per frame, the product over chains of the correlation with `reference`,
/// maximised over phase and delay slope (`scattered.similarity`).
pub fn similarity(h: &[[C; FRAME]], reference: &[C; FRAME], k: &[f64; TONES]) -> Vec<f64> {
    let steer = steering(&linspace(-0.3, 0.3, 301), k);
    let mut out = vec![1.0; h.len()];
    for c in 0..CHAINS {
        let r = &reference[c * TONES..(c + 1) * TONES];
        let rn = norm(r);
        for (o, f) in out.iter_mut().zip(h) {
            let x = &f[c * TONES..(c + 1) * TONES];
            let mut p = [C::new(0.0, 0.0); TONES];
            for t in 0..TONES {
                p[t] = x[t] * r[t].conj();
            }
            let (s, _) = best_slope(&p, &steer);
            *o *= s / (norm(x) * rn + 1e-9);
        }
    }
    out
}

/// Similarity of every frame to the medoid of the block (15 candidates), and
/// the medoid's index (`scattered.dominant`).
pub fn dominant(h: &[[C; FRAME]], k: &[f64; TONES]) -> (Vec<f64>, usize) {
    let n = h.len();
    let cand: Vec<usize> = linspace(0.0, (n - 1) as f64, 15)
        .into_iter()
        .map(|x| x as usize)
        .collect();
    let stride = (n / 60).max(1);
    let sub: Vec<[C; FRAME]> = h.iter().step_by(stride).copied().collect();
    let mut q = cand[0];
    let mut best = f64::NEG_INFINITY;
    for &i in &cand {
        let m = median(&similarity(&sub, &h[i], k));
        if m > best {
            best = m;
            q = i;
        }
    }
    (similarity(h, &h[q], k), q)
}

fn rotate_chains_to(y: &mut [C; FRAME], reference: &[C; FRAME]) {
    for c in 0..CHAINS {
        let mut a = C::new(0.0, 0.0);
        for t in 0..TONES {
            a += y[c * TONES + t] * reference[c * TONES + t].conj();
        }
        let rot = C::from_polar(1.0, -a.arg());
        for t in 0..TONES {
            y[c * TONES + t] *= rot;
        }
    }
}

/// Unit-power frames aligned in delay slope (shared by the chains) and phase
/// (per chain) to the block mean, and per frame whether the chain order was
/// swapped (`scattered.align`, two iterations).
pub fn align(frames: &[[C; FRAME]], k: &[f64; TONES]) -> (Vec<[C; FRAME]>, Vec<bool>) {
    let n = frames.len();
    let mut h = frames.to_vec();
    for f in h.iter_mut() {
        for c in 0..CHAINS {
            let s = &mut f[c * TONES..(c + 1) * TONES];
            let p = s.iter().map(|x| x.norm_sqr()).sum::<f64>() / TONES as f64;
            let g = 1.0 / (p + 1e-12).sqrt();
            for x in s.iter_mut() {
                *x *= g;
            }
        }
    }
    let steer = steering(&linspace(-0.25, 0.25, 201), k);
    let mut reference = h[n / 2];
    let mut y = h.clone();
    let mut swap = vec![false; n];
    for _ in 0..2 {
        for (fi, f) in h.iter().enumerate() {
            let mut val = [0.0f64; 2];
            let mut arg = [0usize; 2];
            for order in 0..2 {
                // Σ_c |Σ_t x · conj(ref) · steer| per slope, then the best slope.
                let mut s = vec![0.0f64; steer.len()];
                for c in 0..CHAINS {
                    let src = if order == 0 { c } else { CHAINS - 1 - c };
                    let mut p = [C::new(0.0, 0.0); TONES];
                    for t in 0..TONES {
                        p[t] = f[src * TONES + t] * reference[c * TONES + t].conj();
                    }
                    for (j, row) in steer.iter().enumerate() {
                        let mut acc = C::new(0.0, 0.0);
                        for t in 0..TONES {
                            acc += p[t] * row[t];
                        }
                        s[j] += acc.norm();
                    }
                }
                let (mut bv, mut bj) = (f64::NEG_INFINITY, 0);
                for (j, &v) in s.iter().enumerate() {
                    if v > bv {
                        bv = v;
                        bj = j;
                    }
                }
                val[order] = bv;
                arg[order] = bj;
            }
            let w = val[1] > val[0] * 1.02;
            swap[fi] = w;
            let j = if w { arg[1] } else { arg[0] };
            let out = &mut y[fi];
            for c in 0..CHAINS {
                let src = if w { CHAINS - 1 - c } else { c };
                for t in 0..TONES {
                    out[c * TONES + t] = f[src * TONES + t] * steer[j][t];
                }
            }
            rotate_chains_to(out, &reference);
            // Fine slope: a weighted fit of the residual phase over the tones.
            for _ in 0..2 {
                let (mut num, mut den) = (0.0, 0.0);
                for c in 0..CHAINS {
                    let mut cc = [C::new(0.0, 0.0); TONES];
                    let (mut sw, mut swk) = (0.0, 0.0);
                    for t in 0..TONES {
                        cc[t] = out[c * TONES + t] * reference[c * TONES + t].conj();
                        let w = cc[t].norm();
                        sw += w;
                        swk += w * k[t];
                    }
                    let kbar = swk / (sw + 1e-9);
                    for t in 0..TONES {
                        let w = cc[t].norm();
                        let kc = k[t] - kbar;
                        num += w * kc * cc[t].arg();
                        den += w * kc * kc;
                    }
                }
                let sl = num / (den + 1e-9);
                for c in 0..CHAINS {
                    for t in 0..TONES {
                        out[c * TONES + t] *= C::from_polar(1.0, -sl * k[t]);
                    }
                }
                rotate_chains_to(out, &reference);
            }
        }
        let mut mean = [C::new(0.0, 0.0); FRAME];
        for f in &y {
            for i in 0..FRAME {
                mean[i] += f[i];
            }
        }
        for m in mean.iter_mut() {
            *m /= n as f64;
        }
        reference = mean;
    }
    (y, swap)
}

/// The block statistics of one link (`scattered.incoherent_share`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Stats {
    /// Frames kept after the state cut.
    pub n: usize,
    pub state_share: f64,
    pub noise_share: Option<f64>,
    pub swap_share: Option<f64>,
    /// Incoherent share in 10-s sub-blocks.
    pub share_10: Option<f64>,
    /// Incoherent share in 30-s sub-blocks.
    pub share_30: Option<f64>,
}

/// Block statistics of frames `h` and their next injector frames `h2`.
///
/// Frames are in time order and spread evenly over `block_seconds`. A block
/// with fewer than 60 kept frames returns `n` and `state_share` only.
pub fn incoherent_share(
    h: &[[C; FRAME]],
    h2: &[[C; FRAME]],
    k: &[f64; TONES],
    block_seconds: f64,
) -> Stats {
    let (s1, q) = dominant(h, k);
    let s2 = similarity(h2, &h[q], k);
    let cut = 0.5f64.max(median(&s1) - 0.25);
    let in_state = s1.iter().filter(|&&s| s > cut).count();
    let good: Vec<usize> = (0..h.len())
        .filter(|&i| s1[i] > cut && s2[i] > cut)
        .collect();
    let mut out = Stats {
        n: good.len(),
        state_share: in_state as f64 / h.len() as f64,
        ..Stats::default()
    };
    if good.len() < 60 {
        return out;
    }
    let n = good.len();
    let cat: Vec<[C; FRAME]> = good
        .iter()
        .map(|&i| h[i])
        .chain(good.iter().map(|&i| h2[i]))
        .collect();
    let (y, swap) = align(&cat, k);
    let (a, b) = y.split_at(n);
    let cells = (n * FRAME) as f64;
    let pw = a.iter().flatten().map(|x| x.norm_sqr()).sum::<f64>() / cells;
    let nz = 0.5
        * a.iter()
            .zip(b)
            .flat_map(|(x, z)| x.iter().zip(z).map(|(p, q)| (p - q).norm_sqr()))
            .sum::<f64>()
        / cells;
    out.noise_share = Some(nz / pw);
    out.swap_share = Some(swap[..n].iter().filter(|&&s| s).count() as f64 / n as f64);
    for (slot, sec) in [&mut out.share_10, &mut out.share_30]
        .into_iter()
        .zip(SUB_SECONDS)
    {
        // Python's round() is round-half-even.
        let w = ((n as f64 * sec / block_seconds).round_ties_even() as usize).max(4);
        if w > n {
            continue;
        }
        let mut parts = Vec::new();
        let mut i = 0;
        while i + w <= n {
            let x = &a[i..i + w];
            let mut v = 0.0;
            for cell in 0..FRAME {
                let m = x.iter().map(|f| f[cell]).sum::<C>() / w as f64;
                v += x.iter().map(|f| (f[cell] - m).norm_sqr()).sum::<f64>() / (w - 1) as f64;
            }
            parts.push(v / FRAME as f64);
            i += w;
        }
        let v = parts.iter().sum::<f64>() / parts.len() as f64;
        *slot = Some((v - nz).max(1e-6) / (pw - nz));
    }
    out
}

/// Scattered power in natural-log units (`scattered.scattered_power`).
pub fn scattered_power(share: f64, rssi_a_dbm: f64, rssi_b_dbm: f64) -> f64 {
    share.max(FLOOR).ln() + std::f64::consts::LN_10 / 10.0 * (rssi_a_dbm + rssi_b_dbm) / 2.0
}

// -- the live tracker ---------------------------------------------------------

/// One closed block of one link.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Point {
    /// Block start, Unix seconds (a multiple of [`BLOCK_S`]).
    pub start_s: u64,
    /// Injector frames of this link in the block.
    pub frames: u64,
    pub stats: Stats,
    pub rssi_a: f64,
    pub rssi_b: f64,
    /// `ln` scattered power from `share_10`; `None` when the block had too few
    /// frames or too few in one state.
    pub sp: Option<f64>,
    /// Wall time of the reduction, milliseconds.
    pub compute_ms: f64,
}

/// The series of one link.
#[derive(Debug, Clone)]
pub struct Series {
    pub mac: [u8; 6],
    pub points: VecDeque<Point>,
    /// Frames in the block still open.
    pub open_frames: u64,
}

/// Is this the injector's legacy 52-tone 2-chain record?
pub fn is_link_record(rec: &CsiRecord) -> bool {
    rec.src_mac[..4] == INJECTOR_PREFIX
        && rec.ntone as usize == NTONE
        && rec.nrx as usize == CHAINS
        && rec.ntx >= 1
        && (rec.rnf >> 8) & 7 == 1
        && rec.iq.len() >= 2 * NTONE * CHAINS
}

fn frame_of(rec: &CsiRecord) -> [Complex32; FRAME] {
    // Storage is chain-major, imaginary first (csiq::CsiRecord::chain).
    let mut out = [Complex32::new(0.0, 0.0); FRAME];
    for c in 0..CHAINS {
        for t in 0..TONES {
            let i = 2 * (c * NTONE + EDGE_DROP + t);
            out[c * TONES + t] = Complex32::new(rec.iq[i + 1] as f32, rec.iq[i] as f32);
        }
    }
    out
}

struct Open {
    block: u64,
    frames: u64,
    candidate: Option<[Complex32; FRAME]>,
    h: Vec<[Complex32; FRAME]>,
    h2: Vec<[Complex32; FRAME]>,
    rssi: [f64; 2],
}

impl Open {
    fn new(block: u64) -> Self {
        Open {
            block,
            frames: 0,
            candidate: None,
            h: Vec::new(),
            h2: Vec::new(),
            rssi: [0.0; 2],
        }
    }
}

struct Job {
    mac: [u8; 6],
    open: Open,
}

#[derive(Default)]
struct State {
    open: HashMap<[u8; 6], Open>,
    done: HashMap<[u8; 6], VecDeque<Point>>,
    /// Time of the most recent record on any transmitter, Unix ns: the clock
    /// that closes a block whose link went quiet.
    ///
    /// The most recent, not the largest. Nodes have no RTC and chrony steps
    /// them; after a backward step a running maximum would call every new
    /// block stale and close it on the next record, filling the six-hour
    /// history with one-frame gaps within seconds.
    latest_ns: u64,
}

/// Per-link scattered power, fed from the ingest thread.
///
/// The ingest side does a prefix test and, for one frame in ten, a 768-byte
/// copy. The reduction runs on its own thread when a block closes, so a slow
/// alignment can never hold up ingest.
pub struct Tracker {
    state: Arc<Mutex<State>>,
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
}

impl Default for Tracker {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracker {
    /// A tracker with its reduction thread.
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (tx, rx) = mpsc::channel::<Job>();
        let st = state.clone();
        let spawned = std::thread::Builder::new()
            .name("csiscope-sp".into())
            .spawn(move || {
                for job in rx {
                    let p = reduce(&job.open);
                    if let Ok(mut s) = st.lock() {
                        let q = s.done.entry(job.mac).or_default();
                        q.push_back(p);
                        while q.len() > HISTORY {
                            q.pop_front();
                        }
                    }
                }
            });
        Tracker {
            state,
            jobs: Mutex::new(spawned.ok().map(|_| tx)),
        }
    }

    /// Offer one record. Called by the ingest thread for every record.
    pub fn offer(&self, rec: &CsiRecord) {
        let Ok(mut s) = self.state.lock() else {
            return;
        };
        s.latest_ns = rec.unix_ts_ns;
        let now_block = s.latest_ns / 1_000_000_000 / BLOCK_S;
        let mut closed = Vec::new();
        // A link that went quiet still closes its block, one block later.
        s.open.retain(|mac, o| {
            if o.block + 1 < now_block {
                closed.push((*mac, std::mem::replace(o, Open::new(0))));
                false
            } else {
                true
            }
        });
        if is_link_record(rec) {
            let block = rec.unix_ts_ns / 1_000_000_000 / BLOCK_S;
            let o = s
                .open
                .entry(rec.src_mac)
                .or_insert_with(|| Open::new(block));
            if block != o.block {
                let old = std::mem::replace(o, Open::new(block));
                closed.push((rec.src_mac, old));
            }
            let i = o.frames;
            o.frames += 1;
            o.rssi[0] += rec.rssi.first().copied().unwrap_or(0) as f64;
            o.rssi[1] += rec.rssi.get(1).copied().unwrap_or(0) as f64;
            if i % STEP == 0 {
                o.candidate = Some(frame_of(rec));
            } else if i % STEP == 1 {
                if let Some(c) = o.candidate.take() {
                    o.h.push(c);
                    o.h2.push(frame_of(rec));
                }
            }
        }
        for (mac, open) in closed {
            if open.frames < MIN_FRAMES {
                let q = s.done.entry(mac).or_default();
                q.push_back(Point {
                    start_s: open.block * BLOCK_S,
                    frames: open.frames,
                    stats: Stats::default(),
                    rssi_a: f64::NAN,
                    rssi_b: f64::NAN,
                    sp: None,
                    compute_ms: 0.0,
                });
                while q.len() > HISTORY {
                    q.pop_front();
                }
            } else if let Ok(tx) = self.jobs.lock() {
                if let Some(tx) = tx.as_ref() {
                    let _ = tx.send(Job { mac, open });
                }
            }
        }
    }

    /// Every link's series, ordered by MAC.
    pub fn snapshot(&self) -> Vec<Series> {
        let Ok(s) = self.state.lock() else {
            return Vec::new();
        };
        let mut macs: Vec<[u8; 6]> = s.done.keys().chain(s.open.keys()).copied().collect();
        macs.sort_unstable();
        macs.dedup();
        macs.into_iter()
            .map(|mac| Series {
                mac,
                points: s.done.get(&mac).cloned().unwrap_or_default(),
                open_frames: s.open.get(&mac).map_or(0, |o| o.frames),
            })
            .collect()
    }
}

fn reduce(open: &Open) -> Point {
    let t0 = std::time::Instant::now();
    let widen = |f: &[Complex32; FRAME]| -> [C; FRAME] {
        let mut out = [C::new(0.0, 0.0); FRAME];
        for (o, x) in out.iter_mut().zip(f) {
            *o = C::new(x.re as f64, x.im as f64);
        }
        out
    };
    let measured = |f: &[Complex32; FRAME]| f.iter().any(|x| x.re != 0.0 || x.im != 0.0);
    let (mut h, mut h2) = (Vec::new(), Vec::new());
    for (a, b) in open.h.iter().zip(&open.h2) {
        if measured(a) && measured(b) {
            h.push(widen(a));
            h2.push(widen(b));
        }
    }
    let rssi_a = open.rssi[0] / open.frames as f64;
    let rssi_b = open.rssi[1] / open.frames as f64;
    let stats = if h.len() >= 2 {
        incoherent_share(&h, &h2, &subcarriers(), BLOCK_S as f64)
    } else {
        Stats::default()
    };
    Point {
        start_s: open.block * BLOCK_S,
        frames: open.frames,
        stats,
        rssi_a,
        rssi_b,
        sp: stats.share_10.map(|s| scattered_power(s, rssi_a, rssi_b)),
        compute_ms: t0.elapsed().as_secs_f64() * 1e3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> serde_json::Value {
        let text = include_str!("../tests/fixtures/scattered-parity.json");
        serde_json::from_str(text).unwrap()
    }

    fn frames(v: &serde_json::Value) -> Vec<[C; FRAME]> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|f| {
                let mut out = [C::new(0.0, 0.0); FRAME];
                for c in 0..CHAINS {
                    for t in 0..TONES {
                        let iq = &f[c][EDGE_DROP + t];
                        let im = iq[0].as_f64().unwrap();
                        let re = iq[1].as_f64().unwrap();
                        out[c * TONES + t] = C::new(re, im);
                    }
                }
                out
            })
            .collect()
    }

    /// The package computed these numbers on these integers; the port must
    /// agree. Regenerate with the study
    /// `notebooks/studies/2026-12-03-csiscope-scattered-parity/` (monad-knowledge).
    #[test]
    fn matches_the_package_statistic() {
        let fx = fixture();
        let (h, h2) = (frames(&fx["h"]), frames(&fx["h2"]));
        let got = incoherent_share(&h, &h2, &subcarriers(), 30.0);
        let want = &fx["expected"];
        assert_eq!(got.n, want["n"].as_f64().unwrap() as usize);
        let close = |name: &str, v: f64| {
            let w = want[name].as_f64().unwrap();
            let tol = 1e-4 * w.abs().max(1e-3);
            assert!((v - w).abs() <= tol, "{name}: port {v}, package {w}");
        };
        close("state_share", got.state_share);
        close("noise_share", got.noise_share.unwrap());
        close("swap_share", got.swap_share.unwrap());
        close("share_10", got.share_10.unwrap());
        close("share_30", got.share_30.unwrap());
        let r = &fx["rssi_dbm"];
        close(
            "scattered_power_10",
            scattered_power(
                got.share_10.unwrap(),
                r[0].as_f64().unwrap(),
                r[1].as_f64().unwrap(),
            ),
        );
    }

    #[test]
    fn the_tone_axis_skips_dc_and_the_low_edge() {
        let k = subcarriers();
        assert_eq!(k[0], -22.0);
        assert_eq!(k[21], -1.0);
        assert_eq!(k[22], 1.0);
        assert_eq!(k[TONES - 1], 26.0);
    }

    #[test]
    fn a_static_channel_has_almost_no_incoherent_share() {
        let k = subcarriers();
        let mut f = [C::new(0.0, 0.0); FRAME];
        for (i, x) in f.iter_mut().enumerate() {
            *x = C::from_polar(1000.0 + 37.0 * (i % 7) as f64, 0.3 * i as f64);
        }
        // A per-frame phase and slope, which the alignment must remove. The
        // slope spread (0.199) stays inside the alignment grid (±0.25) from
        // any frame: every medoid candidate ties here, so libm rounding picks
        // one, and a wider ramp drops the far frames on some platforms.
        let h: Vec<[C; FRAME]> = (0..200)
            .map(|j| {
                let mut g = f;
                for c in 0..CHAINS {
                    for t in 0..TONES {
                        g[c * TONES + t] *=
                            C::from_polar(1.0, 0.01 * j as f64 - 0.001 * j as f64 * k[t]);
                    }
                }
                g
            })
            .collect();
        let s = incoherent_share(&h, &h, &k, 30.0);
        assert_eq!(s.n, 200);
        assert!(s.share_10.unwrap() < 1e-4, "{:?}", s);
    }

    fn link_record(ts_ns: u64, mac_last: u8, seed: u64) -> CsiRecord {
        let mut iq = vec![0i16; 2 * NTONE * CHAINS];
        for (i, v) in iq.iter_mut().enumerate() {
            *v = (((i as u64 * 2_654_435_761 + seed * 40_503) % 2001) as i16) - 1000;
        }
        CsiRecord {
            ftm: 0,
            us: 0,
            unix_ts_ns: ts_ns,
            rnf: 1 << 8,
            phy: None,
            bw_antsel: None,
            mono_us: Some(1),
            vendor_hdr: None,
            radio: Default::default(),
            tones: None,
            node: Default::default(),
            sensing: None,
            seq: 0,
            nrx: 2,
            ntx: 1,
            ntone: 52,
            rssi: vec![-60, -62],
            src_mac: [0x02, 0x6d, 0x6f, 0x6e, 0x00, mac_last],
            channel: 48,
            width: csiq::Width::Ht20,
            iq,
        }
    }

    #[test]
    fn a_block_with_too_few_frames_is_a_gap_not_a_value() {
        let t = Tracker::new();
        let base = 1_000_000_020u64 / BLOCK_S * BLOCK_S * 1_000_000_000;
        for i in 0..100 {
            t.offer(&link_record(base + i * 10_000_000, 1, i));
        }
        // The next block opens: the first one closes with 100 frames.
        t.offer(&link_record(base + 31_000_000_000, 1, 0));
        let s = t.snapshot();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].points.len(), 1);
        assert_eq!(s[0].points[0].frames, 100);
        assert!(s[0].points[0].sp.is_none());
    }

    #[test]
    fn a_backward_clock_step_closes_one_block_not_every_record() {
        let t = Tracker::new();
        let base = 1_000_000_020u64 / BLOCK_S * BLOCK_S * 1_000_000_000;
        for i in 0..50 {
            t.offer(&link_record(base + i * 10_000_000, 1, i));
        }
        // chrony steps the clock back ten minutes.
        let back = base - 600_000_000_000;
        for i in 0..200 {
            t.offer(&link_record(back + i * 10_000_000, 1, i));
        }
        let s = t.snapshot();
        // The block before the step closes once; the new one stays open.
        assert_eq!(s[0].points.len(), 1, "{:?}", s[0].points.len());
        assert_eq!(s[0].open_frames, 200);
    }

    #[test]
    fn other_transmitters_are_not_links() {
        let t = Tracker::new();
        let mut rec = link_record(1, 1, 0);
        rec.src_mac = [0xaa, 0xbb, 0xcc, 0, 0, 1];
        t.offer(&rec);
        let mut rec = link_record(1, 1, 0);
        rec.ntone = 56;
        t.offer(&rec);
        assert!(t.snapshot().is_empty());
    }

    #[test]
    fn every_tenth_frame_is_paired_with_its_next_one() {
        let t = Tracker::new();
        let base = 1_000_000_020u64 / BLOCK_S * BLOCK_S * 1_000_000_000;
        for i in 0..25 {
            t.offer(&link_record(base + i * 1_000_000, 1, i));
        }
        let s = t.state.lock().unwrap();
        let o = s.open.values().next().unwrap();
        // Pairs (0,1), (10,11), (20,21): the same as numpy arange(0, 24, 10).
        assert_eq!(o.h.len(), 3);
        assert_eq!(o.frames, 25);
    }
}

//! Who the antennas hear, and how strongly, over the last hour.
//!
//! The windowed views describe one transmitter over about a second. This keeps
//! a longer and wider record: for every transmitter that produced a CSI
//! record, the received signal strength of each receive chain in 5-second
//! bins. It answers three questions the window cannot: did the link level
//! move over the last hour, do the two antennas agree, and who else is on the
//! channel at what level.
//!
//! Three limits, stated once:
//!
//! * Only frames that produced a CSI record are seen. A transmitter whose
//!   frames carry no channel estimate (DSSS/CCK traffic, most of a 2.4 GHz
//!   channel) is absent, which is not the same as silent. The frame census
//!   and `airtime.jsonl` of csid are the complete account.
//! * A bin value is the arithmetic mean of the dBm readings in the bin. It is
//!   a mean of logarithms, so it sits below the mean power when the level
//!   moves inside the bin. For a level display that is the conventional
//!   choice; it is not a power average.
//! * A chain that reports −127 dBm has no measurement (the firmware's "not
//!   available"). It is left out of the mean, and a bin with no reading on a
//!   chain is NaN there, which the console draws as a gap.
//!
//! Fed from ingest, like `scattered` and `node`: the history must not depend
//! on which records the display ring still holds.

use std::collections::VecDeque;
use std::sync::Mutex;

use csiq::CsiRecord;

/// Bin length, seconds.
pub const BIN_S: u64 = 5;
/// Bins kept per transmitter: one hour.
pub const HISTORY: usize = 720;
/// Transmitters tracked. Beyond this the one heard longest ago is dropped, so
/// a busy ambient channel cannot grow the table without bound.
pub const MAX_LINKS: usize = 32;
/// The firmware's "no measurement on this chain".
const NO_MEASUREMENT: i16 = -127;

/// One closed bin of one transmitter.
#[derive(Debug, Clone, Copy)]
pub struct Bin {
    /// Unix seconds of the bin start.
    pub start_s: u64,
    /// Mean dBm on receive chain 0 and 1; NaN without a reading.
    pub dbm: [f32; 2],
    /// Records in the bin.
    pub records: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Open {
    bin: u64,
    sum: [i64; 2],
    n: [u32; 2],
    records: u32,
}

impl Open {
    fn close(&self) -> Bin {
        let mean = |c: usize| {
            if self.n[c] > 0 {
                self.sum[c] as f32 / self.n[c] as f32
            } else {
                f32::NAN
            }
        };
        Bin {
            start_s: self.bin * BIN_S,
            dbm: [mean(0), mean(1)],
            records: self.records,
        }
    }
}

/// One transmitter's history.
#[derive(Debug, Clone)]
pub struct Link {
    pub mac: [u8; 6],
    pub bins: VecDeque<Bin>,
    /// Records since the console started.
    pub records: u64,
    /// Record wallclock of the newest record, Unix ns.
    pub last_ns: u64,
    open: Open,
}

/// Fed by the ingest thread, read by the analysis.
#[derive(Default)]
pub struct Surround(Mutex<Vec<Link>>);

impl Surround {
    pub fn offer(&self, rec: &CsiRecord) {
        let Ok(mut links) = self.0.lock() else {
            return;
        };
        let bin = rec.unix_ts_ns / 1_000_000_000 / BIN_S;
        let at = match links.iter().position(|l| l.mac == rec.src_mac) {
            Some(i) => i,
            None => {
                if links.len() >= MAX_LINKS {
                    if let Some(oldest) = (0..links.len()).min_by_key(|&i| links[i].last_ns) {
                        links.swap_remove(oldest);
                    }
                }
                links.push(Link {
                    mac: rec.src_mac,
                    bins: VecDeque::new(),
                    records: 0,
                    last_ns: 0,
                    open: Open {
                        bin,
                        ..Default::default()
                    },
                });
                links.len() - 1
            }
        };
        let l = &mut links[at];
        // Any change of bin closes the open one, a backward clock step
        // included: the step then costs one short bin and nothing else.
        if bin != l.open.bin {
            if l.open.records > 0 {
                l.bins.push_back(l.open.close());
                while l.bins.len() > HISTORY {
                    l.bins.pop_front();
                }
            }
            l.open = Open {
                bin,
                ..Default::default()
            };
        }
        for (c, v) in rec.rssi.iter().take(2).enumerate() {
            if *v != NO_MEASUREMENT {
                l.open.sum[c] += *v as i64;
                l.open.n[c] += 1;
            }
        }
        l.open.records += 1;
        l.records += 1;
        l.last_ns = rec.unix_ts_ns;
    }

    pub fn snapshot(&self) -> Vec<Link> {
        self.0.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(mac: u8, at_s: f64, rssi: [i16; 2]) -> CsiRecord {
        CsiRecord {
            ftm: 0,
            us: 0,
            unix_ts_ns: (at_s * 1e9) as u64,
            rnf: 0,
            phy: None,
            bw_antsel: None,
            mono_us: None,
            vendor_hdr: None,
            radio: Default::default(),
            tones: None,
            sensing: None,
            node: Default::default(),
            seq: 0,
            nrx: 2,
            ntx: 1,
            ntone: 52,
            rssi: rssi.to_vec(),
            src_mac: [mac; 6],
            channel: 36,
            width: csiq::Width::Ht20,
            iq: vec![0; 208],
        }
    }

    #[test]
    fn a_bin_is_the_mean_of_its_readings_per_chain() {
        let s = Surround::default();
        s.offer(&record(1, 100.0, [-60, -70]));
        s.offer(&record(1, 101.0, [-62, -74]));
        // The next bin closes the first.
        s.offer(&record(1, 105.5, [-50, -50]));
        let links = s.snapshot();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].bins.len(), 1);
        let b = links[0].bins[0];
        assert_eq!(b.start_s, 100);
        assert_eq!(b.records, 2);
        assert_eq!(b.dbm, [-61.0, -72.0]);
        assert_eq!(links[0].records, 3);
    }

    #[test]
    fn a_chain_without_a_measurement_is_a_gap_not_minus_127() {
        let s = Surround::default();
        s.offer(&record(1, 100.0, [-60, -127]));
        s.offer(&record(1, 106.0, [-60, -60]));
        let b = s.snapshot()[0].bins[0];
        assert_eq!(b.dbm[0], -60.0);
        assert!(b.dbm[1].is_nan());
    }

    #[test]
    fn transmitters_are_kept_apart_and_the_table_is_bounded() {
        let s = Surround::default();
        for mac in 0..(MAX_LINKS as u8 + 4) {
            s.offer(&record(mac, 100.0 + mac as f64, [-60, -60]));
        }
        let links = s.snapshot();
        assert_eq!(links.len(), MAX_LINKS);
        // The ones heard longest ago went first.
        assert!(links.iter().all(|l| l.mac[0] >= 4));
    }

    #[test]
    fn the_history_is_bounded_and_a_backward_step_costs_one_bin() {
        let s = Surround::default();
        for i in 0..(HISTORY as u64 + 10) {
            s.offer(&record(1, (i * BIN_S) as f64, [-60, -60]));
        }
        assert_eq!(s.snapshot()[0].bins.len(), HISTORY);

        let s = Surround::default();
        s.offer(&record(1, 1000.0, [-60, -60]));
        s.offer(&record(1, 500.0, [-60, -60]));
        s.offer(&record(1, 506.0, [-60, -60]));
        assert_eq!(s.snapshot()[0].bins.len(), 2);
    }
}

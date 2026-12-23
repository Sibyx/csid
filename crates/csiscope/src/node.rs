//! The node's own state, from the sparse `NodeState` ticks in the live stream.
//!
//! csid's sampler attaches one tick to the first record after it fires, so most
//! records carry nothing. A reader must treat the ticks as a sparse series and
//! never as a per-record column (`csiq::NodeState`). This keeps the newest value
//! of each field with its own time, and a short history of the two
//! temperatures.
//!
//! Why the console shows it: temperature orders phase drift, a throttled SoC is
//! a different instrument, and a spool at its floor is how a 16-hour arm loses
//! its last three hours (the `NodeState` documentation). The radio's
//! temperature (`nic_temp_c`) and the SoC's (`temp_mc`) are not
//! interchangeable: only the radio generates the CSI.

use std::collections::VecDeque;
use std::sync::Mutex;

use csiq::CsiRecord;
use serde::Serialize;

/// Ticks kept for the temperature history.
pub const HISTORY: usize = 720;

/// One field's newest value and when it arrived (record wallclock, Unix ns).
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Stamped<T> {
    pub value: Option<T>,
    pub at_ns: u64,
}

impl<T: Copy> Stamped<T> {
    fn set(&mut self, v: Option<T>, at_ns: u64) {
        if v.is_some() {
            self.value = v;
            self.at_ns = at_ns;
        }
    }
}

/// One tick of the temperature history.
#[derive(Debug, Clone, Copy)]
pub struct Tick {
    pub at_ns: u64,
    pub soc_c: Option<f32>,
    pub nic_c: Option<f32>,
    pub load: Option<f32>,
}

/// The newest node state and the temperature history.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub soc_temp_mc: Stamped<i32>,
    pub nic_temp_c: Stamped<i32>,
    pub throttle_flags: Stamped<u32>,
    pub spool_free_bytes: Stamped<u64>,
    pub load_m: Stamped<u32>,
    pub ticks: u64,
    pub history: VecDeque<Tick>,
}

/// Fed by the ingest thread, read by the analysis.
#[derive(Default)]
pub struct NodeTrack(Mutex<Snapshot>);

impl NodeTrack {
    /// Offer one record; a record without a tick costs one branch.
    pub fn offer(&self, rec: &CsiRecord) {
        let n = &rec.node;
        if n.is_empty() {
            return;
        }
        let Ok(mut s) = self.0.lock() else {
            return;
        };
        let at = rec.unix_ts_ns;
        s.soc_temp_mc.set(n.temp_mc, at);
        s.nic_temp_c.set(n.nic_temp_c, at);
        s.throttle_flags.set(n.throttle_flags, at);
        s.spool_free_bytes.set(n.spool_free_bytes, at);
        s.load_m.set(n.load_m, at);
        s.ticks += 1;
        s.history.push_back(Tick {
            at_ns: at,
            soc_c: n.temp_mc.map(|v| v as f32 / 1000.0),
            nic_c: n.nic_temp_c.map(|v| v as f32),
            load: n.load_m.map(|v| v as f32 / 1000.0),
        });
        while s.history.len() > HISTORY {
            s.history.pop_front();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.0.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> CsiRecord {
        CsiRecord {
            ftm: 0,
            us: 0,
            unix_ts_ns: 0,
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
            nrx: 1,
            ntx: 1,
            ntone: 52,
            rssi: vec![-40],
            src_mac: [0; 6],
            channel: 36,
            width: csiq::Width::Ht20,
            iq: vec![0; 104],
        }
    }

    #[test]
    fn a_partial_tick_keeps_the_other_fields() {
        let t = NodeTrack::default();
        let mut rec = record();
        rec.unix_ts_ns = 10;
        rec.node.temp_mc = Some(51_000);
        rec.node.nic_temp_c = Some(44);
        t.offer(&rec);
        let mut rec = record();
        rec.unix_ts_ns = 20;
        rec.node.spool_free_bytes = Some(5);
        t.offer(&rec);
        let s = t.snapshot();
        assert_eq!(s.nic_temp_c.value, Some(44));
        assert_eq!(s.nic_temp_c.at_ns, 10);
        assert_eq!(s.spool_free_bytes.value, Some(5));
        assert_eq!(s.ticks, 2);
        assert_eq!(s.history.len(), 2);
    }

    #[test]
    fn records_without_a_tick_are_ignored() {
        let t = NodeTrack::default();
        t.offer(&record());
        assert_eq!(t.snapshot().ticks, 0);
    }
}

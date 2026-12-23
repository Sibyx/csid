//! Reader for CSI files from MediaTek mt7915-family radios.
//!
//! Two layouts are read:
//!
//! - `msense-csi`: the `MTKCSI01` file of the MONAD-SENSE capture tool
//!   (`firmware/agent/src/mtkcsi.h` in the monad-sense repository).
//! - `router-csi-toolkit`: the file of the ossiemarks `mt76-csi-daemon` receiver,
//!   which the public GL-MT6000 capture (Zenodo 10.5281/zenodo.23434789) uses.
//!
//! The radio reports one message per receive chain and transmit stream, so this
//! module groups the messages of one packet into one [`CsiRecord`]. A packet with
//! a missing chain is counted and left out. It is never filled with zeros.
//!
//! What differs from an Intel record:
//!
//! - There is no `FTM`. The radio clock is `us`, a 32-bit microsecond counter.
//! - Tones arrive in FFT order. They are stored in frequency order here, and
//!   [`ToneGrid`] names each one.
//! - `vendor_hdr` holds one 56-byte `MTKCSI01` chain header per chain, in the
//!   order of the matrix. Fields without a type code (SNR, receive mode, packet
//!   number) stay readable there.

use std::io::{self, Read};

use crate::error::{CsiqError, Result};
use crate::record::{Bandwidth, BwAntsel, CsiRecord, NodeState, Radio, ToneGrid, Width};

/// Bytes of one `MTKCSI01` chain header.
pub const CHAIN_HEADER_LEN: usize = 56;
const MAGIC: &[u8; 8] = b"MTKCSI01";
const SESSION_LEN: usize = 124;
const MAX_TONES: usize = 512;
const MAX_CHAINS: usize = 64;
/// `chain_info` bit of the last chain of a packet.
const LAST_CHAIN: u32 = 1 << 15;
const HAS_SEQ: u8 = 1 << 3;
const HAS_HOST_NS: u8 = 1 << 4;
const TONE_SPACING_HZ: u32 = 312_500;

/// Byte offsets in a chain header.
mod off {
    pub const SEQ: usize = 0;
    pub const HOST_NS: usize = 8;
    pub const TS: usize = 16;
    pub const CHAIN_INFO: usize = 24;
    pub const TX: usize = 32;
    pub const RX: usize = 34;
    pub const NTONE: usize = 36;
    pub const TA: usize = 38;
    pub const RSSI: usize = 44;
    pub const SNR: usize = 45;
    pub const DATA_BW: usize = 47;
    pub const PRI_CH: usize = 48;
    pub const RX_MODE: usize = 49;
    pub const PRESENT: usize = 51;
}

/// The program that wrote a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    MsenseCsi,
    RouterCsiToolkit,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::MsenseCsi => "msense-csi",
            Tool::RouterCsiToolkit => "router-csi-toolkit",
        }
    }

    pub fn from_name(name: &str) -> Option<Tool> {
        [Tool::MsenseCsi, Tool::RouterCsiToolkit]
            .into_iter()
            .find(|t| t.name() == name)
    }

    /// The clock behind `unix_ts_ns` of an imported record.
    pub fn host_clock(self) -> &'static str {
        match self {
            Tool::MsenseCsi => {
                "CLOCK_MONOTONIC in the driver receive path, mapped to CLOCK_REALTIME \
                 with the last clock pair of the file"
            }
            Tool::RouterCsiToolkit => "time of day at the UDP receiver, not at the router",
        }
    }
}

/// What the capture tool said about the radio.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub freq_mhz: u32,
    pub center1_mhz: u32,
    pub ifname: String,
    pub kernel: String,
}

/// What the import kept and what it left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Chain messages in the file.
    pub chains: u64,
    /// Packets with every chain.
    pub packets: u64,
    /// Packets left out because a chain is missing or does not fit the others.
    pub incomplete: u64,
    /// Chain messages that the driver counted and the file does not hold.
    pub missing: u64,
}

struct Chain {
    hdr: [u8; CHAIN_HEADER_LEN],
    unix_ts_ns: u64,
    /// `I[ntone]` then `Q[ntone]`, in FFT order.
    iq: Vec<i16>,
}

impl Chain {
    fn u16(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.hdr[at], self.hdr[at + 1]])
    }
    fn u32(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.hdr[at..at + 4].try_into().unwrap())
    }
    fn u64(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.hdr[at..at + 8].try_into().unwrap())
    }
    fn seq(&self) -> Option<u64> {
        (self.hdr[off::PRESENT] & HAS_SEQ != 0).then(|| self.u64(off::SEQ))
    }
    fn is_last(&self) -> bool {
        self.u32(off::CHAIN_INFO) & LAST_CHAIN != 0
    }
    /// The packet that this chain belongs to.
    fn key(&self) -> (u32, &[u8]) {
        (self.u32(off::TS), &self.hdr[off::TA..off::TA + 6])
    }
}

/// Streaming reader over a MediaTek capture file.
pub struct ChainReader<R: Read> {
    inner: R,
    tool: Tool,
    width: Option<Width>,
    session: Session,
    real_minus_mono: i64,
    last_seq: Option<u64>,
    open: Vec<Chain>,
    /// The open packet lost a chain, so it ends without a record.
    broken: bool,
    counts: Counts,
}

impl<R: Read> ChainReader<R> {
    /// `width` overrides the channel width of the file. A `router-csi-toolkit`
    /// file does not name one.
    pub fn new(inner: R, tool: Tool, width: Option<Width>) -> Result<Self> {
        let mut r = ChainReader {
            inner,
            tool,
            width,
            session: Session::default(),
            real_minus_mono: 0,
            last_seq: None,
            open: Vec::new(),
            broken: false,
            counts: Counts::default(),
        };
        if tool == Tool::MsenseCsi {
            let mut magic = [0u8; 8];
            r.inner.read_exact(&mut magic)?;
            if &magic != MAGIC {
                return Err(CsiqError::Malformed("not an MTKCSI01 file"));
            }
            match r.next_block()? {
                Some((1, body)) if body.len() >= SESSION_LEN => r.read_session(&body),
                _ => return Err(CsiqError::Malformed("no session record in the file")),
            }
        }
        Ok(r)
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The channel width, from the caller or from the file.
    pub fn width(&self) -> Option<Width> {
        self.width
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// The next complete packet, or `Ok(None)` at the end of the file.
    ///
    /// A capture that was stopped can end inside a record. That tail is an error,
    /// after every packet before it was returned.
    pub fn next_record(&mut self) -> Result<Option<CsiRecord>> {
        loop {
            let Some(chain) = self.next_chain()? else {
                self.drop_open();
                return Ok(None);
            };
            self.counts.chains += 1;

            let gap = match (chain.seq(), self.last_seq) {
                (Some(now), Some(before)) => now.wrapping_sub(before).saturating_sub(1),
                _ => 0,
            };
            self.last_seq = chain.seq();
            self.counts.missing += gap;

            let same = self.open.first().is_some_and(|c| c.key() == chain.key());
            if !same {
                self.drop_open();
            }
            // The lost chains can belong to the packet before, or to this one.
            self.broken |= gap > 0;

            let last = chain.is_last();
            self.open.push(chain);
            if last || self.open.len() == MAX_CHAINS {
                let chains = std::mem::take(&mut self.open);
                let broken = std::mem::take(&mut self.broken);
                match (!broken && last).then(|| self.assemble(chains)).flatten() {
                    Some(rec) => {
                        self.counts.packets += 1;
                        return Ok(Some(rec));
                    }
                    None => self.counts.incomplete += 1,
                }
            }
        }
    }

    fn drop_open(&mut self) {
        if !self.open.is_empty() {
            self.counts.incomplete += 1;
            self.open.clear();
        }
        self.broken = false;
    }

    /// `None` when the chains do not form a full `rx` x `tx` grid.
    fn assemble(&self, mut chains: Vec<Chain>) -> Option<CsiRecord> {
        chains.sort_by_key(|c| (c.u16(off::RX), c.u16(off::TX)));
        let distinct = |at: usize| {
            let mut v: Vec<u16> = chains.iter().map(|c| c.u16(at)).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let (rx, tx) = (distinct(off::RX), distinct(off::TX));
        let first = chains.first()?;
        let n = usize::from(first.u16(off::NTONE));
        let on_grid = chains.iter().enumerate().all(|(i, c)| {
            c.u16(off::RX) == rx[(i / tx.len()).min(rx.len() - 1)]
                && c.u16(off::TX) == tx[i % tx.len()]
                && usize::from(c.u16(off::NTONE)) == n
        });
        if chains.len() != rx.len() * tx.len() || !on_grid {
            return None;
        }

        let he = (8..=11).contains(&first.hdr[off::RX_MODE]);
        let order = tone_order(n, he);
        let mut iq = Vec::with_capacity(2 * order.len() * chains.len());
        for c in &chains {
            for &(at, _) in &order {
                iq.push(c.iq[n + at]); // imaginary first, as CSIQ stores it
                iq.push(c.iq[at]);
            }
        }
        Some(CsiRecord {
            radio: Radio::MediaTek,
            tones: Some(ToneGrid {
                spacing_hz: TONE_SPACING_HZ,
                index: order.iter().map(|&(_, index)| index).collect(),
            }),
            ftm: 0,
            us: first.u32(off::TS),
            unix_ts_ns: first.unix_ts_ns,
            rnf: 0,
            phy: None,
            bw_antsel: Some(BwAntsel {
                bandwidth: Bandwidth::from_code(first.hdr[off::DATA_BW]),
                antenna_sel: 0,
            }),
            mono_us: None,
            vendor_hdr: Some(chains.iter().flat_map(|c| c.hdr).collect()),
            node: NodeState::default(),
            sensing: None,
            seq: 0,
            nrx: rx.len() as u8,
            ntx: tx.len() as u8,
            ntone: order.len() as u16,
            rssi: chains
                .iter()
                .step_by(tx.len())
                .map(|c| i16::from(c.hdr[off::RSSI] as i8))
                .collect(),
            src_mac: first.hdr[off::TA..off::TA + 6].try_into().unwrap(),
            channel: channel_number(self.session.freq_mhz),
            width: self.width.unwrap_or(match n {
                64 => Width::Ht20,
                256 => Width::W80,
                512 => Width::W160,
                // 128 tones are 40 MHz, and the file does not say which side.
                _ => Width::Unknown(u16::MAX),
            }),
            iq,
        })
    }

    fn next_chain(&mut self) -> Result<Option<Chain>> {
        if self.tool == Tool::RouterCsiToolkit {
            return self.next_toolkit_chain();
        }
        while let Some((kind, body)) = self.next_block()? {
            match kind {
                2 if body.len() >= 16 => self.set_clock(&body[..16]),
                3 => return self.parse_chain(&body).map(Some),
                _ => {}
            }
        }
        Ok(None)
    }

    fn parse_chain(&self, body: &[u8]) -> Result<Chain> {
        let (hdr, iq) = body
            .split_first_chunk::<CHAIN_HEADER_LEN>()
            .ok_or(CsiqError::Malformed("short chain record"))?;
        let mut chain = Chain {
            hdr: *hdr,
            unix_ts_ns: 0,
            iq: i16s(iq),
        };
        let n = usize::from(chain.u16(off::NTONE));
        if n == 0 || n > MAX_TONES || iq.len() != 4 * n {
            return Err(CsiqError::Malformed("chain size does not match its tones"));
        }
        if hdr[off::PRESENT] & HAS_HOST_NS != 0 {
            chain.unix_ts_ns = chain
                .u64(off::HOST_NS)
                .wrapping_add_signed(self.real_minus_mono);
        }
        Ok(chain)
    }

    /// One `[u16 type][u16 reserved][u32 length][body]` block.
    fn next_block(&mut self) -> Result<Option<(u16, Vec<u8>)>> {
        let mut h = [0u8; 8];
        if !read_or_eof(&mut self.inner, &mut h)? {
            return Ok(None);
        }
        let len = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
        if len > 1 << 16 {
            return Err(CsiqError::Malformed("implausible record length"));
        }
        let mut body = vec![0u8; len];
        self.inner.read_exact(&mut body)?;
        Ok(Some((u16::from_le_bytes([h[0], h[1]]), body)))
    }

    fn read_session(&mut self, b: &[u8]) {
        let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let text = |s: &[u8]| {
            let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
            String::from_utf8_lossy(&s[..end]).into_owned()
        };
        self.set_clock(&b[..16]);
        self.session = Session {
            freq_mhz: u32_at(16),
            center1_mhz: u32_at(20),
            ifname: text(&b[28..44]),
            kernel: text(&b[60..124]),
        };
        // The codes are `enum nl80211_chan_width`.
        let width = match u32_at(24) {
            0 => Width::Noht,
            1 => Width::Ht20,
            2 if self.session.center1_mhz > self.session.freq_mhz => Width::Ht40Plus,
            2 => Width::Ht40Minus,
            3 => Width::W80,
            5 => Width::W160,
            _ => return,
        };
        self.width.get_or_insert(width);
    }

    fn set_clock(&mut self, pair: &[u8]) {
        let mono = u64::from_le_bytes(pair[..8].try_into().unwrap());
        let real = u64::from_le_bytes(pair[8..16].try_into().unwrap());
        self.real_minus_mono = real.wrapping_sub(mono) as i64;
    }

    /// `[f64 seconds][u16 length][24-byte header][I, Q interleaved]`, rewritten
    /// into an `MTKCSI01` chain header with an empty `present` field.
    fn next_toolkit_chain(&mut self) -> Result<Option<Chain>> {
        let mut h = [0u8; 10];
        if !read_or_eof(&mut self.inner, &mut h)? {
            return Ok(None);
        }
        let seconds = f64::from_le_bytes(h[..8].try_into().unwrap());
        let mut p = vec![0u8; usize::from(u16::from_le_bytes([h[8], h[9]]))];
        self.inner.read_exact(&mut p)?;
        if p.len() < 24 {
            return Err(CsiqError::Malformed("short chain record"));
        }
        let n = usize::from(u16::from_le_bytes([p[16], p[17]]));
        if n == 0 || n > MAX_TONES || p.len() != 24 + 4 * n {
            return Err(CsiqError::Malformed("chain size does not match its tones"));
        }
        let mut hdr = [0u8; CHAIN_HEADER_LEN];
        for (to, from) in [
            (off::TS, 0..4),
            (off::TA, 4..10),
            (off::RSSI, 10..11),
            (off::SNR, 11..12),
            (off::DATA_BW, 12..13),
            (off::PRI_CH, 13..14),
            (off::RX_MODE, 14..15),
            (off::NTONE, 16..18),
            (off::TX, 18..20),
            (off::RX, 20..22),
            (off::CHAIN_INFO, 22..24),
        ] {
            hdr[to..to + from.len()].copy_from_slice(&p[from]);
        }
        let pairs = i16s(&p[24..]);
        let i = pairs.iter().step_by(2);
        let q = pairs.iter().skip(1).step_by(2);
        Ok(Some(Chain {
            hdr,
            unix_ts_ns: (seconds * 1e9) as u64,
            iq: i.chain(q).copied().collect(),
        }))
    }
}

/// `(place in the FFT array, subcarrier index)` of each kept tone, lowest
/// frequency first.
///
/// A HE 80 MHz array holds no signal at index 0 and at the outer five places.
/// That set comes from the driver's own null table, and the public GL-MT6000
/// capture agrees with it. Other arrays are kept whole, because their null
/// tones were not checked against a capture.
fn tone_order(n: usize, he: bool) -> Vec<(usize, i16)> {
    let half = n / 2;
    (half..n)
        .chain(0..half)
        .filter(|at| !(he && n == 256 && (*at == 0 || (126..=130).contains(at))))
        .map(|at| {
            (
                at,
                if at < half {
                    at as i16
                } else {
                    at as i16 - n as i16
                },
            )
        })
        .collect()
}

/// 0 when the frequency is unknown.
fn channel_number(freq_mhz: u32) -> u32 {
    match freq_mhz {
        2484 => 14,
        2412..=2472 => (freq_mhz - 2407) / 5,
        5000..=5895 => (freq_mhz - 5000) / 5,
        5955..=7115 => (freq_mhz - 5950) / 5,
        _ => 0,
    }
}

fn i16s(b: &[u8]) -> Vec<i16> {
    b.chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// `false` at a clean end of file. An end inside `buf` is an error.
fn read_or_eof(r: &mut impl Read, buf: &mut [u8]) -> Result<bool> {
    loop {
        match r.read(&mut buf[..1]) {
            Ok(0) => return Ok(false),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    r.read_exact(&mut buf[1..])?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONO: u64 = 5_000_000_000;
    const REAL: u64 = 1_797_976_800_000_000_000;
    const TA: [u8; 6] = [0x02, 0x4d, 0x4e, 0, 0, 7];

    fn block(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut b = kind.to_le_bytes().to_vec();
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&(body.len() as u32).to_le_bytes());
        b.extend_from_slice(body);
        b
    }

    fn start() -> Vec<u8> {
        let mut s = [0u8; SESSION_LEN];
        s[0..8].copy_from_slice(&MONO.to_le_bytes());
        s[8..16].copy_from_slice(&REAL.to_le_bytes());
        s[16..20].copy_from_slice(&5180u32.to_le_bytes());
        s[20..24].copy_from_slice(&5210u32.to_le_bytes());
        s[24..28].copy_from_slice(&3u32.to_le_bytes());
        s[28..36].copy_from_slice(b"phy1-ap0");
        [&MAGIC[..], &block(1, &s)].concat()
    }

    /// A 256-tone HE chain. I is the place in the FFT array, Q is `1000 + rx`.
    fn chain(seq: u64, ts: u32, tx: u16, rx: u16, last: bool) -> Vec<u8> {
        let mut h = [0u8; CHAIN_HEADER_LEN];
        h[off::SEQ..off::SEQ + 8].copy_from_slice(&seq.to_le_bytes());
        h[off::HOST_NS..off::HOST_NS + 8].copy_from_slice(&(MONO + 77).to_le_bytes());
        h[off::TS..off::TS + 4].copy_from_slice(&ts.to_le_bytes());
        h[off::CHAIN_INFO..off::CHAIN_INFO + 4]
            .copy_from_slice(&if last { LAST_CHAIN } else { 0 }.to_le_bytes());
        h[off::TX..off::TX + 2].copy_from_slice(&tx.to_le_bytes());
        h[off::RX..off::RX + 2].copy_from_slice(&rx.to_le_bytes());
        h[off::NTONE..off::NTONE + 2].copy_from_slice(&256u16.to_le_bytes());
        h[off::TA..off::TA + 6].copy_from_slice(&TA);
        h[off::RSSI] = (-40 - rx as i8) as u8;
        h[off::DATA_BW] = 2;
        h[off::RX_MODE] = 8;
        h[off::PRESENT] = HAS_SEQ | HAS_HOST_NS;
        let i = (0..256i16).flat_map(i16::to_le_bytes);
        let q = (0..256).flat_map(|_| (1000 + rx as i16).to_le_bytes());
        block(3, &h.into_iter().chain(i).chain(q).collect::<Vec<u8>>())
    }

    /// Two streams on two chains, in the order (tx, rx).
    fn packet(seq: u64, ts: u32) -> Vec<Vec<u8>> {
        [(0, 0), (0, 1), (1, 0), (1, 1)]
            .into_iter()
            .enumerate()
            .map(|(i, (tx, rx))| chain(seq + i as u64, ts, tx, rx, i == 3))
            .collect()
    }

    fn read(file: &[u8]) -> (Vec<CsiRecord>, Counts) {
        let mut r = ChainReader::new(file, Tool::MsenseCsi, None).unwrap();
        let mut out = Vec::new();
        while let Some(rec) = r.next_record().unwrap() {
            out.push(rec);
        }
        (out, r.counts())
    }

    #[test]
    fn the_chains_of_a_packet_become_one_record() {
        let (recs, counts) = read(&[start(), packet(0, 900).concat()].concat());
        let r = &recs[0];
        assert_eq!((recs.len(), counts.packets, counts.incomplete), (1, 1, 0));
        assert_eq!((r.nrx, r.ntx, r.ntone), (2, 2, 250));
        assert_eq!(r.rssi, [-40, -41]);
        assert_eq!((r.us, r.unix_ts_ns), (900, REAL + 77));
        assert_eq!((r.channel, r.width), (36, Width::W80));
        assert_eq!(r.src_mac, TA);
        assert_eq!(r.radio, Radio::MediaTek);
        assert_eq!(r.vendor_hdr.as_ref().unwrap().len(), 4 * CHAIN_HEADER_LEN);
        assert!(!r.is_own_transmission(), "MONO_US says nothing here");
        // Chains go (rx0,tx0) (rx0,tx1) (rx1,tx0) (rx1,tx1), imaginary part first.
        assert_eq!(r.chain(1).unwrap()[0], (131.0, 1000.0));
        assert_eq!(r.chain(2).unwrap()[0], (131.0, 1001.0));
    }

    #[test]
    fn tones_are_in_frequency_order_without_the_null_tones() {
        let (recs, _) = read(&[start(), packet(0, 900).concat()].concat());
        let grid = recs[0].tones.as_ref().unwrap();
        assert_eq!(grid.spacing_hz, 312_500);
        assert_eq!((grid.index[0], grid.index[249]), (-125, 125));
        assert!(grid.index.windows(2).all(|w| w[0] < w[1]));
        assert!(!grid.index.contains(&0));
        // I holds the FFT place, so it proves that value and index moved together.
        for (t, (re, _)) in recs[0].chain(0).unwrap().into_iter().enumerate() {
            assert_eq!(re as i16, (grid.index[t] + 256) % 256);
        }
        // An array whose null tones were not checked is kept whole.
        assert_eq!(tone_order(256, false).len(), 256);
        assert_eq!(tone_order(64, true).len(), 64);
    }

    #[test]
    fn a_packet_with_a_missing_chain_is_counted_and_left_out() {
        for lost in 0..4 {
            let mut p = [packet(0, 900), packet(4, 950), packet(8, 990)];
            p[1].remove(lost);
            let (recs, counts) = read(&[start(), p.concat().concat()].concat());
            let kept: Vec<u32> = recs.iter().map(|r| r.us).collect();
            assert!(
                !kept.contains(&950),
                "chain {lost} lost, but the packet was kept"
            );
            assert_eq!(counts.missing, 1);
            assert_eq!(counts.chains, 11);
            assert_eq!(counts.packets + counts.incomplete, 3);
        }
    }

    #[test]
    fn a_record_survives_the_container() {
        let (recs, _) = read(&[start(), packet(0, 900).concat()].concat());
        let payload = crate::tlv::encode_payload(&recs[0]);
        assert_eq!(crate::tlv::decode_payload(&payload).unwrap(), recs[0]);
        assert_ne!(payload[0], crate::tlv::T_FTM);
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let file = [start(), packet(0, 900).concat()].concat();
        assert!(ChainReader::new(&b"CSIQ0000"[..], Tool::MsenseCsi, None).is_err());
        let mut cut = ChainReader::new(&file[..file.len() - 9], Tool::MsenseCsi, None).unwrap();
        assert!(cut.next_record().is_err());
    }

    #[test]
    fn a_toolkit_file_reads_into_the_same_record() {
        let mut p = vec![0u8; 24];
        p[0..4].copy_from_slice(&900u32.to_le_bytes());
        p[4..10].copy_from_slice(&TA);
        p[10] = -40i8 as u8;
        p[12] = 2;
        p[14] = 8;
        p[16..18].copy_from_slice(&256u16.to_le_bytes());
        p[22..24].copy_from_slice(&0x8000u16.to_le_bytes());
        for i in 0..256i16 {
            p.extend_from_slice(&i.to_le_bytes());
            p.extend_from_slice(&(-i).to_le_bytes());
        }
        let mut file = 1_797_976_800.5f64.to_le_bytes().to_vec();
        file.extend_from_slice(&(p.len() as u16).to_le_bytes());
        file.extend_from_slice(&p);
        let mut r = ChainReader::new(&file[..], Tool::RouterCsiToolkit, None).unwrap();
        let rec = r.next_record().unwrap().unwrap();
        assert_eq!((rec.nrx, rec.ntx, rec.ntone), (1, 1, 250));
        assert_eq!(rec.unix_ts_ns, REAL + 500_000_000);
        assert_eq!((rec.us, rec.channel), (900, 0));
        assert_eq!(rec.chain(0).unwrap()[249], (125.0, -125.0));
        assert!(r.next_record().unwrap().is_none());
    }
}

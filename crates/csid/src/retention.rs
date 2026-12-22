//! Retention: of the frames a transmitter numbered, how many became a CSI record?
//!
//! The transmitter runs `inject.seq_in_mac = true`, so every CSI record names
//! the frame it came from. This walk is offline and reads only the capture.
//!
//! The number covers the whole path at once: the air, the radio, the firmware's
//! CSI report, the driver, the socket, the queue and the disk. Subtract
//! `summary.loss` for the part this node can explain. The rest was lost before
//! the kernel handed the record over.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::inject::{mac_seq, MAC_SEQ_MODULUS};

/// Gaps are binned by length in frames: 1, 2-9, 10-99, 100 and more. Single
/// losses point at the air, long runs at a stall.
pub const GAP_BINS: [&str; 4] = ["1", "2-9", "10-99", "100+"];

/// What the firmware writes when it does not name the transmitter (0xdeadbeef).
pub const FILL_MAC: [u8; 6] = [0xef, 0xbe, 0xad, 0xde, 0xad, 0xde];

/// The result of one walk.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Retention {
    /// Records from the numbered transmitter.
    pub records: u64,
    /// Records from anyone else. Not an error: the channel is shared.
    pub other_records: u64,
    /// Records whose address is the firmware's fill ([`FILL_MAC`]).
    ///
    /// The AX210 writes it for ambient broadcast frames. No numbered frame was
    /// ever seen to get it, but if one did, it would be counted as lost although
    /// its CSI arrived. So a `lost` close to this number is not evidence of loss.
    pub fill_records: u64,
    /// Distinct frames that produced a record.
    pub unique: u64,
    /// Records that repeat a frame already seen.
    pub duplicates: u64,
    /// Frames expected: `--sent` when given, otherwise first to last received.
    pub expected: u64,
    pub lost: u64,
    pub retained: f64,
    /// Longest run of consecutive lost frames between two received ones.
    pub longest_gap: u64,
    /// Number of gaps in each of [`GAP_BINS`].
    pub gaps: [u64; 4],
    /// True when `expected` came from the transmitter's own count.
    pub expected_from_sender: bool,
}

/// Unwrap 24-bit sequence numbers onto one line.
///
/// Records can arrive slightly out of order, so each number is placed at the
/// position nearest to the highest seen so far. That is unambiguous while a
/// single gap stays below 2^23 frames, about 2.3 hours at 1000 frames/s.
struct Unwrap {
    last: Option<i64>,
}

impl Unwrap {
    fn push(&mut self, seq: u32) -> i64 {
        const M: i64 = MAC_SEQ_MODULUS as i64;
        let seq = i64::from(seq);
        let v = match self.last {
            None => seq,
            Some(last) => {
                let step = (seq - last).rem_euclid(M);
                last + if step >= M / 2 { step - M } else { step }
            }
        };
        self.last = Some(self.last.map_or(v, |l| l.max(v)));
        v
    }
}

/// Reduce the sequence numbers of a capture, in capture order.
pub fn reduce(
    seqs: impl IntoIterator<Item = u32>,
    other_records: u64,
    sent: Option<u64>,
) -> Retention {
    let mut unwrap = Unwrap { last: None };
    let mut line: Vec<i64> = seqs.into_iter().map(|s| unwrap.push(s)).collect();
    let records = line.len() as u64;
    line.sort_unstable();
    line.dedup();
    let unique = line.len() as u64;

    let mut r = Retention {
        records,
        other_records,
        unique,
        duplicates: records - unique,
        expected_from_sender: sent.is_some(),
        ..Retention::default()
    };
    for w in line.windows(2) {
        let gap = (w[1] - w[0] - 1) as u64;
        if gap == 0 {
            continue;
        }
        r.longest_gap = r.longest_gap.max(gap);
        r.gaps[match gap {
            1 => 0,
            2..=9 => 1,
            10..=99 => 2,
            _ => 3,
        }] += 1;
    }
    let span = match (line.first(), line.last()) {
        (Some(a), Some(b)) => (b - a + 1) as u64,
        _ => 0,
    };
    r.expected = sent.unwrap_or(span);
    r.lost = r.expected.saturating_sub(unique);
    r.retained = if r.expected > 0 {
        unique as f64 / r.expected as f64
    } else {
        0.0
    };
    r
}

fn parse_prefix(s: &str) -> Result<[u8; 3]> {
    let bytes: Vec<u8> = s
        .split(':')
        .map(|p| u8::from_str_radix(p, 16))
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("--prefix {s:?} is not three hex bytes"))?;
    <[u8; 3]>::try_from(bytes)
        .map_err(|b| anyhow::anyhow!("--prefix {s:?} has {} bytes, expected 3", b.len()))
}

/// Read captures in the order given and reduce them as one stream.
pub fn measure(captures: &[PathBuf], prefix: &str, sent: Option<u64>) -> Result<Retention> {
    let prefix = parse_prefix(prefix)?;
    let mut seqs = Vec::new();
    let (mut other, mut fill) = (0u64, 0u64);
    for path in captures {
        each_mac(path, |mac| match mac_seq(mac, prefix) {
            Some(s) => seqs.push(s),
            None if mac == FILL_MAC => fill += 1,
            None => other += 1,
        })
        .with_context(|| format!("reading {}", path.display()))?;
    }
    Ok(Retention {
        fill_records: fill,
        ..reduce(seqs, other, sent)
    })
}

fn each_mac(path: &Path, mut f: impl FnMut([u8; 6])) -> Result<()> {
    // By name, as every other reader here does: `.csiq` or `.csiq.zst` is an
    // export, anything else is the raw stream.
    if path.to_string_lossy().contains(".csiq") {
        let mut r = crate::export::open_csiq(path)?;
        while let Some(rec) = r.next_record()? {
            f(rec.src_mac);
        }
    } else {
        // The width labels a record and does not change how it is read.
        let file = std::io::BufReader::new(std::fs::File::open(path)?);
        let mut r = csiq::raw::RawReader::new(file, csiq::Width::Ht20);
        while let Some(rec) = r.next_record()? {
            f(rec.src_mac);
        }
    }
    Ok(())
}

impl std::fmt::Display for Retention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let basis = if self.expected_from_sender {
            "the sender's own count"
        } else {
            "first to last received; loss outside that span is not visible"
        };
        writeln!(f, "expected      {:>12}  ({basis})", self.expected)?;
        writeln!(
            f,
            "retained      {:>12}  ({:.4} %)",
            self.unique,
            self.retained * 100.0
        )?;
        writeln!(f, "lost          {:>12}", self.lost)?;
        writeln!(f, "duplicates    {:>12}", self.duplicates)?;
        writeln!(f, "other senders {:>12}", self.other_records)?;
        writeln!(f, "sender unknown{:>12}", self.fill_records)?;
        writeln!(f, "longest gap   {:>12}  frames", self.longest_gap)?;
        for (label, n) in GAP_BINS.iter().zip(self.gaps) {
            writeln!(f, "gaps of {label:<5} {n:>12}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losses_duplicates_and_gap_lengths_are_told_apart() {
        // 0..20 without 3, without 7..=11, and with 15 twice.
        let seqs = (0u32..20)
            .filter(|s| *s != 3 && !(7..=11).contains(s))
            .chain([15]);
        let r = reduce(seqs, 4, None);
        assert_eq!((r.expected, r.unique, r.lost), (20, 14, 6));
        assert_eq!((r.records, r.duplicates, r.other_records), (15, 1, 4));
        assert_eq!((r.longest_gap, r.gaps), (5, [1, 1, 0, 0]));
        assert!((r.retained - 0.7).abs() < 1e-12);
    }

    /// A long run passes 2^24 frames. The wrap must not read as a huge loss,
    /// and a record that arrives just after it, out of order, must not either.
    #[test]
    fn the_counter_wraps_without_inventing_a_loss() {
        let top = MAC_SEQ_MODULUS;
        let r = reduce([top - 3, top - 2, 0, top - 1, 1, 2], 0, None);
        assert_eq!((r.expected, r.unique, r.lost, r.longest_gap), (6, 6, 0, 0));
    }

    /// Frames lost before the first record or after the last one leave no gap.
    /// Only the sender's count can show them.
    #[test]
    fn the_senders_count_reveals_loss_at_the_edges() {
        let without = reduce(10..90, 0, None);
        assert_eq!((without.expected, without.lost), (80, 0));
        let with = reduce(10..90, 0, Some(100));
        assert_eq!((with.expected, with.lost), (100, 20));
    }

    #[test]
    fn an_empty_capture_claims_nothing() {
        let r = reduce([], 7, None);
        assert_eq!((r.expected, r.lost, r.retained), (0, 0, 0.0));
        assert_eq!(r.other_records, 7);
    }

    /// Sender to report, through the real file writer: numbered addresses go
    /// into a raw capture and its CSIQ export, and both read back the same.
    #[test]
    fn a_raw_capture_and_its_csiq_export_give_the_same_answer() {
        let dir = std::env::temp_dir().join(format!("csid-retention-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut sink = crate::sinks::DurableSink::create(&dir, Default::default()).unwrap();
        let base = [0x02, 0x4d, 0x4e, 0, 0, 0];
        for seq in (0u64..100).filter(|s| s % 10 != 3) {
            let mut hdr = vec![0u8; csiq::raw::HEADER_LEN];
            hdr[46] = 2; // nrx
            hdr[47] = 1; // ntx
            hdr[52..54].copy_from_slice(&52u16.to_le_bytes());
            let mac = match seq {
                50 => FILL_MAC, // as if the firmware had not named this one
                _ => crate::inject::numbered_mac(base, seq),
            };
            hdr[68..74].copy_from_slice(&mac);
            sink.write(&crate::source::RawCsiMessage {
                hdr,
                csi: vec![1; 52 * 2 * 4],
                unix_ts_ns: 1,
            })
            .unwrap();
        }
        let raw = sink.finish().unwrap();
        let export = dir.join(crate::export::CSIQ_NAME);
        crate::export::raw_to_csiq_with_session(&raw, &export, csiq::Width::Ht20, None).unwrap();

        let from_raw = measure(&[raw], "02:4d:4e", Some(100)).unwrap();
        let from_csiq = measure(&[export], "02:4d:4e", Some(100)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((from_raw.unique, from_raw.lost), (89, 11));
        assert_eq!((from_raw.fill_records, from_raw.other_records), (1, 0));
        assert_eq!(from_raw.gaps, [11, 0, 0, 0]);
        assert_eq!(from_raw, from_csiq);
    }

    #[test]
    fn a_prefix_is_three_bytes() {
        assert_eq!(parse_prefix("02:4d:4e").unwrap(), [0x02, 0x4d, 0x4e]);
        assert!(parse_prefix("02:4d").is_err());
        assert!(parse_prefix("02:4d:zz").is_err());
    }
}

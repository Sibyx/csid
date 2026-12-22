//! Reader for the record files of other Intel CSI tools.
//!
//! VesperCSI and FeitCSI both save the driver's own 272-byte header followed by
//! the CSI bytes, with no message framing around the pair:
//!
//! ```text
//! [hdr (272 bytes)][csi (hdr[0..4] as le u32, bytes)]  repeated until EOF
//! ```
//!
//! So the header fields are the ones [`crate::raw`] already reads. Three things
//! differ, and each would be a silent error if it were ignored:
//!
//! - The host clock. The iax driver writes nanoseconds at offset 208. VesperCSI
//!   writes `CLOCK_REALTIME` **microseconds** at offset 12. FeitCSI has the line
//!   that would write offset 12 commented out, so its bytes are not a clock.
//! - The channel. Offset 216 is an iax extension, so it is not read here.
//! - The width of the monitor interface, which no header carries.
//!
//! Written from the file format alone. No code of either tool (GPL-3.0) is used.

use std::io::{self, Read};

use crate::error::{CsiqError, Result};
use crate::raw::{parse_record_opts, HEADER_LEN};
use crate::record::{CsiRecord, Width};

/// Largest CSI payload accepted: 4096 tones x 4 chains x 2 streams x 4 bytes.
/// A larger declared size means the stream has lost its framing.
const MAX_CSI_BYTES: usize = 4096 * 4 * 2 * 4;

/// The tool that wrote a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    VesperCsi,
    FeitCsi,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::VesperCsi => "vespercsi",
            Tool::FeitCsi => "feitcsi",
        }
    }

    pub fn from_name(name: &str) -> Option<Tool> {
        [Tool::VesperCsi, Tool::FeitCsi]
            .into_iter()
            .find(|t| t.name() == name)
    }

    /// The clock behind `unix_ts_ns` of an imported record.
    pub fn host_clock(self) -> &'static str {
        match self {
            Tool::VesperCsi => "CLOCK_REALTIME at delivery, microsecond resolution",
            Tool::FeitCsi => "none",
        }
    }
}

/// Streaming reader over a VesperCSI or FeitCSI record file.
pub struct HeaderReader<R: Read> {
    inner: R,
    tool: Tool,
    width: Width,
}

impl<R: Read> HeaderReader<R> {
    /// `width` is the monitor width of the session, which the file does not say.
    pub fn new(inner: R, tool: Tool, width: Width) -> Self {
        HeaderReader { inner, tool, width }
    }

    /// The next record, or `Ok(None)` at a clean end of file.
    ///
    /// `unix_ts_ns = 0` and `channel = 0` mean the file does not know them.
    pub fn next_record(&mut self) -> Result<Option<CsiRecord>> {
        let mut hdr = [0u8; HEADER_LEN];
        match self.inner.read(&mut hdr[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => self.inner.read_exact(&mut hdr[1..])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return self.next_record(),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        if len > MAX_CSI_BYTES {
            return Err(CsiqError::Malformed("implausible CSI size in the header"));
        }
        let mut csi = vec![0u8; len];
        self.inner.read_exact(&mut csi)?;

        let mut rec = parse_record_opts(&hdr, &csi, self.width, true)?;
        let tones = usize::from(rec.ntone) * usize::from(rec.nrx) * usize::from(rec.ntx);
        if tones * 4 != len {
            return Err(CsiqError::Malformed(
                "CSI size does not match tones x chains x streams",
            ));
        }
        rec.unix_ts_ns = match self.tool {
            Tool::VesperCsi => {
                let us = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
                us.checked_mul(1000)
                    .ok_or(CsiqError::Malformed("host timestamp out of range"))?
            }
            Tool::FeitCsi => 0,
        };
        rec.channel = 0;
        Ok(Some(rec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One record in the shared layout, with the iax-only offsets filled with
    /// bytes that must NOT be read as a clock and a channel.
    fn record(us: u64) -> Vec<u8> {
        let (nrx, ntx, ntone) = (2u8, 1u8, 52u16);
        let csi: Vec<u8> = (0..i32::from(ntone) * 4)
            .flat_map(|v| (v as i16).to_le_bytes())
            .collect();
        let mut h = [0xAAu8; HEADER_LEN];
        h[0..4].copy_from_slice(&(csi.len() as u32).to_le_bytes());
        h[8..12].copy_from_slice(&320_000u32.to_le_bytes());
        h[12..20].copy_from_slice(&us.to_le_bytes());
        h[46] = nrx;
        h[47] = ntx;
        h[52..56].copy_from_slice(&u32::from(ntone).to_le_bytes());
        h[60..64].copy_from_slice(&40u32.to_le_bytes());
        h[64..68].copy_from_slice(&45u32.to_le_bytes());
        h[68..74].copy_from_slice(&[0x02, 0x4d, 0x4e, 0, 0, 7]);
        h[92..96].copy_from_slice(&(1u32 << 8).to_le_bytes()); // legacy OFDM, 20 MHz
        [&h[..], &csi[..]].concat()
    }

    const US: u64 = 1_797_976_800_123_456;

    #[test]
    fn a_vespercsi_file_reads_into_the_common_record() {
        let file = [record(US), record(US + 1000)].concat();
        let mut r = HeaderReader::new(&file[..], Tool::VesperCsi, Width::Ht20);
        let a = r.next_record().unwrap().unwrap();
        assert_eq!((a.nrx, a.ntx, a.ntone), (2, 1, 52));
        assert_eq!(a.rssi, [-40, -45]);
        assert_eq!(a.src_mac, [0x02, 0x4d, 0x4e, 0, 0, 7]);
        assert_eq!(a.ftm, 320_000);
        assert_eq!(a.unix_ts_ns, US * 1000);
        assert_eq!(a.channel, 0, "offset 216 is not a channel in these files");
        assert_eq!((a.iq.len(), a.iq[3]), (208, 3));
        assert_eq!(
            r.next_record().unwrap().unwrap().unix_ts_ns,
            (US + 1000) * 1000
        );
        assert!(r.next_record().unwrap().is_none());
    }

    #[test]
    fn a_feitcsi_file_claims_no_host_clock() {
        let file = record(US);
        let mut r = HeaderReader::new(&file[..], Tool::FeitCsi, Width::Ht20);
        assert_eq!(r.next_record().unwrap().unwrap().unix_ts_ns, 0);
    }

    #[test]
    fn a_broken_stream_is_an_error_and_not_a_record() {
        let whole = record(US);
        let mut cut = HeaderReader::new(&whole[..300], Tool::VesperCsi, Width::Ht20);
        assert!(cut.next_record().is_err());

        let mut huge = whole.clone();
        huge[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut r = HeaderReader::new(&huge[..], Tool::VesperCsi, Width::Ht20);
        assert!(r.next_record().is_err());

        let mut wrong_shape = whole;
        wrong_shape[52..54].copy_from_slice(&56u16.to_le_bytes());
        let mut r = HeaderReader::new(&wrong_shape[..], Tool::VesperCsi, Width::Ht20);
        assert!(r.next_record().is_err());
    }
}

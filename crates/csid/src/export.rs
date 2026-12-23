//! Raw → CSIQ export.
//!
//! The raw capture is the lossless source of truth and is never rewritten. The
//! `.csiq` container is a *derived*, self-describing artifact: it embeds the
//! session sidecar and re-encodes each record as TLVs so a consumer needs no
//! knowledge of the driver ABI.

use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

/// The exported container's file name.
///
/// **The file is compressed; the format is not** (IP-139 Phase 6). CSIQ's own
/// `FORMAT_VERSION` stays 1 and the byte stream inside is exactly what a v1
/// reader expects, so nothing about the container changed — only the envelope
/// it is stored in, and the extension says which envelope that is.
///
/// This buys the `VENDOR_HDR` blob. The 272-byte driver header is 203 constant
/// bytes out of 272 on a real capture, which is the most compressible thing in
/// the record, while the CSI matrix barely compresses at all. Keeping the header
/// verbatim is what lets a later reader recover a field this build cannot name,
/// and compression is what makes that affordable.
///
/// `csid-sync` copies the whole directory and `csid-prune`'s payload list is a
/// deny-list of `metadata.json` and `.synced`, so neither needed changing.
pub const CSIQ_NAME: &str = "capture.csiq.zst";

/// zstd level. 3 is the crate default and the speed/ratio knee on a Pi 5 —
/// the sealer already competes with the capture for CPU, so a higher level
/// would trade a running measurement for disk that is not scarce at the point
/// the seal happens.
const ZSTD_LEVEL: i32 = 3;

/// True when `path` should be written (or read) through zstd.
///
/// Keyed on the extension rather than a flag, so the file's own name is the
/// single statement of how it is stored and a directory listing cannot lie.
pub fn is_compressed(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zst"))
}

/// Convert a raw capture into a `.csiq`, embedding `session` as the session
/// block. Returns the number of records written.
///
/// The session block is taken **by value, never by path**. A live capture
/// already holds its sidecar in memory, and the on-disk copy is deliberately
/// stale while a segment seals — it says `capturing` until the export lands, so
/// that a crash mid-export leaves a directory `csid-sync` skips. Re-reading it
/// here is what made every segmented capture's `.csiq` claim it was never
/// finished. Passing the value makes the write order a caller's choice and
/// removes the trap from the format.
pub fn raw_to_csiq_with_session(
    raw: &Path,
    out: &Path,
    width: csiq::Width,
    session: Option<&Value>,
) -> Result<u64> {
    convert(raw, out, width, session, false, None)
}

/// [`raw_to_csiq_with_session`], keeping the driver header on every record.
///
/// The blob is what makes the export lossless: a field this build cannot name
/// survives at its documented offset, so the next recovery costs a decoder
/// rather than a re-capture. It is affordable because [`CSIQ_NAME`] compresses.
pub fn raw_to_csiq_lossless(
    raw: &Path,
    out: &Path,
    width: csiq::Width,
    session: Option<&Value>,
    keep_vendor_hdr: bool,
) -> Result<u64> {
    convert(raw, out, width, session, keep_vendor_hdr, None)
}

/// Sensing labels for one `capture.raw`, keyed by the record's 0-based index
/// in that file (every readable record counts, in file order).
pub type Labels = std::collections::HashMap<u64, csiq::SensingLabel>;

/// [`raw_to_csiq_lossless`], writing `SENSING` (TLV `0x30`) on the records
/// that `labels` names. Every other byte of every record is what the unlabelled
/// export writes: the label is added, nothing is replaced.
pub fn raw_to_csiq_labelled(
    raw: &Path,
    out: &Path,
    width: csiq::Width,
    session: Option<&Value>,
    keep_vendor_hdr: bool,
    labels: Option<&Labels>,
) -> Result<u64> {
    convert(raw, out, width, session, keep_vendor_hdr, labels)
}

/// Open an exported container for reading, compressed or not.
///
/// The extension decides, so a caller never has to know which envelope a given
/// file uses — which matters because the archive holds both: every file written
/// before IP-139 Phase 6 is a plain `capture.csiq`, and every file after is a
/// `capture.csiq.zst`. Both hold the same CSIQ v1 byte stream.
pub fn open_csiq(path: &Path) -> Result<csiq::Reader<Box<dyn std::io::Read>>> {
    let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let inner: Box<dyn std::io::Read> =
        if is_compressed(path) {
            Box::new(zstd::Decoder::new(BufReader::new(f)).with_context(|| {
                format!("{} is named .zst but is not a zstd frame", path.display())
            })?)
        } else {
            Box::new(BufReader::new(f))
        };
    csiq::Reader::new(inner).with_context(|| format!("reading {}", path.display()))
}

/// The exported container in a session directory, whichever envelope it uses.
///
/// Prefers the compressed name, so a directory that holds both after a
/// re-export reads the current one.
pub fn find_csiq(dir: &Path) -> Option<PathBuf> {
    [CSIQ_NAME, "capture.csiq"]
        .into_iter()
        .map(|n| dir.join(n))
        .find(|p| p.is_file())
}

/// Export a session directory (`capture.raw` + `metadata.json`) to `.csiq`,
/// taking the monitor width from the sidecar. Returns `(path, records)`.
pub fn export_session(dir: &Path, out: Option<PathBuf>) -> Result<(PathBuf, u64)> {
    let raw = dir.join("capture.raw");
    if !raw.is_file() {
        anyhow::bail!("{} not found — not a session directory?", raw.display());
    }
    let sidecar_path = dir.join("metadata.json");
    let session = read_sidecar(&sidecar_path);
    let width = session
        .as_ref()
        .and_then(width_from_sidecar)
        .unwrap_or(csiq::Width::Unknown(0));

    let out = out.unwrap_or_else(|| dir.join(CSIQ_NAME));
    // A re-export must not lose what the capture wrote: when the sidecar says
    // this directory's container was labelled, the labels come back from the
    // session's label file (beside the raw, or in the session root beside a
    // segment). If that file is gone, the container is written without them
    // and says so.
    let mut session = session;
    let labels = relabel_from_csv(dir, &raw, width, session.as_mut());
    let n = convert(&raw, &out, width, session.as_ref(), true, labels.as_ref())?;
    Ok((out, n))
}

/// Labels for [`export_session`] from `sensing-labels.csv`, when the sidecar
/// has a `sensing_labels` group. Rewrites the group's `error` when the file
/// cannot supply them, so the re-exported container never claims labels it
/// does not carry.
fn relabel_from_csv(
    dir: &Path,
    raw: &Path,
    width: csiq::Width,
    session: Option<&mut Value>,
) -> Option<Labels> {
    let session = session?;
    let group = session.get("sensing_labels")?.clone();
    let segment = group
        .get("segment")
        .and_then(Value::as_u64)
        .map(|s| s as u32);
    // A segment directory is `<session>-segNNNN`; its label file is in the
    // session root beside it.
    let name = dir.file_name()?.to_string_lossy().to_string();
    let root = match name.rsplit_once("-seg") {
        Some((base, idx)) if idx.chars().all(|c| c.is_ascii_digit()) => dir.with_file_name(base),
        _ => dir.to_path_buf(),
    };
    let csv = root.join(crate::sensing::LABELS_NAME);
    let result = if csv.is_file() {
        crate::sensing::labels_from_csv(raw, width, &csv, segment)
    } else {
        Err(anyhow::anyhow!("{} is not on this disk", csv.display()))
    };
    match result {
        Ok(l) if !l.is_empty() => Some(l),
        Ok(_) | Err(_) => {
            let why = match result {
                Err(e) => format!("re-export: labels not recovered ({e:#})"),
                Ok(_) => "re-export: the label file holds no row for this container".into(),
            };
            tracing::warn!(dir = %dir.display(), "{why}");
            if let Some(g) = session.get_mut("sensing_labels") {
                g["error"] = Value::String(why);
                g["join"] = Value::Null;
            }
            None
        }
    }
}

fn convert(
    raw: &Path,
    out: &Path,
    width: csiq::Width,
    session: Option<&Value>,
    keep_vendor_hdr: bool,
    labels: Option<&Labels>,
) -> Result<u64> {
    let input = File::open(raw).with_context(|| format!("opening {}", raw.display()))?;
    let mut reader =
        csiq::raw::RawReader::new(BufReader::new(input), width).keeping_vendor_hdr(keep_vendor_hdr);
    let n = write_csiq(|| reader.next_record(), out, session, labels)?;
    if reader.skipped() > 0 {
        tracing::warn!(
            file = %raw.display(),
            skipped = reader.skipped(),
            exported = n,
            "records with a malformed header or payload were left out"
        );
    }
    Ok(n)
}

/// Convert a VesperCSI or FeitCSI record file to a `.csiq`.
///
/// The session block says which tool wrote the file and which clock, if any, is
/// behind `unix_ts_ns`: a consumer cannot tell that from the records.
pub fn import_tool(
    input: &Path,
    out: &Path,
    tool: csiq::foreign::Tool,
    width: csiq::Width,
) -> Result<u64> {
    let file = File::open(input).with_context(|| format!("opening {}", input.display()))?;
    let mut reader = csiq::foreign::HeaderReader::new(BufReader::new(file), tool, width);
    let session = serde_json::json!({
        "imported_from": {
            "tool": tool.name(),
            "file": input.file_name().map(|n| n.to_string_lossy()),
            "host_clock": tool.host_clock(),
        },
        "radio": { "width": width.as_str() },
    });
    let n = write_csiq(|| reader.next_record(), out, Some(&session), None)?;
    if n == 0 {
        anyhow::bail!(
            "{} holds no {} record this build can read",
            input.display(),
            tool.name()
        );
    }
    Ok(n)
}

/// Convert a MediaTek capture file to a `.csiq`, one record per packet.
///
/// The counts say how many packets had a missing chain. Those packets are not in
/// the output.
pub fn import_mediatek(
    input: &Path,
    out: &Path,
    tool: csiq::mediatek::Tool,
    width: Option<csiq::Width>,
) -> Result<csiq::mediatek::Counts> {
    let file = File::open(input).with_context(|| format!("opening {}", input.display()))?;
    let mut reader = csiq::mediatek::ChainReader::new(BufReader::new(file), tool, width)
        .with_context(|| format!("reading {}", input.display()))?;
    let s = reader.session().clone();
    let known = |v: u32| (v != 0).then_some(v);
    let session = serde_json::json!({
        "imported_from": {
            "tool": tool.name(),
            "file": input.file_name().map(|n| n.to_string_lossy()),
            "host_clock": tool.host_clock(),
            "radio_clock": "us: 1 MHz firmware counter, 32 bit",
        },
        "radio": {
            "family": "mediatek",
            "width": reader.width().map(|w| w.as_str()),
            "control_freq_mhz": known(s.freq_mhz),
            "center_freq_mhz": known(s.center1_mhz),
            "interface": s.ifname,
        },
        "environment": { "kernel": s.kernel },
    });
    let n = write_csiq(|| reader.next_record(), out, Some(&session), None)?;
    anyhow::ensure!(
        n > 0,
        "{} holds no complete packet ({:?})",
        input.display(),
        reader.counts()
    );
    Ok(reader.counts())
}

fn write_csiq(
    mut next: impl FnMut() -> csiq::Result<Option<csiq::CsiRecord>>,
    out: &Path,
    session: Option<&Value>,
    labels: Option<&Labels>,
) -> Result<u64> {
    let output = File::create(out).with_context(|| format!("creating {}", out.display()))?;
    if is_compressed(out) {
        let enc = zstd::Encoder::new(BufWriter::new(output), ZSTD_LEVEL)
            .with_context(|| format!("starting zstd for {}", out.display()))?;
        let writer = csiq::Writer::new(enc, session).context("writing CSIQ header")?;
        let (n, enc) = drain(&mut next, writer, labels)?;
        // `finish` writes zstd's frame epilogue. Without it the file decodes as
        // a truncated frame, which every reader reports as corruption rather
        // than as a missing flush.
        let buffered = enc.finish().context("finishing the zstd frame")?;
        make_durable(buffered, out)?;
        return Ok(n);
    }

    let writer =
        csiq::Writer::new(BufWriter::new(output), session).context("writing CSIQ header")?;
    let (n, buffered) = drain(&mut next, writer, labels)?;
    make_durable(buffered, out)?;
    Ok(n)
}

/// Flush the container, fsync it, and fsync its directory, returning every error.
///
/// **The sealer marks a segment `complete` right after this returns**, and
/// `csid-sync` ships whatever the directory then holds. Until 2026-09-27 the
/// container was left in the page cache: the `BufWriter` was dropped unflushed
/// (its drop ignores errors) and nothing called `sync_all`, while `capture.raw`
/// was fsynced by its sink. Nodes that reset 30-95 s after a scheduled stop
/// then rebooted with a `complete` sidecar, an intact raw and a container that
/// was 0 B or partly zero-filled (sizes in whole 4 MiB steps), and shipped it
/// faithfully: 15 `walk-abba-48-night` tail segments on 2026-09-24..26. With the
/// container durable before the sidecar changes, a reset before the sidecar
/// lands leaves the segment `capturing`, which `csid-sync` does not ship, and a
/// `complete` sidecar implies a container that is on disk.
fn make_durable(buffered: BufWriter<File>, out: &Path) -> Result<()> {
    let file = buffered
        .into_inner()
        .map_err(|e| e.into_error())
        .with_context(|| format!("flushing {}", out.display()))?;
    file.sync_all()
        .with_context(|| format!("fsync {}", out.display()))?;
    // `File::create` made a new directory entry; fsync the directory so the
    // entry survives a reset too. Windows cannot open a directory as a file,
    // and NTFS journals the entry itself (same rule as `ble.rs`).
    #[cfg(unix)]
    {
        let dir = match out.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        File::open(dir)
            .and_then(|d| d.sync_all())
            .with_context(|| format!("fsync directory {}", dir.display()))?;
    }
    Ok(())
}

/// Copy every readable record from the source into `writer`.
///
/// Returns the record count and the underlying sink, so a compressed export can
/// finish its frame. Split out of [`write_csiq`] so the compressed and plain
/// paths share one loop — the truncated-tail rule below is the kind of thing
/// that drifts the moment it exists twice.
fn drain<W: std::io::Write>(
    next: &mut impl FnMut() -> csiq::Result<Option<csiq::CsiRecord>>,
    mut writer: csiq::Writer<W>,
    labels: Option<&Labels>,
) -> Result<(u64, W)> {
    let mut n = 0u64;
    let mut skipped = 0u64;
    loop {
        match next() {
            Ok(Some(mut rec)) => {
                // `n` is this record's index in the raw file: the key the
                // sensing join used (`sensing::Labeler::label_raw`).
                if let Some(label) = labels.and_then(|m| m.get(&n)) {
                    rec.sensing = Some(*label);
                }
                writer.write_record(&rec)?;
                n += 1;
            }
            Ok(None) => break,
            Err(e) => {
                // A truncated tail is normal if a session was killed mid-write;
                // stop cleanly rather than discarding everything before it.
                tracing::warn!(error = %e, records = n, "stopping export at unreadable record");
                skipped += 1;
                break;
            }
        }
    }
    let sink = writer.finish()?;
    if skipped > 0 {
        tracing::warn!(skipped, "export finished with a truncated tail");
    }
    Ok((n, sink))
}

fn read_sidecar(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Recover the monitor width recorded in a sidecar.
/// Monitor width as recorded in a session sidecar.
///
/// Public because the time-transfer recovery export (`csid timesync export`)
/// walks the same `capture.raw` and must read it the same way — a second copy
/// of this table is a second thing to forget when a width is added.
pub fn width_from_sidecar(v: &Value) -> Option<csiq::Width> {
    Some(width_from_token(v.get("radio")?.get("width")?.as_str()?))
}

/// The width that [`csiq::Width::as_str`] spells as `token`.
pub fn width_from_token(token: &str) -> csiq::Width {
    match token {
        "NOHT" => csiq::Width::Noht,
        "HT20" => csiq::Width::Ht20,
        "HT40-" => csiq::Width::Ht40Minus,
        "HT40+" => csiq::Width::Ht40Plus,
        "80MHz" => csiq::Width::W80,
        "160MHz" => csiq::Width::W160,
        "320MHz" => csiq::Width::W320,
        _ => csiq::Width::Unknown(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A VesperCSI-layout file becomes a container that names its origin.
    #[test]
    fn an_imported_file_keeps_its_records_and_names_its_tool() {
        let dir = std::env::temp_dir().join(format!("csid-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (input, out) = (dir.join("v.dat"), dir.join("v.csiq.zst"));
        let mut hdr = [0u8; csiq::raw::HEADER_LEN];
        hdr[0..4].copy_from_slice(&(52u32 * 4).to_le_bytes());
        hdr[12..20].copy_from_slice(&1_797_976_800_123_456u64.to_le_bytes());
        hdr[46] = 1;
        hdr[47] = 1;
        hdr[52] = 52;
        let one = [&hdr[..], &[1u8; 208][..]].concat();
        std::fs::write(&input, one.repeat(3)).unwrap();

        let tool = csiq::foreign::Tool::VesperCsi;
        assert_eq!(
            import_tool(&input, &out, tool, csiq::Width::Ht20).unwrap(),
            3
        );
        let mut r = open_csiq(&out).unwrap();
        let session = r.session().unwrap().clone();
        assert_eq!(session["imported_from"]["tool"], "vespercsi");
        assert_eq!(width_from_sidecar(&session), Some(csiq::Width::Ht20));
        let rec = r.next_record().unwrap().unwrap();
        assert_eq!(rec.unix_ts_ns, 1_797_976_800_123_456_000);
        assert_eq!(rec.vendor_hdr.as_deref(), Some(&hdr[..]));

        std::fs::write(&input, b"not a capture").unwrap();
        assert!(import_tool(&input, &out, tool, csiq::Width::Ht20).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}

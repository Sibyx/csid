"""The raw reader's length rule, in lockstep with ``length_tests`` in ``raw.rs``."""

from __future__ import annotations

import io
import struct

import pytest

from csiq import parse_raw_record, read_raw
from csiq.errors import CsiqError, MalformedField


def header(ntone: int, nrx: int, ntx: int) -> bytes:
    hdr = bytearray(272)
    hdr[46], hdr[47] = nrx, ntx
    struct.pack_into("<H", hdr, 52, ntone)
    return bytes(hdr)


def message(ntone: int, nrx: int, ntx: int, csi_len: int) -> bytes:
    hdr = header(ntone, nrx, ntx)
    body = struct.pack(">I", len(hdr)) + hdr + struct.pack(">I", csi_len) + b"\x01" * csi_len
    return struct.pack(">I", len(body)) + body


def test_a_cut_payload_is_skipped_and_counted_and_the_stream_goes_on():
    stream = message(52, 2, 1, 416) + message(52, 2, 1, 412) + message(56, 2, 1, 448)
    reader = read_raw(io.BytesIO(stream))
    assert [r.ntone for r in reader] == [52, 56]
    assert reader.skipped == 1


def test_empty_and_longer_payloads_stay():
    reader = read_raw(io.BytesIO(message(52, 2, 1, 0) + message(52, 2, 1, 420)))
    assert [len(r.iq) for r in reader] == [0, 210]
    assert reader.skipped == 0


def test_broken_framing_is_still_an_error():
    with pytest.raises(CsiqError):
        next(read_raw(io.BytesIO(message(52, 2, 1, 416)[:300])))
    # The outer length is intact, the CSI length inside it is not.
    broken = bytearray(message(52, 2, 1, 416))
    struct.pack_into(">I", broken, 4 + 4 + 272, 1000)
    with pytest.raises(MalformedField):
        next(read_raw(io.BytesIO(bytes(broken))))


def test_one_record_parsed_directly_raises():
    with pytest.raises(MalformedField):
        parse_raw_record(header(52, 2, 1), b"\x01" * 412)

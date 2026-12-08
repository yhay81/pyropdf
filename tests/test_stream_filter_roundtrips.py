"""ISO 32000-2 §7.4 general-purpose filter round trips through both PDF save paths."""

from __future__ import annotations

import base64
import io
import zlib
from typing import TYPE_CHECKING

import pikepdf
import pytest
from test_document import build_pdf

import pyropdf

if TYPE_CHECKING:
    from collections.abc import Callable


def _literal_lzw(data: bytes) -> bytes:
    """Build an independent MSB-first LZW stream, resetting before each literal."""
    codes = [code for value in data for code in (256, value)] + [257]
    bits = "".join(f"{code:09b}" for code in codes)
    return int(bits.ljust((len(bits) + 7) // 8 * 8, "0"), 2).to_bytes((len(bits) + 7) // 8)


def _literal_runs(data: bytes) -> bytes:
    """Use only literal runs, leaving the encoder free to choose another representation."""
    return b"".join(bytes([len(data[i : i + 128]) - 1]) + data[i : i + 128] for i in range(0, len(data), 128)) + b"\x80"


def _exercise(name: str, encode: Callable[[bytes], bytes], *, incremental: bool) -> None:
    plain = b"0 g 0 0 16 16 re f\n"
    edited = b"1 0 0 rg 0 0 16 16 re f\n"
    # White space, black, zero and repeated byte boundaries are all observable.
    unrelated = bytes(range(129)) + b"\0" * 130 + b"abc"
    doc = pyropdf.Document()
    page = doc.pages.new((16, 16))
    for key, data in (("Keep", unrelated), ("Contents", plain)):
        ref = doc.objects.add_stream(encode(data), filter=None)
        stream = doc.objects[ref]
        stream["Filter"] = pyropdf.Name(name)
        page.obj[key] = stream
    original = doc.to_bytes()
    doc = pyropdf.open(original)
    page = doc.pages[0]
    assert page.obj["Keep"].read() == unrelated
    assert page.obj["Contents"].read() == plain
    assert page.pixmap(dpi=72).pixel(8, 8)[:3] == (0, 0, 0)

    created = doc.objects.add_stream(unrelated[::-1], filter=name)
    page.obj["Created"] = doc.objects[created]
    page.obj["Contents"].write(edited, filter=name)
    result = doc.to_bytes(incremental=incremental)
    if incremental:
        assert result.startswith(original)
    saved = pyropdf.open(result).pages[0]
    assert saved.obj["Contents"]["Filter"] == name
    assert saved.obj["Contents"].read() == edited
    assert saved.obj["Created"].read() == unrelated[::-1]
    assert saved.pixmap(dpi=72).pixel(8, 8)[:3] == (255, 0, 0)
    with pikepdf.Pdf.open(io.BytesIO(result)) as independent:
        objects = independent.pages[0].obj
        assert objects.Keep.read_raw_bytes() == encode(unrelated)
        assert objects.Keep.read_bytes(pikepdf.StreamDecodeLevel.specialized) == unrelated
        assert objects.Created.read_bytes(pikepdf.StreamDecodeLevel.specialized) == unrelated[::-1]
        assert objects.Contents.read_bytes(pikepdf.StreamDecodeLevel.specialized) == edited


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.spec("flate-filter", "edit")
def test_flate_stream_replacement(incremental: bool) -> None:  # noqa: FBT001
    _exercise("FlateDecode", zlib.compress, incremental=incremental)


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.spec("asciihex-filter", "create", "edit")
def test_asciihex_reencodes_and_keeps_source_spelling(incremental: bool) -> None:  # noqa: FBT001
    # A reader may ignore PDF whitespace and mix lower- and uppercase digits.
    _exercise(
        "ASCIIHexDecode", lambda data: b" \n".join(f"{b:02x}".encode() for b in data) + b">", incremental=incremental
    )


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.spec("ascii85-filter", "create", "edit", "preserve")
def test_ascii85_groups_and_source_preservation(incremental: bool) -> None:  # noqa: FBT001
    _exercise("ASCII85Decode", lambda data: base64.a85encode(data, wrapcol=17) + b"~>", incremental=incremental)


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.spec("lzw-filter", "read", "interpret", "create", "edit", "preserve")
def test_lzw_stream_content_and_original_codes(incremental: bool) -> None:  # noqa: FBT001
    _exercise("LZWDecode", _literal_lzw, incremental=incremental)


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.spec("run-length-filter", "read", "create", "edit", "preserve")
def test_run_length_packets_and_source_preservation(incremental: bool) -> None:  # noqa: FBT001
    _exercise("RunLengthDecode", _literal_runs, incremental=incremental)


def _rgb_rows(bits: int) -> bytes:
    """Pack three RGB pixels per row, with five distinct patterns and zero padding."""
    mask = (1 << bits) - 1
    padding = -9 * bits % 8
    rows = []
    for y in range(5):
        row = 0
        for sample in range(9):
            value = ((0x1249 + y * 0x151) >> (sample % 7)) ^ (0x539 * (y + sample))
            row = (row << bits) | (value & mask)
        rows.append((row << padding).to_bytes((9 * bits + padding) // 8, "big"))
    assert len(set(rows)) == 5
    return b"".join(rows)


def _image_source(bits: int, samples: bytes) -> bytes:
    with pikepdf.Pdf.new() as pdf:
        page = pdf.add_blank_page(page_size=(30, 50))
        image = pdf.make_stream(samples)
        image.Type = pikepdf.Name.XObject
        image.Subtype = pikepdf.Name.Image
        image.Width, image.Height = 3, 5
        image.BitsPerComponent = bits
        image.ColorSpace = pikepdf.Name.DeviceRGB
        page.Resources = pikepdf.Dictionary(XObject=pikepdf.Dictionary(RowImage=image))
        page.Contents = pdf.make_stream(b"q 30 0 0 50 0 0 cm /RowImage Do Q\n")
        pdf.Root.Keep = pdf.make_stream(b"unrelated encoded samples" * 4)
        out = io.BytesIO()
        pdf.save(out)
    return out.getvalue()


@pytest.mark.parametrize(("name", "early"), [("FlateDecode", None), ("LZWDecode", 0), ("LZWDecode", 1)])
@pytest.mark.parametrize("bits", [1, 2, 4, 8])
@pytest.mark.spec("lzw-filter", "interpret", "create", "read", "edit")
@pytest.mark.spec("flate-filter", "edit")
def test_tiff_predictor_saves_distinct_rgb_rows(name: str, early: int | None, bits: int) -> None:
    samples = _rgb_rows(bits)
    original = _image_source(bits, samples)
    doc = pyropdf.open(original)
    reference = doc.pages[0].pixmap(dpi=72)
    assert len({tuple(reference.pixel(x, y) for x in (5, 15, 25)) for y in (5, 15, 25, 35, 45)}) == 5
    keep = doc.catalog["Keep"].read(decode=False)
    params = {"Predictor": 2, "Colors": 3, "Columns": 3, "BitsPerComponent": bits}
    if early is not None:
        params["EarlyChange"] = early
    doc.catalog["Created"] = doc.objects[doc.objects.add_stream(samples, filter=name, decode_parms=params)]
    doc.pages[0].obj["Resources"]["XObject"]["RowImage"].write(samples, filter=name, decode_parms=params)
    for incremental in (False, True):
        output = doc.to_bytes(incremental=incremental)
        if incremental:
            assert output.startswith(original)
        reopened = pyropdf.open(output)
        assert reopened.catalog["Created"].read() == samples
        assert reopened.pages[0].obj["Resources"]["XObject"]["RowImage"].read() == samples
        assert bytes(reopened.pages[0].pixmap(dpi=72)) == bytes(reference)
        with pikepdf.Pdf.open(io.BytesIO(output)) as other:
            for stream in (other.Root.Created, other.pages[0].Resources.XObject.RowImage):
                assert stream.Filter == pikepdf.Name("/" + name)
                assert stream.read_bytes() == samples
                if early is not None:
                    assert stream.DecodeParms.EarlyChange == early
            assert other.Root.Keep.read_raw_bytes() == keep


@pytest.mark.parametrize(("name", "early"), [("FlateDecode", None), ("LZWDecode", 0), ("LZWDecode", 1)])
@pytest.mark.parametrize(("colors", "bits", "predictor"), [(3, 4, 11), (16, 16, 11), (16, 16, 2)])
@pytest.mark.spec("lzw-filter", "read", "create", "edit")
@pytest.mark.spec("flate-filter", "edit")
def test_external_and_rewritten_partial_or_wide_predictor_rows(
    name: str, early: int | None, colors: int, bits: int, predictor: int
) -> None:
    stride = (colors * bits + 7) // 8
    width = (colors * 3 * bits + 7) // 8
    rows = [bytes((y * 37 + x * 11) % 256 for x in range(width)) for y in range(5)]
    samples = b"".join(rows)
    predicted = bytearray()
    for row in rows:
        if predictor == 11:
            predicted.append(1)  # PNG Sub, including the final partial pixel stride.
            predicted.extend((v - (row[x - stride] if x >= stride else 0)) % 256 for x, v in enumerate(row))
        else:
            # Sixteen big-endian 16-bit components per pixel.
            for x in range(0, width, 2):
                value = int.from_bytes(row[x : x + 2], "big")
                left = int.from_bytes(row[x - stride : x - stride + 2], "big") if x >= stride else 0
                predicted.extend(((value - left) % 65536).to_bytes(2, "big"))
    params = {"Predictor": predictor, "Colors": colors, "Columns": 3, "BitsPerComponent": bits}
    if early is not None:
        params["EarlyChange"] = early
    encoded = zlib.compress(predicted) if name == "FlateDecode" else _literal_lzw(bytes(predicted))
    entries = " ".join(f"/{key} {value}" for key, value in params.items())
    header = f"<< /Filter /{name} /DecodeParms << {entries} >> /Length {len(encoded)} >>"
    original = build_pdf(
        [
            b"<< /Type /Catalog /Pages 2 0 R /External 3 0 R >>",
            b"<< /Type /Pages /Kids [] /Count 0 >>",
            header.encode("ascii") + b"\nstream\n" + encoded + b"\nendstream",
        ]
    )
    with pikepdf.Pdf.open(io.BytesIO(original)) as source:
        assert source.Root.External.read_raw_bytes() == encoded
        assert source.Root.External.read_bytes() == samples
    doc = pyropdf.open(original)
    assert doc.catalog["External"].read() == samples
    doc.catalog["Copy"] = doc.objects[doc.objects.add_stream(samples, filter=name, decode_parms=params)]
    for incremental in (False, True):
        output = doc.to_bytes(incremental=incremental)
        reopened = pyropdf.open(output)
        assert reopened.catalog["Copy"].read() == samples
        with pikepdf.Pdf.open(io.BytesIO(output)) as other:
            assert other.Root.Copy.read_bytes() == other.Root.External.read_bytes() == samples
            assert other.Root.External.read_raw_bytes() == encoded

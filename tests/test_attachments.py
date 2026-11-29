"""The Document.attachments mapping and its Attachment handles.

Ported from pyropdf ebb01d3c's tests/test_attachments.py. Intended
difference: pyropdf writes no object streams, so the compressed save of
``test_attachment_survives_compressed_and_garbage_save`` is a full save.
"""

from __future__ import annotations

import hashlib
import random
import zlib
from concurrent.futures import Future, ThreadPoolExecutor
from threading import Event
from typing import TYPE_CHECKING

import pytest

import pyropdf

if TYPE_CHECKING:
    from collections.abc import Callable


def build_raw_pdf(objects: dict[int, str | bytes]) -> bytes:
    """Return a PDF of ``objects`` by number, with a correct cross-reference table."""
    out = bytearray(b"%PDF-1.7\n")
    offsets = {}
    for number in sorted(objects):
        offsets[number] = len(out)
        body = objects[number]
        out += f"{number} 0 obj\n".encode() + (body.encode() if isinstance(body, str) else body) + b"\nendobj\n"
    size = max(objects) + 1
    xref = len(out)
    out += f"xref\n0 {size}\n0000000000 65535 f \n".encode()
    for number in range(1, size):
        out += f"{offsets[number]:010} 00000 n \n".encode() if number in offsets else b"0000000000 00000 f \n"
    out += f"trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    return bytes(out)


def build_pdf(texts: list[str]) -> bytes:
    """Return pyropdf's test document: one page per text."""
    kids = " ".join(f"{3 + 2 * i} 0 R" for i in range(len(texts)))
    objects: dict[int, str | bytes] = {
        1: "<< /Type /Catalog /Pages 2 0 R >>",
        2: f"<< /Type /Pages /Kids [{kids}] /Count {len(texts)} /MediaBox [0 0 612 792] >>",
    }
    for i, text in enumerate(texts):
        content = f"BT /F1 24 Tf 72 720 Td ({text}) Tj ET"
        objects[3 + 2 * i] = f"<< /Type /Page /Parent 2 0 R /Contents {4 + 2 * i} 0 R >>"
        objects[4 + 2 * i] = f"<< /Length {len(content)} >>\nstream\n{content}\nendstream"
    return build_raw_pdf(objects)


def _compressed_attachment_pdf(
    payload: bytes,
    *,
    filter_name: bytes = b"/FlateDecode",
) -> bytes:
    """Build one attachment without asking pyropdf to decode it first."""
    encoded = zlib.compress(payload) if filter_name in {b"/FlateDecode", b"/Fl"} else payload
    return build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: "<< /Names [(payload.bin) 5 0 R] >>",
            5: "<< /Type /Filespec /F (payload.bin) /EF << /F 6 0 R >> >>",
            6: (
                b"<< /Type /EmbeddedFile /Filter "
                + filter_name
                + b" /Length "
                + str(len(encoded)).encode()
                + b" >>\nstream\n"
                + encoded
                + b"\nendstream"
            ),
        }
    )


@pytest.mark.spec("embedded-files", "read", "create")
def test_attachment_add_get_roundtrip() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    payload = b"\x00\x01binary\xff\xfe" * 100
    doc.attachments.add("invoice.xml", payload, filename="請求書データ.xml", description="請求書の構造化データ")
    assert list(doc.attachments) == ["invoice.xml"]
    assert doc.attachments["invoice.xml"].read() == payload

    reopened = pyropdf.open(doc.to_bytes())
    assert list(reopened.attachments) == ["invoice.xml"]
    assert reopened.attachments["invoice.xml"].read() == payload


@pytest.mark.parametrize(
    ("header", "catalog", "unicode", "version"),
    [("1.3", None, False, "1.4"), ("1.6", None, False, None), ("1.7", None, True, None), ("1.3", "1.7", True, "1.7")],
)
@pytest.mark.spec("document-catalog", "interpret")
@pytest.mark.spec("file-header", "interpret")
@pytest.mark.spec("file-specifications", "interpret")
@pytest.mark.spec("name-dictionary", "create")
def test_attachment_add_writes_only_what_the_documents_version_allows(
    header: str, catalog: str | None, *, unicode: bool, version: str | None
) -> None:
    doc = pyropdf.open(build_pdf(["Hello"]).replace(b"%PDF-1.7", f"%PDF-{header}".encode(), 1))
    if catalog is not None:
        doc.catalog["Version"] = pyropdf.Name(catalog)
    doc.attachments.add("a.txt", b"data")
    reopened = pyropdf.open(doc.to_bytes())
    assert [defect for defect in reopened.check().defects if defect.kind == "version"] == []
    filespec = reopened.catalog["Names"]["EmbeddedFiles"]["Names"][1]
    assert ("UF" in filespec, "UF" in filespec["EF"]) == (unicode, unicode)
    assert reopened.catalog.get("Version") == version
    assert reopened.attachments["a.txt"].read() == b"data"


def test_deleting_the_last_attachment_removes_the_tree() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a.txt", b"data")
    del doc.attachments["a.txt"]
    reopened = pyropdf.open(doc.to_bytes())
    assert "Names" not in reopened.catalog
    assert list(reopened.attachments) == []
    assert [defect for defect in reopened.check().defects if "Names" in defect.path] == []


def _claiming_pdfa(part: str) -> pyropdf.Document:
    """Return the test document with metadata that claims PDF/A part ``part``."""
    doc = pyropdf.open(build_pdf(["Hello"]))
    xmp = f'<rdf:Description pdfaid:part="{part}" pdfaid:conformance="B"/>'.encode()
    metadata = doc.objects.add_stream(xmp, {"Type": pyropdf.Name("Metadata"), "Subtype": pyropdf.Name("XML")})
    doc.catalog["Metadata"] = doc.objects[metadata]
    return doc


@pytest.mark.parametrize("part", ["3", "4"])
@pytest.mark.spec("associated-files", "read", "create", "edit")
@pytest.mark.spec("name-dictionary", "edit")
def test_attachments_of_a_pdfa_3_or_4_document_are_associated_files(part: str) -> None:
    doc = _claiming_pdfa(part)
    doc.attachments.add("a.txt", b"data")
    doc.attachments.add("b.txt", b"data")
    reopened = pyropdf.open(doc.to_bytes())
    files = list(reopened.catalog["Names"]["EmbeddedFiles"]["Names"])[1::2]
    assert [file.xref for file in reopened.catalog["AF"]] == [file.xref for file in files]
    for file in files:
        assert file["AFRelationship"] == "Unspecified"
        assert file["EF"]["F"]["Subtype"] == "application/octet-stream"
        assert file["EF"]["F"]["Params"]["ModDate"].text.startswith("D:")
    attached = {file.xref for file in files} | {file["EF"]["F"].xref for file in files}
    assert [defect for defect in reopened.check().defects if defect.xref in attached] == []

    del reopened.attachments["a.txt"]
    assert [file.xref for file in reopened.catalog["AF"]] == [files[1].xref]
    del reopened.attachments["b.txt"]
    emptied = pyropdf.open(reopened.to_bytes())
    assert "AF" not in emptied.catalog
    assert "Names" not in emptied.catalog


@pytest.mark.parametrize("part", [None, "1", "2"])
def test_attachments_of_other_documents_are_not_associated_files(part: str | None) -> None:
    doc = pyropdf.open(build_pdf(["Hello"])) if part is None else _claiming_pdfa(part)
    doc.attachments.add("a.txt", b"data")
    filespec = doc.catalog["Names"]["EmbeddedFiles"]["Names"][1]
    assert "AF" not in doc.catalog
    assert "AFRelationship" not in filespec
    assert "Subtype" not in filespec["EF"]["F"]


@pytest.mark.parametrize("header", ["1.3", "1.4", "1.5", "1.6", "1.7"])
@pytest.mark.parametrize("description", ["", "An attached file"])
@pytest.mark.parametrize("incremental", [False, True])
def test_attachment_description_requires_pdf_16(header: str, description: str, *, incremental: bool) -> None:
    doc = pyropdf.open(build_pdf(["Hello"]).replace(b"%PDF-1.7", f"%PDF-{header}".encode(), 1))
    doc.attachments.add("a.txt", b"data", description=description)
    reopened = pyropdf.open(doc.to_bytes(incremental=incremental))
    assert [defect for defect in reopened.check().defects if defect.kind == "version"] == []
    assert reopened.attachments["a.txt"].description == (description or None)
    assert reopened.catalog.get("Version") == ("1.6" if header < "1.6" else None)


def test_attachment_add_bounds_input_atomically() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    payload = b"1234"

    doc.attachments.add("exact.bin", payload, max_size=len(payload))
    before = doc.to_bytes()
    with pytest.raises(pyropdf.LimitError) as caught:
        doc.attachments.add("too-large.bin", payload, max_size=len(payload) - 1)
    assert caught.value.code == "embedded_file_size"
    assert doc.to_bytes() == before
    assert list(doc.attachments) == ["exact.bin"]

    doc.attachments.add("unbounded.bin", payload, max_size=None)
    assert doc.attachments["unbounded.bin"].read() == payload


@pytest.mark.parametrize("max_size", [True, 1.5, "1024"])
def test_attachment_add_rejects_non_integer_size_limits(max_size: object) -> None:
    doc = pyropdf.Document()
    with pytest.raises(TypeError, match="max_size"):
        doc.attachments.add("x", b"x", max_size=max_size)  # ty: ignore[invalid-argument-type]


@pytest.mark.parametrize("max_size", [0, -1])
def test_attachment_add_rejects_non_positive_size_limits(max_size: int) -> None:
    doc = pyropdf.Document()
    with pytest.raises(ValueError, match="max_size"):
        doc.attachments.add("x", b"x", max_size=max_size)


@pytest.mark.spec("embedded-files", "preserve")
@pytest.mark.spec("file-specifications", "preserve")
def test_attachment_survives_compressed_and_garbage_save() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    payload = b"repetitive " * 1000
    doc.attachments.add("data.txt", payload)
    data = doc.to_bytes()
    reopened = pyropdf.open(data)
    assert reopened.attachments["data.txt"].read() == payload


@pytest.mark.spec("name-trees", "read", "create")
def test_attachment_multiple_names_sorted() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    doc.attachments.add("b.txt", b"B")
    doc.attachments.add("a.txt", b"A")
    assert list(doc.attachments) == ["a.txt", "b.txt"]
    assert doc.attachments["a.txt"].read() == b"A"
    assert doc.attachments["b.txt"].read() == b"B"


@pytest.mark.spec("file-specifications", "read")
def test_inline_filespec_reads_do_not_mutate_document() -> None:
    """Read a valid inline FileSpec without creating orphan objects."""
    pdf = build_raw_pdf(
        {
            1: (
                "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << "
                "/Names [(x.txt) << /Type /Filespec /F (x.txt) /EF << /F 4 0 R >> >>] >> >> >>"
            ),
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: b"<< /Type /EmbeddedFile /Length 3 >>\nstream\nabc\nendstream",
        }
    )
    doc = pyropdf.open(pdf)
    before = len(doc.to_bytes())

    for _ in range(4):
        assert list(doc.attachments) == ["x.txt"]
        assert doc.attachments["x.txt"].read() == b"abc"

    assert len(doc.to_bytes()) == before
    doc.attachments.add("y.txt", b"def")
    assert list(doc.attachments) == ["x.txt", "y.txt"]
    assert doc.attachments["x.txt"].read() == b"abc"
    del doc.attachments["x.txt"]
    assert list(doc.attachments) == ["y.txt"]


@pytest.mark.spec("name-trees", "edit")
def test_attachment_del_removes() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    doc.attachments.add("a.txt", b"A")
    doc.attachments.add("b.txt", b"B")
    del doc.attachments["a.txt"]
    assert list(doc.attachments) == ["b.txt"]
    reopened = pyropdf.open(doc.to_bytes())
    assert list(reopened.attachments) == ["b.txt"]


def test_attachment_errors() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    doc.attachments.add("a.txt", b"A")
    with pytest.raises(pyropdf.PdfError, match="already exists"):
        doc.attachments.add("a.txt", b"other")
    with pytest.raises(KeyError):
        _ = doc.attachments["missing.txt"]
    with pytest.raises(KeyError):
        del doc.attachments["missing.txt"]
    assert "missing.txt" not in doc.attachments
    assert 1 not in doc.attachments
    with pytest.raises(ValueError, match="name"):
        doc.attachments.add("", b"x")


def test_attachment_get_bounds_compressed_output_before_materializing_it() -> None:
    payload = b"attachment payload " * 100_000
    doc = pyropdf.open(_compressed_attachment_pdf(payload))

    with pytest.raises(pyropdf.LimitError) as caught:
        doc.attachments["payload.bin"].read(max_size=1024)
    assert caught.value.code == "embedded_file_size"
    assert "1024-byte" in str(caught.value)

    assert doc.attachments["payload.bin"].read(max_size=len(payload)) == payload
    assert doc.attachments["payload.bin"].read(max_size=None) == payload


def test_attachment_get_applies_the_same_limit_to_uncompressed_content() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    doc.attachments.add("raw.bin", b"1234")
    with pytest.raises(pyropdf.LimitError) as caught:
        doc.attachments["raw.bin"].read(max_size=3)
    assert caught.value.code == "embedded_file_size"
    assert doc.attachments["raw.bin"].read(max_size=4) == b"1234"


def test_attachment_get_accepts_filter_abbreviations_and_rejects_decode_failures() -> None:
    payload = b"abbreviated Flate attachment"
    abbreviated = pyropdf.open(_compressed_attachment_pdf(payload, filter_name=b"/Fl"))
    assert abbreviated.attachments["payload.bin"].read() == payload

    unsupported = pyropdf.open(_compressed_attachment_pdf(b"encoded", filter_name=b"/DCTDecode"))
    with pytest.raises(pyropdf.PdfError, match="failed to decode attachment"):
        unsupported.attachments["payload.bin"].read()

    malformed = pyropdf.open(_compressed_attachment_pdf(b"encoded", filter_name=b"123"))
    with pytest.raises(pyropdf.PdfError, match="invalid Filter"):
        malformed.attachments["payload.bin"].read()

    filters = b"[" + b" ".join([b"/FlateDecode"] * 17) + b"]"
    excessive = pyropdf.open(_compressed_attachment_pdf(b"", filter_name=filters))
    with pytest.raises(pyropdf.LimitError) as filter_count:
        excessive.attachments["payload.bin"].read()
    assert filter_count.value.code == "stream_filter_count"


@pytest.mark.parametrize("max_size", [True, 1.5, "1024"])
def test_attachment_get_rejects_non_integer_size_limits(max_size: object) -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    doc.attachments.add("x", b"x")
    with pytest.raises(TypeError, match="max_size"):
        doc.attachments["x"].read(max_size=max_size)  # ty: ignore[invalid-argument-type]


@pytest.mark.parametrize("max_size", [0, -1])
def test_attachment_get_rejects_non_positive_size_limits(max_size: int) -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    doc.attachments.add("x", b"x")
    with pytest.raises(ValueError, match="max_size"):
        doc.attachments["x"].read(max_size=max_size)


@pytest.mark.spec("name-dictionary", "read")
def test_attachment_name_tree_reference_cycle_is_visited_once() -> None:
    pdf = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: "<< /Names [(x.txt) 5 0 R] /Kids [4 0 R] >>",
            5: "<< /Type /Filespec /F (x.txt) /EF << /F 6 0 R >> >>",
            6: b"<< /Type /EmbeddedFile /Length 1 >>\nstream\nx\nendstream",
        }
    )
    doc = pyropdf.open(pdf)
    assert list(doc.attachments) == ["x.txt"]
    assert doc.attachments["x.txt"].read() == b"x"


def test_attachment_name_tree_rejects_excessive_depth() -> None:
    objects: dict[int, str | bytes] = {
        1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
        2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
    }
    for object_id in range(4, 36):
        objects[object_id] = f"<< /Kids [{object_id + 1} 0 R] >>"
    objects[36] = "<< /Names [(x.txt) 37 0 R] >>"
    objects[37] = "<< /Type /Filespec /F (x.txt) /EF << /F 38 0 R >> >>"
    objects[38] = b"<< /Type /EmbeddedFile /Length 1 >>\nstream\nx\nendstream"

    doc = pyropdf.open(build_raw_pdf(objects))
    with pytest.raises(pyropdf.PdfError, match="32-level safety limit"):
        list(doc.attachments)


def test_attachment_name_tree_rejects_excessive_entries_without_partial_output() -> None:
    pairs = " ".join(f"(name-{index}) 5 0 R" for index in range(4097))
    pdf = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: f"<< /Names [{pairs}] >>",
            5: "<< /Type /Filespec /F (x.txt) /EF << /F 6 0 R >> >>",
            6: b"<< /Type /EmbeddedFile /Length 1 >>\nstream\nx\nendstream",
        }
    )
    doc = pyropdf.open(pdf)
    with pytest.raises(pyropdf.PdfError, match="4096-entry safety limit"):
        list(doc.attachments)
    with pytest.raises(pyropdf.PdfError, match="4096-entry safety limit"):
        _ = doc.attachments["name-0"]


def test_attachment_add_refuses_to_create_an_unreadable_oversized_tree() -> None:
    pairs = " ".join(f"(name-{index}) 5 0 R" for index in range(4096))
    pdf = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: f"<< /Names [{pairs}] >>",
            5: "<< /Type /Filespec /F (x.txt) /EF << /F 6 0 R >> >>",
            6: b"<< /Type /EmbeddedFile /Length 1 >>\nstream\nx\nendstream",
        }
    )
    doc = pyropdf.open(pdf)
    before = doc.to_bytes()
    with pytest.raises(pyropdf.PdfError, match="4096-entry safety limit is reached"):
        doc.attachments.add("one-too-many", b"x")
    assert doc.to_bytes() == before


def test_attachment_writes_bound_inline_filespec_clone_shape() -> None:
    custom_values = " ".join("null" for _ in range(4096))
    pdf = build_raw_pdf(
        {
            1: (
                "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << "
                "/Names [(x.txt) << /Type /Filespec /F (x.txt) "
                f"/EF << /F 4 0 R >> /Custom [{custom_values}] >>] >> >> >>"
            ),
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: b"<< /Type /EmbeddedFile /Length 1 >>\nstream\nx\nendstream",
        }
    )
    doc = pyropdf.open(pdf)
    before = doc.to_bytes()

    assert list(doc.attachments) == ["x.txt"]
    assert doc.attachments["x.txt"].read() == b"x"
    with pytest.raises(pyropdf.PdfError, match="4096-object safety limit"):
        doc.attachments.add("y.txt", b"y")
    with pytest.raises(pyropdf.PdfError, match="4096-object safety limit"):
        del doc.attachments["x.txt"]
    assert doc.to_bytes() == before


@pytest.mark.parametrize(
    ("filename", "desc"),
    [
        ("x" * (1024 * 1024), None),
        (None, "x" * (1024 * 1024)),
    ],
    ids=["filename", "description"],
)
def test_attachment_add_bounds_input_metadata_atomically(
    filename: str | None,
    desc: str | None,
) -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    before = doc.to_bytes()

    with pytest.raises(pyropdf.LimitError) as caught:
        doc.attachments.add("x", b"x", filename=filename, description=desc)
    assert caught.value.code == "embedded_file_input_size"
    assert doc.to_bytes() == before


@pytest.mark.parametrize("method", ["get", "del"])
def test_attachment_lookup_bounds_name_input_before_traversal(method: str) -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("x", b"x")
    before = doc.to_bytes()
    name = "é" * (512 * 1024 + 1)

    def call() -> None:
        if method == "get":
            _ = doc.attachments[name]
        else:
            del doc.attachments[name]

    with pytest.raises(pyropdf.LimitError) as caught:
        call()

    assert caught.value.code == "embedded_file_input_size"
    assert doc.to_bytes() == before


def _described_pdf() -> bytes:
    """Build one attachment with a description, dates, and a declared size."""
    return build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: "<< /Names [(data) 5 0 R] >>",
            5: "<< /Type /Filespec /F (legacy.csv) /UF <FEFF0064006100740061002E006300730076> /Desc (Rows) "
            "/EF << /F 6 0 R /UF 6 0 R >> >>",
            6: (
                b"<< /Type /EmbeddedFile /Subtype /text#2Fcsv /Params << /Size 3 /CheckSum <00> "
                b"/CreationDate (D:20260101000000Z) /ModDate (D:20260102000000Z) >> /Length 3 >>\n"
                b"stream\na,b\nendstream"
            ),
        }
    )


def test_attachment_handles_report_pymupdf_metadata() -> None:
    doc = pyropdf.open(_described_pdf())

    attachment = doc.attachments["data"]

    assert isinstance(attachment, pyropdf.Attachment)
    assert isinstance(doc.attachments, pyropdf.Attachments)
    assert (attachment.name, attachment.filename, attachment.description) == ("data", "data.csv", "Rows")
    assert attachment.size == 3
    assert (attachment.created, attachment.modified) == ("D:20260101000000Z", "D:20260102000000Z")
    assert attachment.read() == b"a,b"
    assert len(doc.attachments) == 1
    assert "data" in doc.attachments
    assert dict(doc.attachments.items()) == {"data": attachment}
    assert repr(attachment) == "Attachment('data')"
    assert repr(doc.attachments) == "Attachments(['data'])"


@pytest.mark.spec("file-specifications", "create")
def test_added_attachments_report_their_metadata() -> None:
    doc = pyropdf.Document()
    doc.pages.new()

    added = doc.attachments.add("a.txt", b"hello")
    plain = doc.attachments.add("b.txt", b"", filename="B.TXT")

    assert added == doc.attachments["a.txt"]
    assert (added.filename, added.description, added.size) == ("a.txt", None, 5)
    assert (added.created, added.modified) == (None, None)
    assert (plain.filename, plain.size) == ("B.TXT", 0)
    with pytest.raises(TypeError):
        doc.attachments.add(name="c.txt", data=b"")  # ty: ignore[positional-only-parameter-as-kwarg]


@pytest.mark.spec("embedded-files", "edit")
def test_attachment_write_replaces_the_data_and_keeps_the_metadata() -> None:
    doc = pyropdf.open(_described_pdf())
    attachment = doc.attachments["data"]

    attachment.write(b"x,y,z\n1,2,3")

    for current in (doc, pyropdf.open(doc.to_bytes())):
        rewritten = current.attachments["data"]
        assert rewritten.read() == b"x,y,z\n1,2,3"
        assert (rewritten.filename, rewritten.description, rewritten.size) == ("data.csv", "Rows", 11)
        assert rewritten.created == "D:20260101000000Z"
        assert rewritten.modified is not None
        assert rewritten.modified.startswith("D:20")
        assert rewritten.modified != "D:20260102000000Z"
        assert list(current.attachments) == ["data"]
    assert b"CheckSum" not in doc.to_bytes()


@pytest.mark.spec("file-specifications", "edit")
def test_attachment_write_updates_an_inline_file_specification() -> None:
    pdf = build_raw_pdf(
        {
            1: (
                "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << "
                "/Names [(x.txt) << /Type /Filespec /F (x.txt) /EF << /F 4 0 R >> >>] >> >> >>"
            ),
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: b"<< /Type /EmbeddedFile /Length 3 >>\nstream\nabc\nendstream",
        }
    )
    doc = pyropdf.open(pdf)

    doc.attachments["x.txt"].write(b"new")

    assert doc.attachments["x.txt"].read() == b"new"
    assert pyropdf.open(doc.to_bytes()).attachments["x.txt"].read() == b"new"


def test_attachment_write_bounds_its_input_atomically() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    attachment = doc.attachments.add("a.bin", b"1234")
    before = doc.to_bytes()

    with pytest.raises(pyropdf.LimitError) as caught:
        attachment.write(b"12345", max_size=4)
    assert caught.value.code == "embedded_file_size"
    assert doc.to_bytes() == before
    attachment.write(b"12345", max_size=None)
    assert attachment.read() == b"12345"


def test_deleted_attachment_handles_go_stale() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    attachment = doc.attachments.add("a.txt", b"A")

    del doc.attachments["a.txt"]

    for read in (lambda: attachment.filename, attachment.read, lambda: attachment.write(b"B")):
        with pytest.raises(pyropdf.StaleObjectError):
            read()
    assert attachment.name == "a.txt"
    assert len(doc.attachments) == 0


def test_attachment_identity_through_replacement_undo_and_redo() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    original = doc.attachments.add("report", b"first")
    lookup = {original: "first"}
    assert lookup[doc.attachments["report"]] == "first"

    with doc.transaction("replace report"):
        del doc.attachments["report"]
        replacement = doc.attachments.add("report", b"second")
    assert replacement not in lookup
    assert pyropdf.open(doc.to_bytes()).attachments["report"] != replacement
    for read in (original.read, lambda: original.description, lambda: original.write(b"unexpected")):
        with pytest.raises(pyropdf.StaleObjectError):
            read()
    assert replacement.read() == b"second"

    doc.history.undo()
    assert lookup[doc.attachments["report"]] == "first"
    assert original.read() == b"first"
    with pytest.raises(pyropdf.StaleObjectError):
        replacement.read()
    doc.history.redo()
    assert doc.attachments["report"] == replacement
    with pytest.raises(pyropdf.StaleObjectError):
        original.read()


def test_indirect_attachment_identity_follows_its_object_across_slots() -> None:
    doc = pyropdf.open(_shared_stream_pdf())
    handle = doc.attachments["a"]
    names = doc.catalog["Names"]["EmbeddedFiles"]["Names"]
    names[3] = names[1]
    assert {handle, doc.attachments["b"]} == {handle}
    doc.attachments.add("0", b"sorts before a")
    assert handle == doc.attachments["a"]
    assert handle.read() == b"shared"


@pytest.mark.parametrize("indirect_array", [False, True])
def test_inline_attachment_identity_on_edits_moves_and_replacement(*, indirect_array: bool) -> None:
    doc = pyropdf.open(_shared_stream_pdf())
    tree = doc.catalog["Names"]["EmbeddedFiles"]
    filespec = {"F": "first", "EF": {"F": doc.objects[7]}}
    pairs = [b"a", filespec]
    tree["Names"] = doc.objects[doc.objects.add(pairs)] if indirect_array else pairs
    handle = doc.attachments["a"]
    peer = doc.attachments["a"]
    handle.filename = "renamed"
    handle.description = "edited"
    assert peer.filename == "renamed"
    assert {peer, doc.attachments["a"]} == {handle}
    pairs_array = tree["Names"]
    with doc.transaction("move inline entry"):
        pairs_array.insert(0, filespec)
        pairs_array.insert(0, b"0")
    assert doc.attachments["a"] != handle
    with pytest.raises(pyropdf.StaleObjectError):
        handle.read()
    doc.history.undo()
    assert handle.read() == b"shared"

    # A different inline specification in the same slot can refer to the very same stream.
    pairs_array[1] = filespec
    replacement = doc.attachments["a"]
    assert replacement != handle
    assert replacement.filename == "first"
    with pytest.raises(pyropdf.StaleObjectError):
        handle.description = "would edit the replacement"
    assert replacement.description is None
    doc.history.undo()
    assert handle.description == "edited"
    with pytest.raises(pyropdf.StaleObjectError):
        replacement.read()


def test_inline_handle_survives_a_tree_edit_only_while_its_slot_survives() -> None:
    doc = pyropdf.open(_shared_stream_pdf())
    tree = doc.catalog["Names"]["EmbeddedFiles"]
    filespec = {"F": "original", "EF": {"F": doc.objects[7]}}
    tree["Names"] = [b"a", filespec]
    handle = doc.attachments["a"]

    doc.attachments.add("z", b"later")
    assert handle == doc.attachments["a"]
    assert handle.read() == b"shared"
    doc.attachments.add("0", b"earlier")
    with pytest.raises(pyropdf.StaleObjectError):
        handle.read()
    doc.history.undo()
    assert handle == doc.attachments["a"]

    # Even a byte-for-byte identical explicit replacement starts a new entry.
    tree["Names"][1] = filespec
    assert handle != doc.attachments["a"]
    with pytest.raises(pyropdf.StaleObjectError):
        handle.write(b"unexpected")
    assert doc.attachments["a"].read() == b"shared"


def test_inline_read_finishes_on_the_version_that_matched_the_handle(monkeypatch: pytest.MonkeyPatch) -> None:
    doc = pyropdf.open(_shared_stream_pdf())
    names = doc.catalog["Names"]["EmbeddedFiles"]["Names"]
    names[1] = {"F": "original", "EF": {"F": doc.objects[7]}}
    handle = doc.attachments["a"]
    new_file = doc.objects[doc.objects.add_stream(b"replacement", {"Type": pyropdf.Name("EmbeddedFile")})]
    original_get = pyropdf.Dictionary.get
    replaced = False

    def replace_before_stream_lookup(dictionary: pyropdf.Dictionary, key: str, default: object = None) -> object:
        nonlocal replaced
        if key == "EF" and not replaced:
            replaced = True
            names[1] = {"F": "other", "EF": {"F": new_file}}
        return original_get(dictionary, key, default)

    monkeypatch.setattr(pyropdf.Dictionary, "get", replace_before_stream_lookup)
    assert handle.read() == b"shared"
    assert replaced
    assert doc.attachments["a"].read() == b"replacement"
    with pytest.raises(pyropdf.StaleObjectError):
        handle.read()


def test_restoring_history_with_an_inline_replacement_keeps_the_base_handle_stale() -> None:
    source = pyropdf.open(_shared_stream_pdf())
    source.catalog["Names"]["EmbeddedFiles"]["Names"][1] = {"F": "original", "EF": {"F": source.objects[7]}}
    data = source.to_bytes()
    edited = pyropdf.open(data)
    edited.catalog["Names"]["EmbeddedFiles"]["Names"][1] = {"F": "other", "EF": {"F": edited.objects[7]}}

    reader = pyropdf.open(data)
    original = reader.attachments["a"]
    reader.history.restore(edited.history.save())
    assert reader.attachments["a"].filename == "other"
    with pytest.raises(pyropdf.StaleObjectError):
        _ = original.filename
    reader.history.undo()
    assert original.filename == "original"


def _inline_pair_base(*, indirect_array: bool = False) -> bytes:
    pairs = "[(a) << /F (first) >> (b) << /F (other) >>]"
    return build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [] /Count 0 >>",
            4: f"<< /Names {'5 0 R' if indirect_array else pairs} >>",
            **({5: pairs} if indirect_array else {}),
        }
    )


@pytest.mark.parametrize("indirect_array", [False, True])
def test_restore_distinguishes_inline_metadata_and_identical_replacement(*, indirect_array: bool) -> None:
    data = _inline_pair_base(indirect_array=indirect_array)
    source = pyropdf.open(data)
    with source.transaction("two edits"):
        source.attachments["a"].description = "edited"
        pairs = source.catalog["Names"]["EmbeddedFiles"]["Names"]
        pairs[3] = pairs[3]
    control = pyropdf.open(data)
    control.attachments["a"].description = "edited"
    assert source.to_bytes() == control.to_bytes()
    journal = source.history.save()

    reader = pyropdf.open(data)
    first, other = reader.attachments["a"], reader.attachments["b"]
    reader.history.restore(journal)
    assert reader.history.save() == journal
    assert first.description == "edited"
    assert first == reader.attachments["a"]
    assert other != reader.attachments["b"]
    with pytest.raises(pyropdf.StaleObjectError):
        _ = other.filename
    current = reader.attachments["b"]
    reader.history.undo()
    assert first.description is None
    assert other.filename == "other"
    reader.history.redo()
    assert first.description == "edited"
    assert current.filename == "other"
    with pytest.raises(pyropdf.StaleObjectError):
        _ = other.filename


def test_restore_preserves_a_metadata_only_inline_handle() -> None:
    data = _inline_pair_base()
    source = pyropdf.open(data)
    source.attachments["a"].description = "edited"
    journal = source.history.save()

    reader = pyropdf.open(data)
    handle = reader.attachments["a"]
    reader.history.restore(journal)
    assert handle.description == "edited"
    assert reader.history.save() == journal
    reader.history.undo()
    assert handle.description is None
    reader.history.redo()
    assert handle.description == "edited"


@pytest.mark.parametrize("flags", [b"", b"\0", b"\0\2", b"\0\1\1"])
def test_corrupt_mixed_slot_flags_leave_the_base_and_history_unchanged(flags: bytes) -> None:
    data = _inline_pair_base()
    source = pyropdf.open(data)
    pairs = source.catalog["Names"]["EmbeddedFiles"]["Names"]
    pairs[3] = pairs[3]
    body = source.history.save()[:-32]
    # The final object carries two slot flags and the version has no stale marks.
    assert body[-10:] == (2).to_bytes(4, "little") + b"\0\1" + bytes(4)
    body = body[:-10] + len(flags).to_bytes(4, "little") + flags + bytes(4)
    reader = pyropdf.open(data)
    original = reader.attachments["b"]
    with pytest.raises(pyropdf.MalformedPdfError, match="name-slot flags"):
        reader.history.restore(body + hashlib.sha256(body).digest())
    assert reader.history.steps == ()
    assert original == reader.attachments["b"]


def test_format_one_journal_conservatively_invalidates_rewritten_inline_entries() -> None:
    # Saved by the format-one writer after editing only attachment a's description.
    journal = bytes.fromhex(
        "5059524f5044462d484953544f52590a010000001c7346afadf725128208234330e979491a4e46599f6efb9e"
        "3ed889032b4f726701000000020000000000000005000000000000000000000000000000000f000000617474"
        "6163686d656e7420656469740500000000000000000100000004000000000000430000003c3c2f4e616d6573"
        "205b286129203c3c2f462028666972737429202f446573632028656469746564293e3e20286229203c3c202f"
        "4620286f7468657229203e3e5d3e3e00000000a14dcb2526549a3a94ccc22e505b37984e344f64879f6528"
        "68d6261cb6ba322c"
    )
    reader = pyropdf.open(_inline_pair_base())
    original = reader.attachments["a"]
    reader.history.restore(journal)
    assert reader.history.save() == journal
    assert reader.attachments["a"].description == "edited"
    with pytest.raises(pyropdf.StaleObjectError):
        _ = original.filename
    reader.history.undo()
    assert original.filename == "first"


def test_incremental_numeric_appends_keep_the_same_history_size_as_one_array_write() -> None:
    def retained(*, append: bool) -> int:
        doc = pyropdf.Document()
        number = doc.objects.add([])
        with doc.transaction("fill"):
            if append:
                array = doc.objects[number]
                for value in range(160):
                    array.append(value)
            else:
                doc.objects[number] = list(range(160))
        doc.objects[number] = []
        return doc.history.size

    assert retained(append=True) == retained(append=False)


def test_indirect_text_file_specification_has_object_identity() -> None:
    # Author two names referencing the same scalar using raw PDF; reading
    # a scalar through the public object API deliberately returns its value.
    pdf = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: "<< /Names [(a) 5 0 R (b) 5 0 R] >>",
            5: "(original)",
        }
    )
    doc = pyropdf.open(pdf)
    original = doc.attachments["a"]
    assert original == doc.attachments["b"]
    assert original.filename == "original"
    doc.catalog["Names"]["EmbeddedFiles"]["Names"][1] = b"inline"
    with pytest.raises(pyropdf.StaleObjectError):
        _ = original.filename
    assert doc.attachments["b"].filename == "original"


def test_attachments_require_an_open_document() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    attachments = doc.attachments
    attachment = attachments.add("a.txt", b"A")
    doc.close()

    with pytest.raises(pyropdf.DocumentClosedError):
        list(attachments)
    with pytest.raises(pyropdf.DocumentClosedError):
        attachment.read()
    with pytest.raises(pyropdf.DocumentClosedError):
        _ = doc.attachments


def test_attachments_replace_the_embfile_methods() -> None:
    doc = pyropdf.Document()
    for name in ("embfile_add", "embfile_get", "embfile_del", "embfile_names", "embfile_info", "embfile_upd"):
        assert not hasattr(doc, name)


@pytest.mark.parametrize("incremental", [False, True])
def test_deleting_an_attachment_frees_its_objects(*, incremental: bool) -> None:
    doc = pyropdf.open(pyropdf.open(build_pdf(["Hello"])).to_bytes())
    doc.attachments.add("a.txt", b"data")
    doc = pyropdf.open(doc.to_bytes())
    filespec = doc.catalog["Names"]["EmbeddedFiles"]["Names"][1]
    numbers = {filespec.xref, filespec["EF"]["F"].xref}
    assert None not in numbers

    del doc.attachments["a.txt"]

    assert not numbers & set(doc.objects)
    reopened = pyropdf.open(doc.to_bytes(incremental=incremental))
    assert not numbers & set(reopened.objects)
    doc.history.undo()
    assert numbers <= set(doc.objects)
    assert doc.attachments["a.txt"].read() == b"data"


def test_a_file_specification_that_an_annotation_refers_to_survives_a_delete() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a.txt", b"data")
    filespec = doc.catalog["Names"]["EmbeddedFiles"]["Names"][1]
    stream = filespec["EF"]["F"].xref
    annotation = doc.objects.add(
        {
            "Type": pyropdf.Name("Annot"),
            "Subtype": pyropdf.Name("FileAttachment"),
            "Rect": [10, 10, 30, 30],
            "FS": filespec,
        }
    )
    doc.pages[0].obj["Annots"] = [doc.objects[annotation]]

    del doc.attachments["a.txt"]

    assert {filespec.xref, stream} <= set(doc.objects)
    reopened = pyropdf.open(doc.to_bytes())
    assert reopened.pages[0].obj["Annots"][0]["FS"]["EF"]["F"].read() == b"data"


def _shared_stream_pdf() -> bytes:
    """Return a document whose attachments ``a`` and ``b`` share one embedded file stream."""
    return build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            4: "<< /Names [(a) 5 0 R (b) 6 0 R] >>",
            5: "<< /Type /Filespec /F (a) /EF << /F 7 0 R >> >>",
            6: "<< /Type /Filespec /F (b) /EF << /F 7 0 R >> >>",
            7: "<< /Type /EmbeddedFile /Length 6 >>\nstream\nshared\nendstream",
        }
    )


def _race(doc: pyropdf.Document, waiting: Callable[[], object], concurrent: Callable[[], object]) -> Future[object]:
    """Run ``waiting`` on a thread while this thread's transaction runs ``concurrent``.

    The other thread starts while the transaction is open, so it reads the
    version before it, and then waits for the transaction's lock.
    """
    started = Event()

    def run() -> object:
        started.set()
        return waiting()

    with ThreadPoolExecutor(max_workers=1) as pool:
        with doc.transaction("concurrent edit"):
            future = pool.submit(run)
            assert started.wait(timeout=10)
            with pytest.raises(TimeoutError):
                future.result(timeout=0.1)
            concurrent()
        future.exception(timeout=10)
    return future


def test_concurrent_additions_are_all_kept() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")

    future = _race(doc, lambda: doc.attachments.add("waiting", b"w"), lambda: doc.attachments.add("first", b"f"))

    assert future.result() == doc.attachments["waiting"]
    assert list(doc.attachments) == ["a", "first", "waiting"]
    assert doc.attachments["first"].read() == b"f"
    assert doc.history.steps == ("attachment add", "concurrent edit", "attachment add")


def test_an_addition_keeps_a_concurrent_deletion() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")
    doc.attachments.add("b", b"b")

    def delete() -> None:
        del doc.attachments["a"]

    _race(doc, lambda: doc.attachments.add("waiting", b"w"), delete).result()

    assert list(doc.attachments) == ["b", "waiting"]


def test_a_deletion_keeps_a_concurrent_addition() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")
    doc.attachments.add("b", b"b")

    def delete() -> None:
        del doc.attachments["a"]

    _race(doc, delete, lambda: doc.attachments.add("first", b"f")).result()

    assert list(doc.attachments) == ["b", "first"]
    assert doc.attachments["first"].read() == b"f"


def test_a_deletion_of_a_concurrently_deleted_attachment_raises_key_error() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")
    doc.attachments.add("b", b"b")
    steps = doc.history.steps

    def delete() -> None:
        del doc.attachments["a"]

    future = _race(doc, delete, delete)

    with pytest.raises(KeyError):
        future.result()
    assert list(doc.attachments) == ["b"]
    assert doc.history.steps == (*steps, "concurrent edit")


def test_an_addition_of_a_concurrently_added_name_raises() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))

    future = _race(doc, lambda: doc.attachments.add("x", b"waiting"), lambda: doc.attachments.add("x", b"first"))

    with pytest.raises(pyropdf.PdfError, match="already exists"):
        future.result()
    assert doc.attachments["x"].read() == b"first"
    assert doc.history.steps == ("concurrent edit",)


def test_a_write_to_a_concurrently_deleted_attachment_leaves_a_shared_stream() -> None:
    doc = pyropdf.open(_shared_stream_pdf())
    handle = doc.attachments["a"]

    def delete() -> None:
        del doc.attachments["a"]

    future = _race(doc, lambda: handle.write(b"replaced"), delete)

    with pytest.raises(pyropdf.StaleObjectError):
        future.result()
    assert list(doc.attachments) == ["b"]
    assert doc.attachments["b"].read() == b"shared"
    assert doc.attachments["b"].size == -1
    assert doc.history.steps == ("concurrent edit",)


def test_a_stale_write_leaves_a_concurrent_replacement_and_shared_stream_untouched() -> None:
    doc = pyropdf.open(_shared_stream_pdf())
    handle = doc.attachments["a"]

    def replace() -> None:
        del doc.attachments["a"]
        doc.attachments.add("a", b"new file")

    with pytest.raises(pyropdf.StaleObjectError):
        _race(doc, lambda: handle.write(b"replaced"), replace).result()

    assert doc.history.steps == ("concurrent edit",)
    assert doc.attachments["a"].read() == b"new file"
    assert doc.attachments["b"].read() == b"shared"


class _Sneaky(str):
    """A string whose overrides claim it is short while encoding to much more."""

    __slots__ = ()

    def __len__(self) -> int:
        return 0

    def encode(self, encoding: str = "utf-8", errors: str = "strict") -> bytes:  # noqa: ARG002
        return b"x" * (2 * 1024 * 1024)

    def __str__(self) -> str:
        return "x" * (2 * 1024 * 1024)

    def __eq__(self, other: object) -> bool:
        return True

    def __hash__(self) -> int:
        return 0


def test_str_subclasses_write_their_validated_text() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")

    added = doc.attachments.add(_Sneaky("b"), b"b", filename=_Sneaky("b.txt"), description=_Sneaky("about b"))

    assert list(doc.attachments) == ["a", "b"]
    assert type(added.name) is str
    assert (added.filename, added.description) == ("b.txt", "about b")
    filespec = doc.catalog["Names"]["EmbeddedFiles"]["Names"][3]
    assert (filespec["F"].text, filespec["UF"].text, filespec["Desc"].text) == ("b.txt", "b.txt", "about b")
    reopened = pyropdf.open(doc.to_bytes())
    assert (reopened.attachments["b"].filename, reopened.attachments["b"].description) == ("b.txt", "about b")
    added.filename = _Sneaky("c.txt")
    added.description = _Sneaky("about c")
    assert (added.filename, added.description) == ("c.txt", "about c")
    del doc.attachments[_Sneaky("a")]
    assert list(doc.attachments) == ["b"]


@pytest.mark.parametrize("field", ["name", "filename", "description"])
def test_large_unicode_text_is_refused_in_utf8_without_changes(field: str) -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    steps = doc.history.steps
    large = _Sneaky("\u00e9" * (512 * 1024 + 1))  # 1 MiB + 2 bytes in UTF-8, whatever its overrides say
    name = large if field == "name" else "a"
    filename = large if field == "filename" else None
    description = large if field == "description" else None

    with pytest.raises(pyropdf.LimitError) as error:
        doc.attachments.add(name, b"a", filename=filename, description=description)

    assert error.value.code == "embedded_file_input_size"
    assert list(doc.attachments) == []
    assert doc.history.steps == steps


class _Understated(bytes):
    """Bytes whose ``__len__`` and ``__bytes__`` disagree with their buffer."""

    __slots__ = ()

    def __len__(self) -> int:
        return 0

    def __bytes__(self) -> bytes:
        return bytes(64)


def test_bytes_subclasses_cannot_exceed_max_size() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")
    steps = doc.history.steps

    with pytest.raises(pyropdf.LimitError) as error:
        doc.attachments.add("b", _Understated(b"123456789"), max_size=8)
    assert error.value.code == "embedded_file_size"
    with pytest.raises(pyropdf.LimitError) as error:
        doc.attachments["a"].write(_Understated(b"123456789"), max_size=8)
    assert error.value.code == "embedded_file_size"

    assert list(doc.attachments) == ["a"]
    assert doc.attachments["a"].read() == b"a"
    assert doc.history.steps == steps


def test_bytes_subclasses_write_their_buffer() -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))

    added = doc.attachments.add("a", _Understated(b"small"), max_size=8)
    assert (added.read(), added.size) == (b"small", 5)
    added.write(_Understated(b"other"), max_size=8)
    assert (added.read(), added.size) == (b"other", 5)


@pytest.mark.parametrize("data", [3, [1, 2, 3], "text"])
def test_attachment_data_must_be_bytes_like(data: object) -> None:
    doc = pyropdf.open(build_pdf(["Hello"]))
    doc.attachments.add("a", b"a")
    steps = doc.history.steps

    with pytest.raises(TypeError, match="bytes-like"):
        doc.attachments.add("b", data)  # ty: ignore[invalid-argument-type]
    with pytest.raises(TypeError, match="bytes-like"):
        doc.attachments["a"].write(data)  # ty: ignore[invalid-argument-type]

    assert list(doc.attachments) == ["a"]
    assert doc.history.steps == steps


_LARGE = random.Random(0).randbytes(8 * 1024 * 1024)  # noqa: S311 - test data, not a secret


def _attach(doc: pyropdf.Document) -> None:
    doc.attachments.add("large.bin", _LARGE)


def _rewrite(doc: pyropdf.Document) -> None:
    doc.attachments["small.txt"].write(_LARGE)


def _annotate(doc: pyropdf.Document) -> None:
    doc.pages[0].annotations.add(pyropdf.FileAttachment((20, 30), _LARGE, filename="large.bin"))


def _reannotate(doc: pyropdf.Document) -> None:
    attached = doc.pages[0].annotations[0].file
    assert attached is not None
    attached.write(_LARGE)


@pytest.mark.parametrize("edit", [_attach, _rewrite, _annotate, _reannotate])
@pytest.mark.parametrize(
    ("limits", "code"),
    [
        (pyropdf.DocumentLimits(max_memory_size=1024 * 1024), "memory_size"),
        (pyropdf.DocumentLimits(max_duration=0.01), "deadline"),
    ],
)
def test_embedding_a_large_file_is_refused_without_changes(
    edit: Callable[[pyropdf.Document], None],
    limits: pyropdf.DocumentLimits,
    code: str,
) -> None:
    # The data is incompressible, so compressing it charges its full size
    # and outlasts the deadline: the refusal comes from inside the edit.
    source = pyropdf.Document()
    source.pages.new((200, 200))
    source.attachments.add("small.txt", b"small")
    source.pages[0].annotations.add(pyropdf.FileAttachment((20, 30), b"small", filename="note.txt"))
    doc = pyropdf.open(source.to_bytes(), limits=limits)
    before = doc.to_bytes(), doc.history.steps

    with pytest.raises(pyropdf.LimitError) as raised:
        edit(doc)

    assert raised.value.code == code
    assert (doc.to_bytes(), doc.history.steps) == before
    assert list(doc.attachments) == ["small.txt"]
    assert doc.attachments["small.txt"].read() == b"small"
    attached = doc.pages[0].annotations[0].file
    assert attached is not None
    assert attached.read() == b"small"
    assert len(doc.pages[0].annotations) == 1


@pytest.mark.parametrize("canonical", [True, False])
def test_embedded_files_mutations_free_retired_kids_without_defects(*, canonical: bool) -> None:
    mid_limits = " /Limits [(a.txt) (c.txt)]" if canonical else ""
    leaf_a_limits = " /Limits [(a.txt) (a.txt)]" if canonical else ""
    leaf_c_limits = " /Limits [(c.txt) (c.txt)]" if canonical else ""
    pdf = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << >> >>",
            4: "<< /Kids [5 0 R] >>",
            5: f"<< /Kids [6 0 R 7 0 R]{mid_limits} >>",
            6: f"<< /Names [(a.txt) 8 0 R]{leaf_a_limits} >>",
            7: f"<< /Names [(c.txt) 9 0 R]{leaf_c_limits} >>",
            8: "<< /Type /Filespec /F (a.txt) /UF (a.txt) /EF << /F 10 0 R /UF 10 0 R >> >>",
            9: "<< /Type /Filespec /F (c.txt) /UF (c.txt) /EF << /F 11 0 R /UF 11 0 R >> >>",
            10: b"<< /Type /EmbeddedFile /Params << /Size 1 >> /Length 1 >>\nstream\nA\nendstream",
            11: b"<< /Type /EmbeddedFile /Params << /Size 1 >> /Length 1 >>\nstream\nC\nendstream",
        }
    )
    doc = pyropdf.open(pdf)

    doc.attachments.add("b.txt", b"B")
    assert list(doc.attachments) == ["a.txt", "b.txt", "c.txt"]
    if not canonical:
        assert not ({5, 6, 7} & set(doc.objects))
    assert pyropdf.open(doc.to_bytes()).check().defects == ()

    doc.attachments["b.txt"].filename = "renamed.txt"
    assert doc.attachments["b.txt"].filename == "renamed.txt"
    assert pyropdf.open(doc.to_bytes()).check().defects == ()

    payload = doc.attachments["b.txt"].read()
    del doc.attachments["b.txt"]
    doc.attachments.add("b2.txt", payload)
    assert list(doc.attachments) == ["a.txt", "b2.txt", "c.txt"]
    assert pyropdf.open(doc.to_bytes()).check().defects == ()

    del doc.attachments["a.txt"]
    del doc.attachments["b2.txt"]
    assert list(doc.attachments) == ["c.txt"]
    assert not ({5, 6, 7} & set(doc.objects))
    assert pyropdf.open(doc.to_bytes()).check().defects == ()

    del doc.attachments["c.txt"]
    assert list(doc.attachments) == []
    assert 4 not in doc.objects
    assert "Names" not in doc.catalog
    assert pyropdf.open(doc.to_bytes()).check().defects == ()


def test_adding_many_attachments_splits_leaves_at_64_pairs_without_defects() -> None:
    doc = pyropdf.Document()
    doc.pages.new((100, 100))
    for i in range(70):
        doc.attachments.add(f"file-{i:03d}.txt", f"payload-{i}".encode())

    root = doc.catalog["Names"]["EmbeddedFiles"]
    assert "Limits" not in root
    assert "Names" not in root
    kids = list(root["Kids"])
    assert len(kids) == 2
    assert all(len(kid["Names"]) <= 128 for kid in kids)
    assert list(kids[0]["Limits"]) == [b"file-000.txt", b"file-031.txt"]
    assert list(kids[1]["Limits"]) == [b"file-032.txt", b"file-069.txt"]
    assert len(doc.attachments) == 70
    assert doc.attachments["file-069.txt"].read() == b"payload-69"
    assert pyropdf.open(doc.to_bytes()).check().defects == ()


def test_attachment_index_reuses_one_walk_and_keeps_the_original_slots() -> None:
    from pyropdf import _core  # noqa: PLC0415 - private memo diagnostics.

    pdf = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>",
            4: "<< /Kids [5 0 R << /Names [(x) null (b) 7 0 R] >> 4 0 R] >>",
            5: "<< /Limits [(wrong) (limits)] /Names 6 0 R >>",
            6: "[(z) 7 0 R <FEFF0078> << /F (second spelling) >> (x) << /F (first) >> /bad 5 (odd)]",
            7: "<< /F (shared) /EF << /F 8 0 R >> >>",
            8: b"<< /Filter /DCTDecode /Length 1 >>\nstream\n!\nendstream",
        }
    )
    with pyropdf.open(pdf) as doc:
        core = doc._core()  # noqa: SLF001
        assert _core.catalog_index_computations(core) == 0
        assert [(k, a.filename) for k, a in doc.attachments.items()] == [
            ("b", "shared"),
            ("x", "first"),
            ("z", "shared"),
            ("x", "first"),
        ]
        held = doc.attachments["x"]
        assert "\udfff" not in doc.attachments
        assert _core.catalog_index_computations(core) == 1
        # Exports close their private version-pinned reader and leave the source index usable.
        doc.markdown(pages=[])
        assert doc.attachments["x"] == held
        assert _core.catalog_index_computations(core) == 1
        # Editing the payload dictionary also proves that indexing never recorded a read of it.
        doc.objects[8]["Subtype"] = pyropdf.Name("PDF")
        assert doc.attachments["z"].filename == "shared"
        assert _core.catalog_index_computations(core) == 1
        with pytest.raises(pyropdf.PdfError, match="failed to decode attachment"):
            doc.attachments["z"].read()

        with doc.transaction("replace inline file"):
            doc.objects[6][5] = {"F": "replacement"}
            assert doc.attachments["x"].filename == "replacement"
            with pytest.raises(pyropdf.StaleObjectError):
                _ = held.filename
        doc.history.undo()
        assert held.filename == "first"
        doc.history.redo()
        with pytest.raises(pyropdf.StaleObjectError):
            _ = held.filename


def test_attachment_memo_hit_observes_cancellation() -> None:
    token = pyropdf.CancellationToken()
    with pyropdf.open(_shared_stream_pdf(), limits=pyropdf.DocumentLimits(cancellation=token)) as doc:
        files = doc.attachments
        assert len(files) > 0
        token.cancel()
        with pytest.raises(pyropdf.LimitError) as exc:
            len(files)
        assert exc.value.code == "cancelled"


def test_locked_catalog_indexes_refuse_reads_until_unlock() -> None:
    password = "catalog-index-test"  # noqa: S105 - synthetic fixture.
    with pyropdf.open(_shared_stream_pdf()) as original:
        original.named_pages["first"] = 0
        data = original.to_bytes(encryption=pyropdf.Encryption(user_password=password))
    with pyropdf.open(data) as doc:
        files, pages = doc.attachments, doc.named_pages
        with pytest.raises(pyropdf.EncryptedDocumentError, match="unlock"):
            len(files)
        with pytest.raises(pyropdf.EncryptedDocumentError, match="unlock"):
            _ = pages["first"]
        doc.unlock(password)
        assert list(files)
        assert pages["first"] == doc.pages[0]

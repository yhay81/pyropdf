# ruff: noqa: S106 - the passwords are test data.
"""The low-level object model: ``doc.objects``, the trailer, and the catalog.

pylopdf's tests/test_objects.py at 884af0db, ported. Intended differences
from pylopdf:

- Reals read as :class:`pyropdf.Real`, a ``float`` that keeps its lexeme
  (#11), and an assigned ``Real`` or ``Decimal`` writes its exact digits.
- Text extraction and ``doc.metadata`` come later, so the tests read content
  streams and the Info dictionary instead.
- A handle stays valid across saves, since pyropdf never renumbers objects in
  place; it goes stale when its object leaves the current version, as undo
  of the object's addition does, and works again on redo.
- Reordering ``/Kids`` keeps a :class:`Page` naming its page object, with its
  new index; pylopdf made the page stale.
"""

from __future__ import annotations

import base64
import io
import pickle
import random
import zlib
from decimal import Decimal
from pathlib import Path
from typing import Literal

import pikepdf
import pytest

import pyropdf
from pyropdf import Array, Dictionary, Name, Real, Stream, String, _core

REAL_WORLD = Path(__file__).parent / "assets" / "real_world"


def build_raw_pdf(objects: dict[int, str]) -> bytes:
    """Return a PDF of ``objects`` by number, with a correct cross-reference table."""
    out = bytearray(b"%PDF-1.7\n")
    offsets = {}
    for number in sorted(objects):
        offsets[number] = len(out)
        out += f"{number} 0 obj\n{objects[number]}\nendobj\n".encode()
    size = max(objects) + 1
    xref = len(out)
    out += f"xref\n0 {size}\n0000000000 65535 f \n".encode()
    for number in range(1, size):
        out += f"{offsets[number]:010} 00000 n \n".encode() if number in offsets else b"0000000000 00000 f \n"
    out += f"trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    return bytes(out)


def build_pdf(texts: list[str]) -> bytes:
    """Return pylopdf's test document: one page per text, with MediaBox and Resources on the tree's root."""
    kids = " ".join(f"{4 + 2 * i} 0 R" for i in range(len(texts)))
    objects = {
        1: "<< /Type /Catalog /Pages 2 0 R >>",
        2: f"<< /Type /Pages /Kids [{kids}] /Count {len(texts)} /MediaBox [0 0 612 792] "
        "/Resources << /Font << /F1 3 0 R >> >> >>",
        3: "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    }
    for i, text in enumerate(texts):
        content = f"BT /F1 24 Tf 72 720 Td ({text}) Tj ET"
        objects[4 + 2 * i] = f"<< /Type /Page /Parent 2 0 R /Contents {5 + 2 * i} 0 R >>"
        objects[5 + 2 * i] = f"<< /Length {len(content)} >>\nstream\n{content}\nendstream"
    return build_raw_pdf(objects)


def _two_pages() -> pyropdf.Document:
    return pyropdf.open(build_pdf(["first", "second"]))


def _content(page: pyropdf.Page) -> bytes:
    contents = page.obj["Contents"]
    assert isinstance(contents, Stream)
    return contents.read()


def test_values_map_to_python_types() -> None:
    doc = pyropdf.open(
        build_raw_pdf(
            {
                1: "<< /Type /Catalog /Pages 2 0 R /Extra 3 0 R >>",
                2: "<< /Type /Pages /Kids [] /Count 0 >>",
                3: "[null true 7 -2.5 /Na#6De (lit) <414243> [1] << /K 1 >> 4 0 R 99 0 R]",
                4: "<< /Length 2 >>\nstream\nab\nendstream",
            }
        )
    )

    values = doc.objects[3]

    assert isinstance(values, Array)
    assert values[0] is None
    assert values[1] is True
    assert values[2] == 7
    assert isinstance(values[2], int)
    assert values[3] == -2.5
    assert isinstance(values[3], Real)
    assert isinstance(values[3], float)
    assert values[4] == Name("Name")
    assert isinstance(values[4], Name)
    assert values[5] == String(b"lit")
    assert values[6] == b"ABC"
    assert isinstance(values[6], String)
    assert isinstance(values[7], Array)
    assert not values[7].is_indirect
    assert isinstance(values[8], Dictionary)
    assert values[8]["K"] == 1
    assert isinstance(values[9], Stream)
    assert values[9].xref == 4
    # ISO 32000-2 section 7.3.10: a reference to a missing object reads as null.
    assert values[10] is None
    assert len(values) == 11


@pytest.mark.spec("document-catalog", "read")
def test_trailer_catalog_and_page_objects() -> None:
    doc = _two_pages()

    assert doc.trailer.xref is None
    assert "Root" in doc.trailer
    assert doc.catalog == doc.trailer["Root"]
    assert doc.catalog.xref == 1
    assert doc.catalog["Type"] == "Catalog"
    assert doc.pages[0].xref == 4
    assert doc.pages[-1].xref == 6
    assert doc.pages[1].obj == doc.objects[6]
    assert doc.pages[1].obj["Type"] == Name("Page")
    assert doc.catalog["Pages"]["Kids"][1] == doc.pages[1].obj


def test_objects_mapping() -> None:
    doc = _two_pages()

    numbers = list(doc.objects)

    assert numbers == [1, 2, 3, 4, 5, 6, 7]
    assert len(doc.objects) == len(numbers)
    assert 1 in doc.objects
    assert 10_000 not in doc.objects
    assert "1" not in doc.objects
    with pytest.raises(KeyError):
        doc.objects[10_000]
    with pytest.raises(KeyError):
        doc.objects[2**40]
    with pytest.raises(TypeError):
        doc.objects["1"]  # ty: ignore[invalid-argument-type]


def test_dictionary_membership_checks_raw_keys_without_enumerating_or_resolving(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    document = pyropdf.open(
        build_raw_pdf(
            {
                1: "<< /Type /Catalog /Pages 2 0 R >>",
                2: "<< /Type /Pages /Count 0 /Kids [] >>",
                3: "<< /Empty null /Space#20key 17 /Byte#FF 3 /Broken 99 0 R /Stale 2 1 R /Self 4 0 R >>",
                4: "4 0 R",
                5: "<< /Length 0 /Broken 99 0 R /Empty null >>\nstream\n\nendstream",
            }
        )
    )
    dictionary, stream = document.objects[3], document.objects[5]

    def unexpected(*_: object) -> None:
        pytest.fail("membership attempted to enumerate the keys or read the value")

    monkeypatch.setattr(_core, "object_keys", unexpected)
    monkeypatch.setattr(_core, "object_get", unexpected)
    for container in (dictionary, stream):
        assert "Broken" in container
        assert Name("Empty") in container
        assert "empty" not in container
        assert 1 not in container
        assert b"Empty" not in container
        with pytest.raises(ValueError, match="leading slash"):
            _ = "/Empty" in container
    assert "Self" in dictionary
    assert "Stale" in dictionary
    assert "Space key" in dictionary
    assert "Byte\udcff" in dictionary
    assert "Length" in stream
    assert not document.history.steps


def test_dictionary_membership_observes_edits_rollback_and_handle_lifetime() -> None:
    document = _two_pages()
    trailer = document.trailer
    trailer["Extra"] = [{"Present": None}]
    child = trailer["Extra"][0]
    assert Name("Root") in trailer
    assert "Present" in child

    with document.transaction("update keys"):
        child["Added"] = 3
        assert "Added" in child
        del child["Present"]
        assert "Present" not in child
    document.history.undo()
    assert "Added" not in child
    assert "Present" in child

    with pytest.raises(ValueError, match="rollback"), document.transaction("temporary"):  # noqa: PT012
        del trailer["Extra"]
        assert "Extra" not in trailer
        with pytest.raises(pyropdf.StaleObjectError):
            _ = "Present" in child
        msg = "rollback"
        raise ValueError(msg)
    assert "Present" in child
    number = document.objects.add({"Another": True})
    indirect = document.objects[number]
    assert "Another" in indirect
    document.history.undo()
    with pytest.raises(pyropdf.StaleObjectError):
        _ = "Another" in indirect
    document.close()
    assert None not in child
    with pytest.raises(pyropdf.DocumentClosedError):
        _ = "Present" in child


def test_dictionary_writes_take_effect_immediately() -> None:
    doc = _two_pages()
    page = doc.pages[0]

    page.obj["Rotate"] = 90
    page.obj["UserUnit"] = 1.5
    del page.obj["UserUnit"]

    assert page.rotation == 90
    assert "UserUnit" not in page.obj
    with pytest.raises(KeyError):
        del page.obj["UserUnit"]
    reopened = pyropdf.open(doc.to_bytes())
    assert reopened.pages[0].rotation == 90


@pytest.mark.spec("document-catalog", "edit")
def test_every_write_is_one_step_and_a_transaction_groups_them() -> None:
    doc = _two_pages()

    doc.catalog["A"] = 1
    with doc.transaction("both"):
        doc.catalog["B"] = 2
        doc.catalog["C"] = 3
        assert doc.catalog["B"] == 2

    assert doc.history.steps == ("", "both")
    doc.history.undo()
    assert "B" not in doc.catalog
    assert "C" not in doc.catalog
    assert doc.catalog["A"] == 1


@pytest.mark.spec("flate-filter", "read", "create")
def test_stream_write_compresses_and_reads_back() -> None:
    doc = _two_pages()
    contents = doc.pages[0].obj["Contents"]
    assert isinstance(contents, Stream)

    contents.write(b"BT /F1 12 Tf 72 720 Td (replaced) Tj ET")

    assert contents["Filter"] == "FlateDecode"
    assert contents.read() == b"BT /F1 12 Tf 72 720 Td (replaced) Tj ET"
    assert zlib.decompress(contents.read(decode=False)) == contents.read()
    assert _content(pyropdf.open(doc.to_bytes()).pages[0]) == b"BT /F1 12 Tf 72 720 Td (replaced) Tj ET"


@pytest.mark.parametrize("incremental", [False, True])
@pytest.mark.parametrize("indirect_length", [False, True])
def test_top_level_stream_bodies_survive_both_save_modes(*, incremental: bool, indirect_length: bool) -> None:
    payload = b"a\x00\nendstream\nendobj\nb  \r\n"
    length = "5 0 R" if indirect_length else str(len(payload))
    source = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Original 4 0 R /Copy 6 0 R >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /Resources << >> /MediaBox [0 0 10 10] >>",
            4: f"<< /Length {length} >>\nstream\n{payload.decode('ascii')}\nendstream",
            5: str(len(payload)),
            6: "<< /Length 0 >>\nstream\n\nendstream",
        }
    )
    doc = pyropdf.open(source)
    assert doc.catalog["Original"].read(decode=False) == payload
    edited = b"\xff\x00new data\r\n"
    doc.catalog["Copy"].write(edited, filter=None)

    saved = doc.to_bytes(incremental=incremental)
    reopened = pyropdf.open(saved)
    assert reopened.catalog["Original"].read(decode=False) == payload
    assert reopened.catalog["Copy"].read(decode=False) == edited
    assert f"<< /Length {length} >>\nstream\n".encode() + payload + b"\nendstream" in saved


@pytest.mark.parametrize(
    ("length", "reason"),
    [(1, "the indirect stream length does not end at endstream"), (99999, "invalid indirect stream length")],
)
def test_full_save_reports_an_invalid_indirect_stream_length(length: int, reason: str) -> None:
    source = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Original 4 0 R >>",
            2: "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            3: "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>",
            4: "<< /Length 5 0 R >>\nstream\nABC\nendstream",
            5: str(length),
        }
    )
    doc = pyropdf.open(source)
    doc.catalog["Edited"] = True
    with pytest.raises(pyropdf.MalformedPdfError, match=reason):
        doc.to_bytes()


def test_stream_write_without_a_filter_stores_the_data() -> None:
    doc = _two_pages()
    contents = doc.pages[0].obj["Contents"]
    assert isinstance(contents, Stream)

    contents.write(b"BT /F1 12 Tf 72 720 Td (plain) Tj ET", filter=None)

    assert "Filter" not in contents
    assert contents["Length"] == len(b"BT /F1 12 Tf 72 720 Td (plain) Tj ET")
    assert contents.read(decode=False) == contents.read()
    assert _content(pyropdf.open(doc.to_bytes()).pages[0]) == b"BT /F1 12 Tf 72 720 Td (plain) Tj ET"
    with pytest.raises(ValueError, match="filter"):
        contents.write(b"x", filter="UnknownDecode")


def test_stream_read_is_bounded() -> None:
    doc = pyropdf.Document()
    xref = doc.objects.add_stream(b"x" * 10_000)
    stream = doc.objects[xref]
    assert isinstance(stream, Stream)

    with pytest.raises(pyropdf.LimitError) as error:
        stream.read(max_size=100)
    assert error.value.code == "stream_data_size"
    with pytest.raises(pyropdf.LimitError):
        stream.read(decode=False, max_size=10)
    assert len(stream.read(max_size=None)) == 10_000
    with pytest.raises(ValueError, match="max_size"):
        stream.read(max_size=0)


def test_stream_read_refuses_a_chain_of_more_filters_than_the_limit() -> None:
    doc = pyropdf.Document()
    data = b"x"
    for _ in range(16):
        data = zlib.compress(data)
    stream = doc.objects[doc.objects.add_stream(data, filter=None)]
    assert isinstance(stream, Stream)

    stream["Filter"] = [Name("FlateDecode")] * 16
    assert stream.read() == b"x"
    stream["Filter"] = [Name("FlateDecode")] * 17
    with pytest.raises(pyropdf.LimitError) as error:
        stream.read()
    assert error.value.code == "stream_filter_count"


def test_unsupported_filters_raise_instead_of_returning_encoded_bytes() -> None:
    doc = pyropdf.Document()
    xref = doc.objects.add_stream(b"data", filter=None)
    doc.objects[xref]["Filter"] = Name("JBIG2Decode")

    with pytest.raises(pyropdf.PdfError):
        doc.objects[xref].read()
    assert doc.objects[xref].read(decode=False) == b"data"


@pytest.mark.parametrize("specification", ["string", "dictionary"])
def test_a_stream_that_names_an_external_file_keeps_its_bytes_but_does_not_decode(specification: str) -> None:
    # A stream whose /F names a file holds its data there (ISO 32000-2
    # 7.3.8.2), and its own bytes are to be ignored (#224).
    doc = pyropdf.Document()
    xref = doc.objects.add_stream(b"data", filter=None)
    name = String(b"data.bin")
    doc.objects[xref]["F"] = name if specification == "string" else {"Type": Name("Filespec"), "F": name}

    saved = pyropdf.open(doc.to_bytes())
    stream = saved.objects[xref]
    assert isinstance(stream, Stream)
    file = stream["F"]
    assert (file if specification == "string" else file["F"]) == name
    assert stream.read(decode=False) == b"data"
    with pytest.raises(pyropdf.PdfError):
        stream.read()


def test_add_builds_a_new_page_from_raw_objects() -> None:
    doc = pyropdf.Document()
    doc.pages.new()
    font = doc.objects.add({"Type": Name("Font"), "Subtype": Name("Type1"), "BaseFont": Name("Helvetica")})
    content = doc.objects.add_stream(b"BT /F9 24 Tf 72 72 Td (raw) Tj ET")

    doc.pages[0].obj["Resources"] = {"Font": {"F9": doc.objects[font]}}
    doc.pages[0].obj["Contents"] = doc.objects[content]

    assert _content(doc.pages[0]) == b"BT /F9 24 Tf 72 72 Td (raw) Tj ET"
    # An indirect handle stored inside a container is a reference.
    assert doc.pages[0].obj["Resources"]["Font"]["F9"].xref == font
    saved = doc.to_bytes()
    assert b"/F9 " + str(font).encode() + b" 0 R" in saved
    assert _content(pyropdf.open(saved).pages[0]) == b"BT /F9 24 Tf 72 72 Td (raw) Tj ET"


def test_assigning_a_handle_at_top_level_copies_it() -> None:
    doc = _two_pages()
    copy = doc.objects.add(doc.catalog)

    assert copy != doc.catalog.xref
    assert doc.objects[copy]["Type"] == "Catalog"
    doc.objects[copy]["Type"] = Name("Changed")
    assert doc.catalog["Type"] == "Catalog"

    target = doc.objects.add(0)
    doc.objects[target] = doc.objects[copy]
    assert dict(doc.objects[target]) == dict(doc.objects[copy])


def test_direct_handles_are_copied() -> None:
    doc = _two_pages()
    media_box = doc.catalog["Pages"]["MediaBox"]
    assert isinstance(media_box, Array)
    assert not media_box.is_indirect

    doc.pages[0].obj["MediaBox"] = media_box
    doc.pages[0].obj["MediaBox"][2] = 300

    assert list(doc.catalog["Pages"]["MediaBox"]) == [0, 0, 612, 792]
    assert list(doc.pages[0].obj["MediaBox"]) == [0, 0, 300, 792]


@pytest.mark.spec("basic-objects", "read", "edit")
def test_scalar_objects_read_as_values_and_can_be_replaced() -> None:
    doc = pyropdf.Document()
    xref = doc.objects.add(42)

    assert doc.objects[xref] == 42
    doc.objects[xref] = Name("Answer")
    assert doc.objects[xref] == Name("Answer")
    with pytest.raises(KeyError):
        doc.objects[10_000] = 1


@pytest.mark.spec("text-strings", "read", "create")
def test_text_strings() -> None:
    doc = pyropdf.Document()
    doc.trailer["Info"] = {"Title": "日本語のタイトル", "Author": "ASCII", "Raw": b"\x00\xff"}

    info = doc.trailer["Info"]

    assert pyropdf.probe(doc.to_bytes()).metadata["title"] == "日本語のタイトル"
    assert info["Title"].text == "日本語のタイトル"
    assert info["Title"].startswith(b"\xfe\xff")
    assert info["Author"] == b"ASCII"
    assert info["Raw"] == b"\x00\xff"
    assert String(b"\xef\xbb\xbfUTF-8").text == "UTF-8"
    assert String(b"caf\xe9").text == "café"


@pytest.mark.spec("basic-objects", "create")
def test_names_round_trip_and_reject_a_leading_slash() -> None:
    doc = pyropdf.Document()
    xref = doc.objects.add([Name("A#B"), Name("日本"), Name("a\udcff")])

    assert list(doc.objects[xref]) == [Name("A#B"), Name("日本"), Name("a\udcff")]
    assert list(pyropdf.open(doc.to_bytes()).objects[xref]) == [Name("A#B"), Name("日本"), Name("a\udcff")]
    with pytest.raises(ValueError, match="leading slash"):
        Name("/Type")
    with pytest.raises(ValueError, match="leading slash"):
        doc.catalog["/Type"]
    assert repr(Name("Type")) == "Name('Type')"


def test_a_str_value_is_a_text_string_not_a_name() -> None:
    doc = pyropdf.Document()
    doc.catalog["PageMode"] = "UseOutlines"

    assert isinstance(doc.catalog["PageMode"], String)
    assert b"/PageMode (UseOutlines)" in doc.to_bytes()


def test_array_editing() -> None:
    doc = pyropdf.Document()
    array = doc.objects[doc.objects.add([1, 2, 3])]
    assert isinstance(array, Array)

    array.append(4)
    array.insert(0, 0)
    array.insert(-1, 3.5)
    array[1] = Name("one")
    del array[2]
    array.extend([5, 6])

    assert list(array) == [0, Name("one"), 3, 3.5, 4, 5, 6]
    assert array[-1] == 6
    assert array[1:3] == [Name("one"), 3]
    with pytest.raises(IndexError):
        array[100]
    with pytest.raises(TypeError):
        array[0:1] = [1]


def test_reordering_kids_keeps_pages_naming_their_objects() -> None:
    doc = _two_pages()
    page = doc.pages[0]
    kids = doc.catalog["Pages"]["Kids"]

    kids[0], kids[1] = kids[1], kids[0]

    assert page.index == 1
    assert b"(first)" in _content(page)
    assert b"(second)" in _content(doc.pages[0])


def test_writes_that_keep_the_page_order_keep_pages() -> None:
    doc = _two_pages()
    page = doc.pages[1]

    doc.catalog["PageLayout"] = Name("TwoColumnLeft")
    doc.objects.add({"Unused": True})

    assert page.index == 1
    assert b"(second)" in _content(page)


def test_handles_survive_saves_and_go_stale_with_their_object() -> None:
    doc = _two_pages()
    pages = doc.catalog["Pages"]
    added = doc.objects[doc.objects.add({"Unreferenced": True})]

    doc.to_bytes()
    assert pages["Count"] == 2
    assert added["Unreferenced"] is True

    doc.history.undo()
    with pytest.raises(pyropdf.StaleObjectError):
        added["Unreferenced"]
    assert pages["Count"] == 2
    doc.history.redo()
    assert added["Unreferenced"] is True


def test_direct_handles_go_stale_when_their_container_is_replaced() -> None:
    doc = _two_pages()
    resources = doc.catalog["Pages"]["Resources"]
    assert not resources.is_indirect

    doc.catalog["Pages"]["Resources"] = 0

    with pytest.raises(pyropdf.StaleObjectError):
        len(resources)


def test_handles_from_another_document_are_refused() -> None:
    doc = _two_pages()
    other = _two_pages()

    with pytest.raises(ValueError, match="another document"):
        doc.catalog["Other"] = other.catalog


def test_unsupported_values_and_depth_are_refused() -> None:
    doc = pyropdf.Document()
    nested: list[object] = []
    deep = nested
    for _ in range(40):
        inner: list[object] = []
        deep.append(inner)
        deep = inner

    with pytest.raises(TypeError, match="cannot write"):
        doc.catalog["Bad"] = object()
    with pytest.raises(ValueError, match="finite"):
        doc.catalog["Bad"] = float("nan")
    with pytest.raises(ValueError, match="finite"):
        doc.catalog["Bad"] = Decimal("Infinity")
    with pytest.raises(pyropdf.LimitError) as error:
        doc.catalog["Deep"] = nested
    assert error.value.code == "object_value_depth"
    assert "Bad" not in doc.catalog
    assert "Deep" not in doc.catalog
    cycle: list[object] = []
    cycle.append(cycle)
    with pytest.raises(pyropdf.LimitError):
        doc.catalog["Cycle"] = cycle


def test_handles_compare_and_hash_by_address() -> None:
    doc = _two_pages()

    assert doc.catalog == doc.objects[1]
    assert hash(doc.catalog) == hash(doc.objects[1])
    assert doc.catalog["Pages"]["Kids"] == doc.objects[2]["Kids"]
    assert doc.catalog != doc.objects[2]
    assert repr(doc.objects[2]["Kids"]) == "<Array 2 0 R/Kids>"
    assert repr(doc.trailer) == "<Dictionary trailer>"


def test_closed_and_encrypted_documents_are_refused() -> None:
    doc = _two_pages()
    catalog = doc.catalog
    encrypted = pyropdf.open(doc.to_bytes(encryption=pyropdf.Encryption(user_password="secret")))
    doc.close()

    with pytest.raises(pyropdf.DocumentClosedError):
        catalog["Type"]
    with pytest.raises(pyropdf.EncryptedDocumentError):
        encrypted.objects  # noqa: B018 - property access is the operation under test.


def test_objects_are_readable_after_unlocking() -> None:
    encrypted = pyropdf.open(
        _two_pages().to_bytes(encryption=pyropdf.Encryption(user_password="user", owner_password="owner"))
    )
    with pytest.raises(pyropdf.EncryptedDocumentError):
        encrypted.catalog  # noqa: B018 - property access is the operation under test.

    assert encrypted.unlock("user") is pyropdf.Access.USER
    assert encrypted.catalog["Pages"]["Count"] == 2


@pytest.mark.spec("lexical-conventions", "read")
def test_real_world_object_graph_reads() -> None:
    doc = pyropdf.open(REAL_WORLD / "f1040.pdf")
    fonts = 0
    for xref in doc.objects:
        value = doc.objects[xref]
        if isinstance(value, Dictionary) and value.get("Type") == "Font":
            fonts += 1
            assert isinstance(value["BaseFont"], Name)
    assert fonts > 0
    form = doc.catalog["AcroForm"]
    assert len(form["Fields"]) == len({field.xref for field in form["Fields"]})


@pytest.mark.spec("basic-objects", "preserve")
def test_reals_keep_their_digits_through_assignment_and_copies() -> None:
    source = b"35.68123456789012345"
    doc = pyropdf.Document()
    other = pyropdf.Document()
    real = Real(source)

    doc.catalog["GPTS"] = [real, Decimal("0.0000001"), 0.1, Decimal(7)]
    copied = pickle.loads(pickle.dumps(doc.catalog["GPTS"][0]))  # noqa: S301 - the test's own bytes.
    other.catalog["Copy"] = real

    assert b"/GPTS [35.68123456789012345 0.0000001 0.1 7.0]" in doc.to_bytes()
    assert b"/Copy 35.68123456789012345" in other.to_bytes()
    assert real == float(source)
    assert hash(real) == hash(float(source))
    assert real.to_decimal() == Decimal(source.decode())
    assert real + 1 == float(source) + 1
    assert type(real + 1) is float
    assert repr(real) == "Real('35.68123456789012345')"
    assert pickle.loads(pickle.dumps(real)).lexeme == source  # noqa: S301 - the test's own bytes.
    # Until I7 (#16) a real read from bytes has no lexeme and writes its float.
    assert copied.lexeme is None
    assert copied == float(source)


def test_an_unchanged_real_assigned_back_writes_its_value() -> None:
    doc = pyropdf.open(
        build_raw_pdf(
            {
                1: "<< /Type /Catalog /Pages 2 0 R /Matrix [0.1 2.5 -3.25 1234567.891 .000123] >>",
                2: "<< /Type /Pages /Kids [] /Count 0 >>",
            }
        )
    )
    matrix = doc.catalog["Matrix"]
    values = list(matrix)

    for at, value in enumerate(values):
        matrix[at] = value

    assert list(pyropdf.open(doc.to_bytes()).catalog["Matrix"]) == values


def test_real_construction() -> None:
    assert Real(1.5).lexeme is None
    assert Real(1.5).to_decimal() == Decimal("1.5")
    assert Real("-.5").lexeme == b"-.5"
    assert Real(Decimal(12)).lexeme == b"12.0"
    assert Real(Real("1.50")).lexeme == b"1.50"
    assert Real("1.0") == Real("1.00")
    with pytest.raises(ValueError, match="not a PDF real"):
        Real("1e5")
    with pytest.raises(ValueError, match="finite"):
        Real(float("inf"))
    with pytest.raises(TypeError):
        Real(True)  # noqa: FBT003


@pytest.mark.parametrize("filter_", ["FlateDecode", None])
def test_add_stream_past_the_memory_budget_is_refused_without_changes(filter_: Literal["FlateDecode"] | None) -> None:
    source = pyropdf.Document()
    source.pages.new((200, 200))
    doc = pyropdf.open(source.to_bytes(), limits=pyropdf.DocumentLimits(max_memory_size=64 * 1024))
    before = doc.to_bytes(), doc.history.steps
    with pytest.raises(pyropdf.LimitError) as raised:
        doc.objects.add_stream(bytes(range(256)) * 4096, filter=filter_)
    assert raised.value.code == "memory_size"
    assert (doc.to_bytes(), doc.history.steps) == before


def test_large_compressed_streams_round_trip() -> None:
    doc = pyropdf.Document()
    data = bytes(range(256)) * 16384
    stream = doc.objects[doc.objects.add_stream(data)]
    assert isinstance(stream, Stream)
    assert stream["Filter"] == Name("FlateDecode")
    assert zlib.decompress(stream.read(decode=False)) == data
    assert stream.read() == data


def test_objects_numbered_above_2_31_read_render_and_save() -> None:
    # hayro reads object numbers as u32 (#18): the page tree, its font, and
    # its content are numbered from 2^31 to u32::MAX - 1.
    pages, page, font, content = 2**31, 3_000_000_000, 2**32 - 3, 2**32 - 2
    text = b"BT /F1 24 Tf 20 40 Td (Above) Tj ET"
    objects = {
        1: f"<< /Type /Catalog /Pages {pages} 0 R >>",
        pages: f"<< /Type /Pages /Kids [{page} 0 R] /Count 1 /MediaBox [0 0 200 100] >>",
        page: f"<< /Type /Page /Parent {pages} 0 R /Resources << /Font << /F1 {font} 0 R >> >> "
        f"/Contents {content} 0 R >>",
        font: "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        content: f"<< /Length {len(text)} >>\nstream\n{text.decode()}\nendstream",
    }
    out = bytearray(b"%PDF-1.7\n")
    offsets = {}
    for number, body in objects.items():
        offsets[number] = len(out)
        out += f"{number} 0 obj\n{body}\nendobj\n".encode()
    xref = len(out)
    # One subsection per object, since a table of every number below them
    # would hold more than four billion rows.
    out += b"xref\n0 1\n0000000000 65535 f \n"
    for number in sorted(offsets):
        out += f"{number} 1\n{offsets[number]:010} 00000 n \n".encode()
    out += f"trailer\n<< /Size {content + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()

    doc = pyropdf.open(bytes(out))
    assert doc.catalog["Pages"].xref == pages
    (first,) = doc.pages
    assert first.xref == page
    assert doc.objects[content].read() == text
    assert "Above" in first.text()
    assert first.pixmap(dpi=72).color_count() > 1

    edited = text.replace(b"Above", b"Edited")
    doc.objects[content].write(edited)
    assert "Edited" in first.text()
    for incremental in (True, False):
        saved = pyropdf.open(doc.to_bytes(incremental=incremental))
        assert saved.pages[0].xref == page
        assert saved.objects[content].read() == edited
        assert "Edited" in saved.pages[0].text()


def test_objects_nest_at_most_64_levels() -> None:
    # hayro-syntax 0.9 parses 512 levels. The object model converts 64, which
    # bounds the recursion of what reads a value.
    doc = pyropdf.open(
        build_raw_pdf(
            {
                1: "<< /Type /Catalog /Pages 2 0 R >>",
                2: "<< /Type /Pages /Kids [] /Count 0 >>",
                3: "[" * 64 + "]" * 64,
                4: "[" * 65 + "]" * 65,
            }
        )
    )
    assert len(doc.objects[3]) == 1
    with pytest.raises(pyropdf.MalformedPdfError, match="deeper than 64 levels"):
        len(doc.objects[4])


@pytest.mark.parametrize("packed", [False, True])
def test_indirect_flate_filter_and_parameters_keep_their_references(*, packed: bool) -> None:
    import io  # noqa: PLC0415
    import sysconfig  # noqa: PLC0415

    import pikepdf  # noqa: PLC0415

    if sysconfig.get_config_var("Py_GIL_DISABLED") == 1:
        pytest.skip("pyHanko imports enable the GIL on free-threaded Python")
    from pyhanko.pdf_utils import generic  # noqa: PLC0415
    from pyhanko.pdf_utils.writer import PageObject, PdfFileWriter  # noqa: PLC0415

    writer = PdfFileWriter(stream_xrefs=packed)
    container = writer.prepare_object_stream() if packed else None
    name = generic.pdf_name
    payload = b"0 g 2 3 4 5 re f\n"
    stream = generic.StreamObject(encoded_data=zlib.compress(payload))
    filter_name = writer.add_object(name("/FlateDecode"), obj_stream=container)
    params = writer.add_object(generic.DictionaryObject(), obj_stream=container)
    filters = writer.add_object(generic.ArrayObject([filter_name]), obj_stream=container)
    options = writer.add_object(generic.ArrayObject([params]), obj_stream=container)
    stream[name("/Filter")] = filters
    stream[name("/DecodeParms")] = options
    writer.insert_page(PageObject(writer.add_object(stream), [0, 0, 30, 40]))
    out = io.BytesIO()
    writer.write(out)
    original = out.getvalue()
    with pyropdf.open(original) as doc:
        target = doc.pages[0].obj["Contents"]
        assert target.read() == payload
        doc.pages[0].rotation = 90
        rewrites = (doc.to_bytes(), doc.to_bytes(incremental=True))
    assert rewrites[1].startswith(original)
    for saved in (original, *rewrites):
        with pikepdf.Pdf.open(io.BytesIO(saved)) as reader:
            content = reader.pages[0].obj.Contents
            assert content.read_bytes() == payload
            assert content.Filter.objgen == (filters.idnum, 0)
            assert content.Filter[0].objgen == (filter_name.idnum, 0)
            assert content.DecodeParms.objgen == (options.idnum, 0)
            assert content.DecodeParms[0].objgen == (params.idnum, 0)


@pytest.mark.parametrize(
    ("filters", "name", "parameters"),
    [
        ("6 1 R", "/FlateDecode", "<< >>"),
        ("6 0 R", "7 0 R", "<< >>"),
        ("6 0 R", "false", "<< >>"),
        ("/Crypt", "/Unused", "9"),
    ],
)
@pytest.mark.parametrize("incremental", [False, True])
def test_unresolvable_stream_selectors_refuse_before_replacement(
    filters: str, name: str, parameters: str, tmp_path: Path, *, incremental: bool
) -> None:
    source = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R >>",
            2: "<< /Type /Pages /Kids [] /Count 0 >>",
            3: f"<< /Length 5 /Filter {filters} /DecodeParms 8 0 R >>\nstream\nhello\nendstream",
            6: "[7 0 R]",
            7: name,
            8: parameters,
        }
    )
    with pyropdf.open(source) as doc:
        stream = doc.objects[3]
        with pytest.raises(pyropdf.MalformedPdfError):
            stream.read()
        with pytest.raises(pyropdf.MalformedPdfError):
            stream.write(b"new content")
        assert stream.read(decode=False) == b"hello"
        assert doc.to_bytes(incremental=True) == source
        stream["Unrelated"] = 1
        destination = tmp_path / "existing.pdf"
        destination.write_bytes(b"previous output")
        with pytest.raises(pyropdf.MalformedPdfError):
            doc.save(destination, incremental=incremental)
        assert destination.read_bytes() == b"previous output"


@pytest.mark.parametrize("name", ["FlateDecode", "ASCIIHexDecode", "ASCII85Decode", "RunLengthDecode", "LZWDecode"])
@pytest.mark.parametrize("data", [b"", b"\0" * 132 + bytes(range(256)) + b"abc"])
def test_lossless_stream_encoders_write_decodable_data(name: str, data: bytes) -> None:
    doc = pyropdf.Document()
    ref = doc.objects.add_stream(data, filter=name)
    doc.catalog["Example"] = doc.objects[ref]
    stream = doc.objects[ref]
    assert isinstance(stream, Stream)
    assert stream.read() == data
    encoded = stream.read(decode=False)
    if name == "ASCII85Decode":
        assert encoded == base64.a85encode(data) + b"~>"
    if name == "ASCIIHexDecode":
        assert encoded == data.hex().upper().encode() + b">"
    with pikepdf.Pdf.open(io.BytesIO(doc.to_bytes())) as other:
        assert other.Root.Example.read_bytes(pikepdf.StreamDecodeLevel.specialized) == data
    stream.write(data[::-1], filter=name)
    assert pyropdf.open(doc.to_bytes()).catalog["Example"].read() == data[::-1]


@pytest.mark.parametrize("early", [0, 1])
def test_lzw_chain_width_changes_predictors_and_parameter_order(early: int) -> None:
    # The pseudorandom data fills the 12-bit dictionary several times.
    data = random.Random(418).randbytes(3 * 31 * 257)  # noqa: S311 - deterministic test bytes
    doc = pyropdf.Document()
    ref = doc.objects.add_stream(b"old", filter=None)
    doc.catalog["Example"] = stream = doc.objects[ref]
    filters = ["ASCII85Decode", "LZWDecode"]
    params = [None, {"Predictor": 14, "Colors": 3, "Columns": 31, "BitsPerComponent": 8, "EarlyChange": early}]
    stream.write(data, filter=filters, decode_parms=params)
    assert stream.read() == data
    assert list(stream["Filter"]) == filters
    with pikepdf.Pdf.open(io.BytesIO(doc.to_bytes())) as other:
        assert other.Root.Example.read_bytes() == data


@pytest.mark.parametrize("name", ["LZWDecode", "FlateDecode"])
@pytest.mark.parametrize("predictor", [2, 10, 11, 12, 13, 14, 15])
def test_lossless_predictor_rows(name: str, predictor: int) -> None:
    data = bytes(range(36)) + bytes(range(36, 0, -1))
    doc = pyropdf.Document()
    doc.catalog["Example"] = doc.objects[
        doc.objects.add_stream(data, filter=name, decode_parms={"Predictor": predictor, "Colors": 3, "Columns": 4})
    ]
    assert doc.catalog["Example"].read() == data
    with pikepdf.Pdf.open(io.BytesIO(doc.to_bytes())) as other:
        assert other.Root.Example.read_bytes() == data


def test_bad_filter_parameters_or_chain_leave_data_unchanged() -> None:
    doc = pyropdf.Document()
    stream = doc.objects[doc.objects.add_stream(b"keep", filter="ASCIIHexDecode")]
    before = doc.to_bytes()
    with pytest.raises(pyropdf.PdfError, match="EarlyChange"):
        stream.write(b"bad", filter="LZWDecode", decode_parms={"EarlyChange": 2})
    with pytest.raises(pyropdf.PdfError, match="complete predictor rows"):
        stream.write(b"x", filter="FlateDecode", decode_parms={"Predictor": 2, "Columns": 3})
    with pytest.raises(ValueError, match="decode_parms"):
        stream.write(b"x", filter=["ASCIIHexDecode", "FlateDecode"], decode_parms=[{}])
    with pytest.raises(pyropdf.LimitError) as refused:
        stream.write(b"x", filter=["ASCII85Decode"] * 17)
    assert refused.value.code == "stream_filter_count"
    assert doc.to_bytes() == before


@pytest.mark.parametrize("bits", [1, 2, 4, 8, 16])
@pytest.mark.parametrize("name", ["FlateDecode", "LZWDecode"])
def test_tiff_predictor_roundtrips_byte_aligned_multichannel_samples(name: str, bits: int) -> None:
    data = bytes(range(3 * bits * 3))
    doc = pyropdf.Document()
    doc.catalog["Example"] = doc.objects[
        doc.objects.add_stream(
            data, filter=name, decode_parms={"Predictor": 2, "Colors": 3, "Columns": 8, "BitsPerComponent": bits}
        )
    ]
    assert doc.catalog["Example"].read() == data
    with pikepdf.Pdf.open(io.BytesIO(doc.to_bytes())) as other:
        assert other.Root.Example.read_bytes() == data


@pytest.mark.parametrize("predictor", [10, 11, 12, 13, 14, 15])
def test_packed_png_predictors_keep_the_final_partial_pixel(predictor: int) -> None:
    data = bytes.fromhex("25609bd6104c87c2fd3073aee92450")
    doc = pyropdf.Document()
    doc.catalog["Example"] = doc.objects[
        doc.objects.add_stream(
            data,
            filter="FlateDecode",
            decode_parms={"Predictor": predictor, "Colors": 3, "Columns": 3, "BitsPerComponent": 4},
        )
    ]
    assert doc.catalog["Example"].read() == data
    with pikepdf.Pdf.open(io.BytesIO(doc.to_bytes())) as other:
        assert other.Root.Example.read_bytes() == data


def test_unsupported_predictor_layout_leaves_existing_stream_untouched() -> None:
    doc = pyropdf.Document()
    stream = doc.objects[doc.objects.add_stream(b"keep")]
    before = doc.to_bytes()
    with pytest.raises(pyropdf.PdfError, match="complete predictor rows"):
        stream.write(
            bytes.fromhex("25009b8011"),
            filter="LZWDecode",
            decode_parms={"Predictor": 2, "Colors": 3, "Columns": 3, "BitsPerComponent": 1},
        )
    with pytest.raises(pyropdf.PdfError, match="complete predictor rows"):
        stream.write(
            bytes(63),
            filter="FlateDecode",
            decode_parms={"Predictor": 12, "Colors": 16, "Columns": 1, "BitsPerComponent": 16},
        )
    assert doc.to_bytes() == before


@pytest.mark.parametrize("incremental", [False, True])
def test_repeated_dictionary_keys_keep_the_first_position_and_last_value_on_save(*, incremental: bool) -> None:
    original = build_raw_pdf(
        {
            1: "<< /Type /Catalog /Pages 2 0 R /Extra 3 0 R >>",
            2: "<< /Type /Pages /Kids [] /Count 0 >>",
            3: "<< /#41 1 /B 2 /A 3 >>",
        }
    )
    doc = pyropdf.open(original)
    extra = doc.objects[3]
    assert isinstance(extra, Dictionary)
    assert list(extra.items()) == [("A", 3), ("B", 2)]
    assert doc.to_bytes(incremental=True) == original
    extra["B"] = 4
    saved = pyropdf.open(doc.to_bytes(incremental=incremental))
    reopened = saved.objects[3]
    assert isinstance(reopened, Dictionary)
    assert list(reopened.items()) == [("A", 3), ("B", 4)]

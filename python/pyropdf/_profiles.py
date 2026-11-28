"""Profiles: the PDF/A, PDF/UA, PDF/X, and PDF/VT claims of a document, with its output intents."""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

from pyropdf import _core
from pyropdf._objects import Array, Dictionary, Name, Stream, String, _catalog

if TYPE_CHECKING:
    from pyropdf._document import Document

#: The XMP metadata that a claim is read from is capped at 16 MiB by default.
_DEFAULT_MAX_XMP_SIZE = 16 * 1024 * 1024


@dataclass(frozen=True, slots=True, kw_only=True)
class OutputIntent:
    """One entry of the catalog's ``/OutputIntents``.

    ``subtype`` is ``/S`` without its slash, such as ``"GTS_PDFA1"``, and
    ``profile`` the xref of ``/DestOutputProfile``, or ``None``. A text entry
    that is missing, or neither a string nor a name, is ``None``.
    """

    subtype: str | None
    identifier: str | None
    condition: str | None
    registry: str | None
    info: str | None
    profile: int | None


@dataclass(frozen=True, slots=True, kw_only=True)
class Profiles:
    """The profile claims of a document's XMP metadata, and its output intents.

    Each claim is a name such as ``"PDF/A-2B"``, ``"PDF/UA-1"``,
    ``"PDF/X-4"``, or ``"PDF/VT-1"``, or ``None`` when the metadata does not
    declare it. A claim is what the document says of itself; whether it
    holds is for a validator such as veraPDF to decide.
    """

    pdfa: str | None
    pdfua: str | None
    pdfx: str | None
    pdfvt: str | None
    output_intents: tuple[OutputIntent, ...]

    def __bool__(self) -> bool:
        """Return whether the document claims a profile or has an output intent."""
        return any((self.pdfa, self.pdfua, self.pdfx, self.pdfvt, self.output_intents))


def _metadata(document: Document, max_size: int | None) -> bytes | None:
    """Return the catalog's XMP metadata bytes, or ``None`` without a metadata stream."""
    metadata = _catalog(document).get("Metadata")
    if not isinstance(metadata, Stream):
        return None
    return metadata.read(max_size=max_size)


def _claims(
    document: Document, max_size: int | None
) -> tuple[str | None, str | None, str | None, str | None, str | None]:
    xmp = _metadata(document, max_size)
    if not xmp:
        return None, None, None, None, None
    return _core.xmp_profiles(document._core(), xmp)  # noqa: SLF001


def _pdfa_parts(part: str | None, conformance: str | None) -> tuple[int, str] | None:
    """Read the PDF/A part and original conformance spelling from parsed XMP fields."""
    if part is None or not (part.isascii() and part.isdigit()):
        return None
    return int(part), conformance or ""


def pdfa_claim(document: Document, max_size: int | None = _DEFAULT_MAX_XMP_SIZE) -> tuple[int, str] | None:
    """Return the PDF/A ``(part, conformance)`` pair declared in XMP metadata, or ``None``."""
    part, conformance, _, _, _ = _claims(document, max_size)
    return _pdfa_parts(part, conformance)


def _text(entry: Dictionary, key: str) -> str | None:
    """Return a text string or name entry of ``entry`` as text, or ``None``."""
    value = entry.get(key)
    if isinstance(value, String):
        return value.text
    return str(value) if isinstance(value, Name) else None


def _output_intent(entry: Dictionary) -> OutputIntent:
    """Return the output intent of one ``/OutputIntents`` entry."""
    profile = entry.get("DestOutputProfile")
    return OutputIntent(
        subtype=_text(entry, "S"),
        identifier=_text(entry, "OutputConditionIdentifier"),
        condition=_text(entry, "OutputCondition"),
        registry=_text(entry, "RegistryName"),
        info=_text(entry, "Info"),
        profile=profile.xref if isinstance(profile, Stream) else None,
    )


def profiles(document: Document, max_size: int | None = _DEFAULT_MAX_XMP_SIZE) -> Profiles:
    """Return the profiles of ``document``; see :attr:`Document.profiles`."""
    part, conformance, ua, pdfx, pdfvt = _claims(document, max_size)
    claim = _pdfa_parts(part, conformance)
    pdfa = f"PDF/A-{claim[0]}{claim[1].upper()}" if claim else None
    intents = _catalog(document).get("OutputIntents")
    entries = tuple(intents) if isinstance(intents, Array) else ()
    return Profiles(
        pdfa=pdfa,
        pdfua=f"PDF/UA-{ua}" if ua and ua.isascii() and ua.isdigit() else None,
        pdfx=pdfx or None,
        pdfvt=pdfvt or None,
        output_intents=tuple(_output_intent(entry) for entry in entries if isinstance(entry, Dictionary)),
    )


for _public in (OutputIntent, Profiles):
    _public.__module__ = "pyropdf"

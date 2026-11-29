"""Documents: opening, probing, closing, and saving."""

from __future__ import annotations

import os
import secrets
import stat
import sys
import threading
from collections.abc import Mapping
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path
from types import MappingProxyType
from typing import TYPE_CHECKING, Literal

from pyropdf import _chunks, _core, _markdown
from pyropdf._actions import (
    DocumentScripts,
    DocumentTrigger,
    DocumentTriggers,
    _delete_document_scripts,
    _delete_document_triggers,
    _delete_open_action,
    _read_open_action,
    _replace_document_scripts,
    _replace_document_triggers,
    _write_open_action,
)
from pyropdf._attachments import Attachments
from pyropdf._changes import changes as _changes
from pyropdf._check import structural_check as _structural_check
from pyropdf._clean import clean_document as _clean_document
from pyropdf._collections import (
    Collection,
    NamedPages,
    _delete_named_pages,
    _replace_named_pages,
    delete_collection,
    read_collection,
    write_collection,
)
from pyropdf._core import _Document
from pyropdf._core import probe as _probe
from pyropdf._core import read_operation as _read_operation
from pyropdf._encryption import (
    Access,
    Encryption,
    IntegrityReport,
    Permissions,
    RecipientCredential,
    RecipientEncryption,
    _encryption_arg,
    _open_credentials,
    _password_bytes,
)
from pyropdf._errors import DocumentClosedError, PdfError
from pyropdf._fallback_fonts import FallbackFonts, _replace_fallback_fonts, _set_fallback
from pyropdf._font_cmaps import write_cmap
from pyropdf._fonts import (
    FontInfo,
    FontProgram,
    SubsetFont,
    font_program,
    subset_fonts,
)
from pyropdf._form import Form
from pyropdf._history import History, Transaction
from pyropdf._images import ImageRewriteReport, image_for_output, remove_image, replace_image, rewrite_images
from pyropdf._interchange import (
    AssociatedFiles,
    DeveloperExtension,
    DocumentParts,
    Extensions,
    PieceData,
    PieceInfo,
    _delete_extensions,
    _delete_piece_info,
    _replace_extensions,
    _replace_piece_info,
)
from pyropdf._layers import Layers
from pyropdf._limits import DocumentLimits, _validate_optional_positive_int
from pyropdf._links import Destinations
from pyropdf._measurement import (
    DocumentRequirement,
    _delete_document_requirements,
    _read_document_requirements,
    _write_document_requirements,
)
from pyropdf._media import SlideShow, alternate_presentations
from pyropdf._metadata import (
    METADATA_KEYS,
    MarkInfo,
    Metadata,
    PageLayout,
    PageMode,
    ViewerPreferences,
    _metadata_value,
    delete_language,
    delete_mark_info,
    delete_page_layout,
    delete_page_mode,
    delete_viewer_preferences,
    read_language,
    read_mark_info,
    read_page_layout,
    read_page_mode,
    read_viewer_preferences,
    read_xmp,
    write_entries,
    write_language,
    write_mark_info,
    write_page_layout,
    write_page_mode,
    write_viewer_preferences,
    write_xmp,
)
from pyropdf._name_resources import NamedResources
from pyropdf._objects import Dictionary, Objects, Stream, _catalog, _trailer
from pyropdf._outline import Outline, OutlineEntry, _write_outline
from pyropdf._page import _clip_box, _ExportPage, _render_scale
from pyropdf._page_labels import PageLabelRange, _read_page_labels, _write_page_labels
from pyropdf._pages import Pages, _page_entries, _resolve
from pyropdf._pixmap import Colorspace, _render_background, _render_colorspace, _validate_encoding
from pyropdf._profiles import pdfa_claim as _pdfa_claim
from pyropdf._profiles import profiles as _profiles
from pyropdf._recolor import RecolorReport, RecolorTarget, recolor
from pyropdf._revisions import revisions as _revisions
from pyropdf._sanitize import SanitizeReport, sanitize
from pyropdf._signature_structures import (
    DocMdpPermission,
    EncryptedPayload,
    FieldLock,
    LegalAttestation,
    SecurityStore,
    delete_legal_attestation,
    delete_security_store,
    read_certification,
    read_encrypted_payload,
    read_legal_attestation,
    read_security_store,
    write_legal_attestation,
    write_security_store,
)
from pyropdf._signature_structures import prepare_signature as _prepare_signature
from pyropdf._signing import DEFAULT_RESERVE
from pyropdf._signing import sign as _sign
from pyropdf._signing import signatures as _signatures
from pyropdf._signing import timestamp as _timestamp
from pyropdf._structure import StructureTree, _delete_structure_tree
from pyropdf._text import (
    _DEFAULT_MAX_TEXT_GLYPHS,
    _DEFAULT_MAX_TEXT_SIZE,
    RubyMode,
    Unmapped,
    _warn_skipped,
    text_options,
)
from pyropdf._threads import Threads, _delete_all_threads
from pyropdf._web_capture import WebCapture

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Iterable, Sequence
    from datetime import datetime
    from types import TracebackType
    from typing import Self

    from pyropdf._canvas import _Images
    from pyropdf._changes import ChangeReport
    from pyropdf._check import StructuralReport
    from pyropdf._chunks import Chunk
    from pyropdf._fallback_fonts import FallbackFont, _FontPackage
    from pyropdf._fonts import Font
    from pyropdf._layout import LayoutEngine
    from pyropdf._markdown import ExportedImage
    from pyropdf._page import Page
    from pyropdf._profiles import Profiles
    from pyropdf._revisions import Revision
    from pyropdf._signing import Signature, Signer, Timestamper
    from pyropdf._targets import Target

_DEFAULT_MAX_PDF_OUTPUT_SIZE = 512 * 1024 * 1024
_DEFAULT_MAX_RENDER_BATCH_SIZE = 512 * 1024 * 1024
_DEFAULT_RENDER_WORKERS = 4
_MAX_RENDER_WORKERS = 64
_TEMPORARY_FILE_ATTEMPTS = 100

#: The Info dictionary keys that :class:`Probe` reports, by their names in pyropdf.
_PROBE_METADATA_KEYS = (
    ("title", "Title"),
    ("author", "Author"),
    ("subject", "Subject"),
    ("keywords", "Keywords"),
    ("creator", "Creator"),
    ("producer", "Producer"),
    ("created", "CreationDate"),
    ("modified", "ModDate"),
)


class Document:
    """A PDF document.

    :func:`open` opens an existing document, and ``Document()`` creates an
    empty one. Documents are context managers that close on exit.
    """

    __slots__ = ("_access", "_closed", "_doc", "_drawn", "_fallback", "_form_font", "_limits", "_lock")

    def __init__(self, *, limits: DocumentLimits | None = None, version: str = "1.7") -> None:
        """Create an empty document using header version 1.0 through 1.7, or 2.0.

        The default is PDF 1.7. A writer option requiring a later version,
        such as an object stream, can raise the version written on a full save.
        """
        self._setup(lambda resolved: _Document.empty(resolved, version), _resolve_limits(limits))

    def _setup(self, load: Callable[[DocumentLimits], _Document], limits: DocumentLimits) -> None:
        """Set the state of a document that ``load`` makes."""
        self._doc = load(limits)
        self._limits = limits
        self._closed = False
        self._lock = threading.Lock()
        self._access: Access | None = None
        # What canvases stored, so that drawing the same image or page again reuses it.
        self._drawn: _Images | None = None
        # The face that form appearances draw field values in; not saved.
        self._form_font: Font | None = None
        # The fonts that render the CJK fonts that the document does not
        # embed, by language, or None for the installed font extras; not saved.
        self._fallback: dict[str, FallbackFont | _FontPackage] | None = None
        _set_fallback(self, None)

    def _import_source(self, core: _Document) -> Document:
        """Wrap the version captured by a foreign page import for its catalog reads."""
        view = Document.__new__(Document)
        view._setup(lambda _: core, self._limits)  # noqa: SLF001
        return view

    @property
    def limits(self) -> DocumentLimits:
        """Return the limits that the document's operations start from."""
        return self._limits

    @property
    def pages(self) -> Pages:
        """Return the pages, a sequence of :class:`Page` handles that edits keep valid."""
        self._ensure_open()
        return Pages(self)

    @property
    def alternate_presentations(self) -> dict[bytes, SlideShow]:
        """Read the catalog's multi-level AlternatePresentations name tree as existing slideshows."""
        self._ensure_open()
        return alternate_presentations(self)

    @property
    def attachments(self) -> Attachments:
        """Return the embedded files, a mapping of :class:`Attachment` handles by name."""
        self._ensure_open()
        return Attachments(self)

    @property
    def collection(self) -> Collection | None:
        """Return the portable collection (``/Collection``), or ``None``; assignable and deletable.

        Assigning a :class:`Collection` writes the schema, initial document,
        view, sort order, colors, split settings, indirect :class:`Navigator`,
        and indirect :class:`CollectionFolder` hierarchy in one transaction,
        promoting the catalog's ``/Version`` to ``1.7`` or ``2.0`` as required.
        ``del doc.collection`` removes ``/Collection`` and frees unreferenced
        retired objects.
        """
        self._ensure_open()
        return read_collection(self)

    @collection.setter
    def collection(self, collection: Collection) -> None:
        self._ensure_open()
        write_collection(self, collection)

    @collection.deleter
    def collection(self) -> None:
        self._ensure_open()
        delete_collection(self)

    @property
    def named_pages(self) -> NamedPages:
        """Return the ``/Names /Pages`` name tree as a live :class:`NamedPages` mutable mapping.

        Assigning a mapping of ``name -> Page | int`` replaces the tree in one
        transaction, and ``del doc.named_pages`` removes ``/Names /Pages`` and
        frees retired ``/Kids`` nodes. Deleting or selecting pages in
        ``doc.pages`` prunes entries naming removed pages in the same
        transaction.
        """
        self._ensure_open()
        return NamedPages(self)

    @named_pages.setter
    def named_pages(self, pages: Mapping[str, Page | int] | Iterable[tuple[str, Page | int]]) -> None:
        self._ensure_open()
        _replace_named_pages(self, pages)

    @named_pages.deleter
    def named_pages(self) -> None:
        self._ensure_open()
        _delete_named_pages(self)

    @property
    def open_action(self) -> Target | None:
        """Return or set the catalog's ``/OpenAction`` destination or action, or ``None`` when absent.

        Assigning writes a destination array or action dictionary in one
        transaction, and ``del doc.open_action`` removes ``/OpenAction``.
        """
        self._ensure_open()
        return _read_open_action(self)

    @open_action.setter
    def open_action(self, action: Target | None) -> None:
        self._ensure_open()
        _write_open_action(self, action)

    @open_action.deleter
    def open_action(self) -> None:
        self._ensure_open()
        _delete_open_action(self)

    @property
    def scripts(self) -> DocumentScripts:
        """Return the ``/Names /JavaScript`` name tree as a live :class:`DocumentScripts` mutable mapping.

        Assigning a mapping replaces the tree in one transaction, and
        ``del doc.scripts`` removes ``/Names /JavaScript`` and frees retired
        nodes. pyropdf never runs the scripts.
        """
        self._ensure_open()
        return DocumentScripts(self)

    @scripts.setter
    def scripts(self, scripts: Mapping[str, str] | Iterable[tuple[str, str]]) -> None:
        self._ensure_open()
        _replace_document_scripts(self, scripts)

    @scripts.deleter
    def scripts(self) -> None:
        self._ensure_open()
        _delete_document_scripts(self)

    @property
    def triggers(self) -> DocumentTriggers:
        """Return the catalog's ``/AA`` scripts as a live :class:`DocumentTriggers` mutable mapping.

        Assigning a mapping replaces ``Catalog['AA']`` in one transaction, and
        ``del doc.triggers`` removes it.
        """
        self._ensure_open()
        return DocumentTriggers(self)

    @triggers.setter
    def triggers(self, triggers: Mapping[DocumentTrigger, str] | Iterable[tuple[DocumentTrigger, str]]) -> None:
        self._ensure_open()
        _replace_document_triggers(self, triggers)

    @triggers.deleter
    def triggers(self) -> None:
        self._ensure_open()
        _delete_document_triggers(self)

    @property
    def extensions(self) -> Extensions:
        """Return, replace, or delete ``Catalog['Extensions']`` as a live :class:`Extensions` container."""
        self._ensure_open()
        return Extensions(self)

    @extensions.setter
    def extensions(self, extensions: Iterable[DeveloperExtension]) -> None:
        self._ensure_open()
        _replace_extensions(self, extensions)

    @extensions.deleter
    def extensions(self) -> None:
        self._ensure_open()
        _delete_extensions(self)

    @property
    def associated_files(self) -> AssociatedFiles:
        """Return the document catalog's ``/AF`` associated files as a live :class:`AssociatedFiles` sequence."""
        self._ensure_open()
        return AssociatedFiles(self, lambda: _catalog(self))

    @property
    def piece_info(self) -> PieceInfo:
        """Return, replace, or delete ``Catalog['PieceInfo']`` as a live :class:`PieceInfo` mutable mapping."""
        self._ensure_open()
        return PieceInfo(self, lambda: _catalog(self), is_page=False)

    @piece_info.setter
    def piece_info(self, values: Mapping[str, PieceData] | Iterable[tuple[str, PieceData]]) -> None:
        self._ensure_open()
        _replace_piece_info(self, lambda: _catalog(self), values, is_page=False)

    @piece_info.deleter
    def piece_info(self) -> None:
        self._ensure_open()
        _delete_piece_info(self, lambda: _catalog(self), is_page=False)

    @property
    def parts(self) -> DocumentParts:
        """Return or delete the document part hierarchy (``Catalog['DPartRoot']``) as :class:`DocumentParts`."""
        self._ensure_open()
        return DocumentParts(self)

    @parts.deleter
    def parts(self) -> None:
        self._ensure_open()
        DocumentParts(self).clear()

    @property
    def objects(self) -> Objects:
        """Return the indirect objects, a mapping by object number.

        A locked encrypted document raises :class:`EncryptedDocumentError`.
        """
        self._ensure_open()
        objects = Objects(self)
        objects._core()  # noqa: SLF001 - refuses a locked document now.
        return objects

    @property
    def base_uri(self) -> str | None:
        """Return the base URI for relative URI actions in this document."""
        from pyropdf._objects import String  # noqa: PLC0415

        uri = _catalog(self).get("URI")
        value = uri.get("Base") if isinstance(uri, Dictionary) else None
        return bytes(value).decode("utf-8", "replace") if isinstance(value, String) else None

    @base_uri.setter
    def base_uri(self, value: str) -> None:
        from pyropdf._actions import _check_text_budget, _non_empty_str  # noqa: PLC0415
        from pyropdf._metadata import _require_version  # noqa: PLC0415

        _check_text_budget((_non_empty_str(value, "base_uri"),), "base URI")
        with self.transaction("set catalog base URI"):
            catalog = _catalog(self)
            uri = catalog.get("URI")
            _require_version(self, catalog, (1, 1))
            if isinstance(uri, Dictionary):
                uri["Base"] = value.encode()
            else:
                catalog["URI"] = {"Base": value.encode()}

    @base_uri.deleter
    def base_uri(self) -> None:
        with self.transaction("remove catalog base URI"):
            catalog = _catalog(self)
            uri = catalog.get("URI")
            if isinstance(uri, Dictionary) and "Base" in uri:
                del uri["Base"]
                if not uri:
                    del catalog["URI"]

    def named_resources(self, kind: str) -> NamedResources:
        """Return the resource objects of a catalog name tree indexed by PDF byte-string keys."""
        self._ensure_open()
        return NamedResources(self, kind)

    @property
    def destinations(self) -> Destinations:
        """Return the named destinations, a read-only mapping from name to :class:`Destination`."""
        self._ensure_open()
        return Destinations(self)

    @property
    def form(self) -> Form:
        """Return the interactive form, a mapping from full field names to :class:`Field` handles."""
        self._ensure_open()
        return Form(self)

    @property
    def outline(self) -> Outline:
        """Return the outline (bookmarks) as its top-level items.

        Assigning an iterable of :class:`OutlineEntry` records replaces the
        outline, and ``del doc.outline`` removes it; either frees the items
        before that nothing else refers to.
        """
        self._ensure_open()
        return Outline(self)

    @outline.setter
    def outline(self, entries: Iterable[OutlineEntry]) -> None:
        _write_outline(self, entries)

    @outline.deleter
    def outline(self) -> None:
        _write_outline(self, ())

    @property
    def structure(self) -> StructureTree:
        """Return the logical structure tree as its top-level :class:`StructureElement` handles.

        Each element exposes its hierarchy, marked-content items, and
        accessibility attributes, and ``doc.structure.role_map`` reads and
        edits ``/RoleMap``. ``del doc.structure`` removes ``/StructTreeRoot``
        and frees unreferenced structure objects in one transaction.
        """
        self._ensure_open()
        return StructureTree(self)

    @structure.deleter
    def structure(self) -> None:
        self._ensure_open()
        _delete_structure_tree(self)

    @property
    def web_capture(self) -> WebCapture:
        """Return the stored Web Capture database and its URL and identifier indexes."""
        self._ensure_open()
        return WebCapture(self)

    @property
    def threads(self) -> Threads:
        """Return the article threads as a live :class:`Threads` sequence.

        Each :class:`Thread` exposes its :attr:`~Thread.beads` ring and its
        information dictionary entries. ``del doc.threads`` removes
        ``/Threads`` from the catalog, clears pages' ``/B`` bead arrays, and
        frees unreferenced thread and bead objects in one transaction.
        """
        self._ensure_open()
        return Threads(self)

    @threads.deleter
    def threads(self) -> None:
        self._ensure_open()
        _delete_all_threads(self)

    @property
    def fallback_fonts(self) -> FallbackFonts:
        """Return the fonts that render the CJK fonts that the document does not embed, by language.

        hayro draws a font that a document does not embed in a Standard 14
        font, which has no CJK glyphs, so such text renders blank. A
        :class:`FallbackFont` draws it instead: a font of the Adobe-Japan1,
        Korea1, GB1, or CNS1 character collection takes the faces of
        ``"ja"``, ``"ko"``, ``"zh-CN"``, or ``"zh-TW"``, and an
        Adobe-Identity font those of the language that its name suggests,
        such as MS-Gothic for ``"ja"`` or SimSun for ``"zh-CN"``.

        Until it is edited, the mapping holds the faces of the installed
        font extras, ``pyropdf[jp]``, ``[ko]``, ``[zh-cn]``, and
        ``[zh-tw]``, which rendering reads the first time that a page needs
        them. Assigning a mapping of :class:`FallbackFont` records replaces
        every language, so ``{}`` renders without fallback fonts, and ``del``
        returns to the installed extras. The fonts belong to this
        ``Document`` object and are not saved. Rendering uses them, and so
        do what measures a rendering's glyphs: the exact boxes of text,
        ``exact_bboxes=True``, and the text runs of :meth:`Page.content`. Other
        text extraction, which reads the character collection's Unicode, does
        not.
        """
        self._ensure_open()
        return FallbackFonts(self)

    @fallback_fonts.setter
    def fallback_fonts(self, fonts: Mapping[str, FallbackFont]) -> None:
        self._ensure_open()
        _replace_fallback_fonts(self, fonts)

    @fallback_fonts.deleter
    def fallback_fonts(self) -> None:
        self._ensure_open()
        _set_fallback(self, None)

    @property
    def trailer(self) -> Dictionary:
        """Return the trailer dictionary, which names the catalog as ``/Root``."""
        self._ensure_open()
        return _trailer(self)

    @property
    def catalog(self) -> Dictionary:
        """Return the catalog, the indirect dictionary that the trailer's ``/Root`` names."""
        self._ensure_open()
        return _catalog(self)

    def transaction(self, name: str = "") -> Transaction:
        """Return a context manager that groups the edits of its block into one step named ``name``."""
        self._ensure_open()
        return Transaction(self, name)

    def changes(self, *, incremental: bool) -> ChangeReport:
        """Return what the edits since opening invalidate if the document is saved now.

        The report identifies affected signature byte ranges and PDF/A or PDF/UA
        claims. For an incremental save, ``permissions`` reports the signed
        DocMDP and FieldMDP transforms' verdicts for the proposed edits.
        """
        self._ensure_open()
        return _changes(self, incremental=incremental)

    def check(self) -> StructuralReport:
        """Return how the document departs from the Arlington PDF Model.

        The check walks the current version from the trailer through the
        model's object types and reports each value of the wrong type,
        missing required key, key or value newer than the file's version,
        value direct where it must be indirect or the reverse, and value
        outside the key's possible values. It also reports the ``invariant``
        defects of page, name, number, and structure trees, references, and
        appearance states, and the ``profile`` defects of a claimed PDF/A,
        PDF/UA, PDF/X-4, or PDF/VT-1 profile that need no rendering. Each defect names its object
        and its clause. The walk runs under the document's limits.
        """
        self._ensure_open()
        return _structural_check(self)

    @property
    def profiles(self) -> Profiles:
        """Return the PDF/A, PDF/UA, PDF/X, and PDF/VT claims of the XMP metadata, and the output intents.

        The PDF/A name uses uppercase conformance, such as ``"PDF/A-2B"``.
        :attr:`pdfa_claim` gives its separate part and original conformance spelling.
        The claims are what the document declares, not a validation. The
        metadata read is capped at 16 MiB, beyond which :class:`LimitError`
        is raised with code ``stream_data_size``.
        """
        self._ensure_open()
        return _profiles(self)

    def image_for_output(self, xref: int, /, *, printing: bool = False) -> Stream | None:
        """Return the image stream selected for display or print, or ``None`` for a hidden base image.

        This reads the current layer configuration and the ordered ``/Alternates``
        entries using the corrected ISO 32000-2 §8.9.5.4 selection rules. The
        returned stream can be inspected or edited through its Arlington view.
        Page rendering currently uses the base image for alternate-only visibility.
        """
        if not isinstance(printing, bool):
            msg = f"printing must be a bool: {printing!r}"
            raise TypeError(msg)
        return _read_operation(self._core(), lambda _budget: image_for_output(self, xref, printing=printing))

    def replace_image(self, xref: int, data: bytes) -> None:
        """Replace image object ``xref`` with JPEG, JPEG 2000, or PNG ``data``, in one transaction.

        The object keeps its number, so every page and form that paints it
        paints the new image. JPEG and JPEG 2000 data is stored as it is;
        PNG is decoded, its alpha written as a soft mask. The image's other
        entries, such as ``/Interpolate``, stay.
        """
        self._ensure_open()
        replace_image(self, xref, data)

    def remove_image(self, xref: int) -> None:
        """Make image object ``xref`` one transparent pixel, so that no placement shows it, in one transaction."""
        self._ensure_open()
        remove_image(self, xref)

    def rewrite_images(  # noqa: PLR0913 - pymupdf's keyword arguments, and pyropdf's output choices
        self,
        *,
        dpi_threshold: float | None = None,
        dpi_target: float | None = None,
        quality: int | None = None,
        lossy: bool = True,
        lossless: bool = True,
        bitonal: bool = True,
        color: bool = True,
        gray: bool = True,
        set_to_gray: bool = False,
        lossless_format: Literal["flate", "jpeg", "jpx"] = "flate",
        bitonal_format: Literal["fax", "fax-g3", "fax-g3-2d", "jbig2", "flate"] = "fax",
    ) -> ImageRewriteReport:
        """Downsample and recompress the images that the pages place, each image object once, in one transaction.

        An image whose resolution at its largest placement exceeds
        ``dpi_threshold`` on either axis is resampled to ``dpi_target`` on
        both, never gaining pixels, so an image placed on several pages
        keeps the pixels that its largest placement needs. Resampling uses
        :meth:`Pixmap.scale`'s filter, through premultiplied alpha.
        ``quality`` (1 through 100) re-encodes every selected image even
        when it keeps its size.

        Lossy images (JPEG and JPEG 2000) are written as JPEG at
        ``quality``, or 75 when it is ``None``. Lossless ones are written as
        8-bit Flate, or as JPEG when ``lossless_format`` is ``"jpeg"``. Choose
        ``"jpx"`` for lossless JPEG 2000 output on gray and RGB XObjects.
        Images that keep other sample spaces and inline images use Flate.
        Bitonal images use Group 4 (``"fax"``), Group 3 one-dimensional
        (``"fax-g3"``) or mixed (``"fax-g3-2d"``), lossless JBIG2 XObjects
        (``"jbig2"``, 1-bit Flate for inline images), or 1-bit Flate (``"flate"``);
        resampled bitonal pixels below half gray become black. A soft mask,
        a stencil ``/Mask`` of the image's size, or a color-key mask
        becomes a new 8-bit soft mask resampled with the image, so a mask
        that other images share stays as it is. A mask of another size is
        resampled at its own resolution by the image's placement and stays
        a stencil ``/Mask`` (written as the bitonal format says) or a soft
        mask; one that keeps its pixels stays as stored. A soft mask with
        ``/Matte`` is un-premultiplied, and stencil mask images
        (``/ImageMask``) are resampled as bitonal stencils.

        DeviceGray and DeviceRGB images are rewritten from the colors that
        hayro paints, with their ``/Decode`` arrays applied, and so is JPEG
        2000 that names no color space, its own alpha (``/SMaskInData``)
        becoming a soft mask. Images in DeviceCMYK, ICCBased, CalGray,
        CalRGB, Lab, Separation, DeviceN, and Indexed keep their color space
        and ``/Decode`` array: their stored samples, JPEG and JPEG 2000
        decoded as hayro decodes them, are resampled channel by channel, and
        a CMYK JPEG stays a CMYK JPEG, with an Adobe marker when its source
        had one. Indexed images keep their bits and are resampled to the
        nearest index, so that every color stays one of the palette's;
        samples of 2 or 4 bits keep their depth, the resampled values
        rounded to its levels, unless they become JPEG; 16-bit samples keep
        their high 8 bits. Inline images are rewritten
        too, by the placement that the ``cm`` operators give: those of a
        page's own content make it one new stream, and a Form XObject or
        annotation appearance that holds them is rewritten once, at their
        largest drawing, as a new object that the pages draw, so whatever
        else draws the original keeps it.

        ``lossy``, ``lossless``, ``bitonal``, ``color``, and ``gray`` select
        the kinds of image to rewrite. A selected image that a rewrite would
        not keep stays as it is and is named in
        :attr:`ImageRewriteReport.unsupported`: soft masks with ``/Matte``
        of another size, Indexed JPEG and JPEG 2000, other color spaces,
        and inline images that the walk of content does not reach, as in
        patterns.

        ``set_to_gray`` converts the selected color images to DeviceGray,
        and only images, where PyMuPDF's option of the same name converts
        whole pages: :meth:`recolor` with ``"gray"`` converts the text,
        vector graphics, and images of pages.

        A rewrite is kept only when it saves at least 5% of the stored
        data, its masks included, so repeating a call does not re-encode a
        JPEG again. With none of ``dpi_threshold``, ``quality``, and
        ``set_to_gray`` there is nothing to do, and the call returns zero
        counts. A decoding failure raises and leaves the document as it
        was; :attr:`history` can undo the step.
        """
        self._ensure_open()
        return rewrite_images(
            self,
            dpi_threshold=dpi_threshold,
            dpi_target=dpi_target,
            quality=quality,
            selected={"lossy": lossy, "lossless": lossless, "bitonal": bitonal, "color": color, "gray": gray},
            set_to_gray=set_to_gray,
            lossless_format=lossless_format,
            bitonal_format=bitonal_format,
        )

    def recolor(self, target: RecolorTarget, pages: Iterable[int] | None = None) -> RecolorReport:
        """Convert the colors that ``pages`` paint to ``target``, ``"gray"``, ``"rgb"``, or ``"cmyk"``, as one step.

        Every color operator of each page's content, of the Form XObjects
        that it draws, and of its annotations' appearances becomes ``g``,
        ``rg``, or ``k`` (and ``G``, ``RG``, ``K``) in the target. Device,
        CIE-based gray and RGB, and ICC-based spaces convert by their
        component count, Indexed through its base, and Separation through
        its alternate space when its tint transform is exponential, with
        the conversions of ISO 32000-2 10.4.2: BT.601 luma for gray, and
        full black generation for CMYK. Image objects and 8-bit inline
        images convert too: a JPEG to a JPEG at the quality that its
        quantization tables show, or Flate for CMYK, and others to 8-bit
        Flate; their masks stay. The color arrays of annotations (``/C``,
        ``/IC``, and ``/MK``'s ``/BC`` and ``/BG``) convert as well.

        Nothing is edited in place: a Form XObject, appearance, or image
        that changes becomes a new object, so pages left out keep their
        colors. Shadings, patterns, Lab, DeviceN, other tint transforms,
        images whose masks read their samples, and Form XObjects nested
        deeper than 16 or past 4,096 drawings are left as they are and
        listed in :attr:`RecolorReport.unconverted`. ``pages`` holds page
        indexes, negative ones from the end; it defaults to every page.
        """
        self._ensure_open()
        count = len(self.pages)
        if pages is None:
            return recolor(self, target, range(count))
        return recolor(self, target, dict.fromkeys(_resolve(index, count) for index in _page_entries(pages, count)))

    @property
    def layers(self) -> Layers:
        """Return the optional content groups and configurations as a live :class:`Layers` sequence.

        ``doc.layers.switch(xref, on=False)`` hides a group and
        ``doc.layers.use(index)`` applies a configuration of
        ``doc.layers.configs``; rendering and text extraction follow both.
        """
        self._ensure_open()
        return Layers(self)

    @property
    def page_labels(self) -> list[PageLabelRange]:
        """Return the page label ranges in page order, or ``[]`` without labels.

        Each :class:`PageLabelRange` labels the pages from its zero-based
        ``start`` up to the next range; ``page.label`` gives one page's
        label. Assigning a list replaces the ranges in one transaction, the
        first of which must start at page 0, and ``del doc.page_labels``
        removes them. Inserting, moving, and deleting pages keeps each
        page's label. Reads raise :class:`LimitError` past 4,096 ranges or
        kids, 32 levels, or 1 MiB of text; writes stop at 4,096 ranges and
        1 MiB of prefixes (``page_label_input_size``).
        """
        self._ensure_open()
        return _read_page_labels(self)

    @page_labels.setter
    def page_labels(self, ranges: Iterable[PageLabelRange]) -> None:
        self._ensure_open()
        with self.transaction("page labels"):
            _write_page_labels(self, ranges)

    @page_labels.deleter
    def page_labels(self) -> None:
        self._ensure_open()
        _write_page_labels(self, ())

    @property
    def metadata(self) -> Metadata:
        """Return the Info dictionary as a live :class:`Metadata` mapping.

        Assign a mapping to replace every entry in one transaction, or an
        empty one to remove them. Edits write the matching properties of an
        existing XMP packet too, so that the two stay equivalent.
        """
        self._ensure_open()
        return Metadata(self)

    @metadata.setter
    def metadata(self, values: Mapping[str, str | datetime]) -> None:
        self._ensure_open()
        if not isinstance(values, Mapping):
            msg = f"metadata must be a mapping: {type(values).__name__}"
            raise TypeError(msg)
        checked = {key: _metadata_value(key, value) for key, value in values.items()}
        write_entries(self, {key: checked.get(key, "") for key in METADATA_KEYS})

    @property
    def xmp(self) -> str | None:
        """Return the catalog's XMP metadata packet as text, or ``None`` when absent.

        The read is capped at 1 MiB, beyond which :class:`LimitError` is
        raised with code ``stream_data_size``; read a larger packet through
        ``doc.catalog["Metadata"].read(max_size=...)``. Assigning a string
        writes it unfiltered, into the existing stream or a new one, and
        ``del doc.xmp`` removes the catalog's entry. Assigning a packet does
        not change :attr:`metadata`.
        """
        self._ensure_open()
        return read_xmp(self)

    @xmp.setter
    def xmp(self, packet: str) -> None:
        self._ensure_open()
        if not isinstance(packet, str):
            msg = f"xmp must be a str: {type(packet).__name__}"
            raise TypeError(msg)
        write_xmp(self, packet)

    @xmp.deleter
    def xmp(self) -> None:
        self._ensure_open()
        catalog = self.catalog
        if "Metadata" in catalog:
            del catalog["Metadata"]

    @property
    def pdfa_claim(self) -> tuple[int, str] | None:
        """Return the PDF/A part and the conformance spelling in XMP, such as ``(2, "b")``, or ``None``.

        A declared part with no conformance gives an empty string. For the normalized
        profile name, the other declarations, and the output intents, read :attr:`profiles`.
        """
        self._ensure_open()
        return _pdfa_claim(self)

    @property
    def page_mode(self) -> PageMode:
        """Return how a viewer opens the document; unset or unknown reads as :attr:`PageMode.USE_NONE`.

        Assign a :class:`PageMode` or its PDF name string (ISO 32000-2 Table
        29) in one transaction, or ``del doc.page_mode`` to remove
        ``/PageMode``.
        """
        self._ensure_open()
        return read_page_mode(self)

    @page_mode.setter
    def page_mode(self, mode: PageMode | str) -> None:
        self._ensure_open()
        write_page_mode(self, mode)

    @page_mode.deleter
    def page_mode(self) -> None:
        self._ensure_open()
        delete_page_mode(self)

    @property
    def page_layout(self) -> PageLayout:
        """Return how a viewer lays pages out; unset or unknown reads as :attr:`PageLayout.SINGLE_PAGE`.

        Assign a :class:`PageLayout` or its PDF name string (ISO 32000-2 Table
        29) in one transaction, or ``del doc.page_layout`` to remove
        ``/PageLayout``.
        """
        self._ensure_open()
        return read_page_layout(self)

    @page_layout.setter
    def page_layout(self, layout: PageLayout | str) -> None:
        self._ensure_open()
        write_page_layout(self, layout)

    @page_layout.deleter
    def page_layout(self) -> None:
        self._ensure_open()
        delete_page_layout(self)

    @property
    def language(self) -> str | None:
        """Return the catalog's ``/Lang`` language tag as stored, or ``None``.

        The complete BCP 47 tag is kept, such as ``"zh-TW"`` or
        ``"sr-Latn-RS"``. Assigning writes a well-formed tag (ISO 32000-2
        section 14.9.2.2) of at most 256 ASCII bytes, hyphen-separated subtags
        of one to eight ASCII letters or digits, the first of letters only; a
        non-string raises :class:`TypeError` and a malformed tag raises
        :class:`PdfError`. ``del doc.language`` removes ``/Lang``.
        """
        self._ensure_open()
        return read_language(self)

    @language.setter
    def language(self, tag: str) -> None:
        self._ensure_open()
        write_language(self, tag)

    @language.deleter
    def language(self) -> None:
        self._ensure_open()
        delete_language(self)

    @property
    def mark_info(self) -> MarkInfo | None:
        """Return the catalog's ``/MarkInfo`` flags, or ``None`` without a ``/MarkInfo`` dictionary.

        Each flag is ``True`` only when the dictionary holds ``true``.
        Assigning a :class:`MarkInfo` writes all three flags in one
        transaction, and ``del doc.mark_info`` removes ``/MarkInfo``.
        """
        self._ensure_open()
        return read_mark_info(self)

    @mark_info.setter
    def mark_info(self, flags: MarkInfo) -> None:
        self._ensure_open()
        write_mark_info(self, flags)

    @mark_info.deleter
    def mark_info(self) -> None:
        self._ensure_open()
        delete_mark_info(self)

    @property
    def viewer_preferences(self) -> ViewerPreferences | None:
        """Return the catalog's ``/ViewerPreferences``, or ``None`` without the dictionary.

        Entries of the wrong type or of unknown values read as ``None``.
        Assigning a :class:`ViewerPreferences` replaces the dictionary with
        the fields that are not ``None`` in one transaction, keeping an
        indirect dictionary's object number when it already has one, and
        ``del doc.viewer_preferences`` removes ``/ViewerPreferences``.
        """
        self._ensure_open()
        return read_viewer_preferences(self)

    @viewer_preferences.setter
    def viewer_preferences(self, preferences: ViewerPreferences) -> None:
        self._ensure_open()
        write_viewer_preferences(self, preferences)

    @viewer_preferences.deleter
    def viewer_preferences(self) -> None:
        self._ensure_open()
        delete_viewer_preferences(self)

    @property
    def requirements(self) -> tuple[DocumentRequirement, ...]:
        """Return the catalog's viewer capability requirements (``/Requirements``).

        Assigning an iterable of :class:`DocumentRequirement` records replaces
        ``Catalog['Requirements']`` in one transaction (promoting the catalog
        version to ``1.7`` for :attr:`RequirementType.ENABLE_JAVASCRIPTS` alone
        or ``2.0`` with a trailer ``/ID`` when PDF 2.0 requirement types,
        penalties, or versions are present, or removing ``/Requirements`` when
        empty) and frees unreferenced retired objects; ``del doc.requirements``
        removes ``/Requirements`` and frees unreferenced objects.
        """
        self._ensure_open()
        return _read_document_requirements(self)

    @requirements.setter
    def requirements(self, requirements: Iterable[DocumentRequirement]) -> None:
        self._ensure_open()
        _write_document_requirements(self, requirements)

    @requirements.deleter
    def requirements(self) -> None:
        self._ensure_open()
        _delete_document_requirements(self)

    @property
    def history(self) -> History:
        """Return the steps that undo and redo walk."""
        self._ensure_open()
        return History(self)

    @property
    def revisions(self) -> tuple[Revision, ...]:
        """Return the incremental file revisions of the opened document, oldest first.

        Each :class:`Revision` gives its zero-based ``index`` (matching
        :attr:`Signature.revision`), its ``end`` offset, and the indirect
        object numbers that it ``added``, ``updated``, or ``freed``, and
        :meth:`Revision.open` opens that revision as an independent
        :class:`Document` sharing the file's bytes. An empty in-memory
        document or one whose cross-reference index was repaired returns
        ``()``, and unsaved edits in memory do not change the revisions.
        """
        self._ensure_open()
        return _revisions(self)

    def _core(self) -> _Document:
        """Return the core document, refusing a closed one."""
        self._ensure_open()
        return self._doc

    @property
    def is_closed(self) -> bool:
        """Return whether :meth:`close` was called."""
        return self._closed

    @property
    def is_repaired(self) -> bool:
        """Return whether opening recovered damaged cross-reference data."""
        self._ensure_open()
        return self._doc.is_repaired()

    @property
    def is_linearized(self) -> bool:
        """Return whether the opened file is linearized for fast web view (ISO 32000-2 Annex F).

        The file's first object, in its first 1024 bytes, is a linearization
        dictionary whose ``/L`` is the file's length. An update appended to
        a linearized file changes its length, so such a file reads as not
        linearized. Edits in memory do not change the answer; a document
        without a file is not linearized.
        """
        self._ensure_open()
        return self._doc.is_linearized()

    @property
    def needs_password(self) -> bool:
        """Return whether the document is locked until :meth:`unlock` receives its password."""
        self._ensure_open()
        encrypted, unlocked, _, _, _ = _core.security_state(self._doc)
        return encrypted and not unlocked

    @property
    def access(self) -> Access | None:
        """Return what opened an unlocked encrypted document, or ``None`` for a locked one.

        An unencrypted document grants :attr:`Access.OWNER`.
        """
        self._ensure_open()
        encrypted, unlocked, opened, _, _ = _core.security_state(self._doc)
        if not encrypted:
            return Access.OWNER
        if not unlocked:
            return None
        access = Access.OWNER if opened == "owner" else Access.USER
        with self._lock:
            recorded = self._access
        return max(access, recorded) if recorded is not None else access

    @property
    def encryption_method(self) -> str | None:
        """Return the security handler of an unlocked encrypted document, such as ``"Standard V5 R6 256-bit AES"``.

        ``None`` for an unencrypted or locked document.
        """
        self._ensure_open()
        return _core.security_state(self._doc)[4]

    def verify_integrity(self) -> IntegrityReport:
        """Verify the document MAC over the selected revision's original bytes.

        The result reports ISO/TS 32004:2024 integrity independently of password
        access and signature trust. Unsaved edits receive their MAC when saved.
        """
        self._ensure_open()
        status, location, reason = _core.verify_integrity(self._doc)
        return IntegrityReport(status=status, location=location, reason=reason)

    @property
    def permissions(self) -> Permissions:
        """Return what the document permits, as :class:`Permissions` flags.

        A locked document permits nothing. An unencrypted document, or one
        unlocked with its owner password, permits everything. Otherwise the
        flags are those that the encryption grants the user password.
        """
        access = self.access
        if access is None:
            return Permissions(0)
        if access is Access.OWNER:
            return Permissions.ALL
        _, _, _, flags, _ = _core.security_state(self._doc)
        return Permissions((flags or 0) & Permissions.ALL)

    def unlock(self, password: str | RecipientCredential) -> Access:
        """Unlock with a password or a :class:`RecipientCredential` and return its access.

        The owner password grants :attr:`Access.OWNER` and the user password
        :attr:`Access.USER`; a password that matches neither raises
        :class:`PasswordError`. An unencrypted document grants
        :attr:`Access.OWNER` to any password. Unlocking a locked document
        reads it again, which starts its history over; unlocking an unlocked
        one only checks the password, and keeps the history. Passwords are
        capped at 127 UTF-8 bytes.
        """
        self._ensure_open()
        if isinstance(password, RecipientCredential):
            secret, recipient = _open_credentials(None, password)
        else:
            secret, recipient = _password_bytes(password), None
        opened = _core.unlock(self._doc, secret, recipient)
        access = Access.OWNER if opened == "owner" else Access.USER
        with self._lock:
            if not self._closed and (self._access is None or access > self._access):
                self._access = access
        return access

    def save(  # noqa: PLR0913 - the save options are all keyword-only
        self,
        path: str | os.PathLike[str],
        /,
        *,
        incremental: bool = False,
        encryption: Encryption | RecipientEncryption | None = None,
        prune: bool = False,
        compress: bool = False,
        compression_level: int = 6,
        decompress: bool = False,
        keep_id: bool = False,
        cross_reference: Literal["table", "stream", "hybrid"] | None = None,
        object_streams: bool = False,
        renumber: bool = False,
        dedupe: bool = False,
        linearize: bool = False,
        clean: bool = False,
        ascii: bool = False,  # noqa: A002 - public full-save option
        pretty: bool = False,
        stream_filter: (
            Literal["keep", "none", "FlateDecode", "ASCII85Decode", "ASCIIHexDecode", "RunLengthDecode"]
            | Mapping[
                int,
                Literal["keep", "none", "FlateDecode", "ASCII85Decode", "ASCIIHexDecode", "RunLengthDecode"] | None,
            ]
            | None
        ) = None,
    ) -> None:
        """Write the document to a file.

        The document is written completely to a new file beside ``path``,
        which then replaces ``path`` atomically, keeping an existing file's
        permissions; a final symlink is followed and kept. A failed save
        leaves ``path`` as it was. ``incremental=True`` appends only what
        changed to the bytes of the opened file, so that a save without
        edits reproduces it byte for byte; a full save rewrites every object
        and keeps the values of untouched ones.

        Without ``encryption``, a full save writes an encrypted document
        decrypted and an incremental save keeps its encryption;
        :attr:`Encryption.KEEP` keeps it in a full save too, copying its
        untouched encrypted bytes, and an :class:`Encryption` encrypts a full
        save anew.
        A document with an ISO/TS 32004 MAC requires retained or replacement
        MAC protection. Use an incremental save for a signed MAC revision.

        ``prune=True`` writes only the objects that the trailer reaches, so
        what an edit unlinked leaves the file; the document in memory keeps
        them. An incremental save keeps the objects of the opened file, so
        it refuses ``prune``.

        ``compress=True`` compresses with Flate, at zlib's
        ``compression_level`` from 0 through 9, each stream that has no
        filter, where that makes it shorter; XMP metadata stays unfiltered.
        ``decompress=True`` removes the filters that hayro-syntax decodes,
        keeping image filters such as ``DCTDecode``, and excludes
        ``compress``. An incremental save compresses only the streams that
        it writes and refuses ``decompress``. An encrypted save compresses
        before it encrypts. The document in memory keeps its streams.

        A save of an edited document keeps the first element of the
        trailer's ``/ID`` and renews the second, and a full save, or an
        incremental save of edits, gives a document without ``/ID`` a new
        one (ISO 32000-2 section 14.4). The new element is the MD5 digest
        of the bytes before it, so the same document saves to the same
        bytes. A save without edits writes ``/ID`` as read, and so does any
        save with ``keep_id=True``. Encryption keys derive from the first
        element, which a save keeps.

        ``cross_reference`` writes the cross-reference data as a ``"table"``
        or as a ``"stream"`` (PDF 1.5); ``None`` keeps the form of the
        section that the opened file's ``startxref`` names, and writes a
        table for a hybrid-reference file or a document without a file.
        ``cross_reference="hybrid"`` writes a complete classic table and
        a supplemental cross-reference stream in a subsequent section.
        When packing is requested it keeps objects reachable from the
        trailer visible to readers that only understand the classic table.
        An edited incremental save of a hybrid appends a new hybrid section.

        In a pure cross-reference stream, ``object_streams=True`` packs
        every object that ISO 32000-2 section
        7.5.7 lets an object stream hold into object streams of up to 100
        objects: those that are not streams, have generation 0, and are not
        the encryption dictionary. It writes a cross-reference stream, so
        it excludes ``cross_reference="table"``. Both raise the header's
        version to 1.5 when it is lower. The streams that a save adds are
        compressed with Flate at ``compression_level`` unless
        ``decompress``, and an encrypted save encrypts each object stream
        as a whole. An incremental save keeps the form of the opened file,
        so it refuses both.

        ``renumber=True`` numbers the objects that a full save writes 1, 2,
        3, and so on in the order of their numbers, with generation 0, and
        the objects that it adds after them; each reference follows its
        object, and a reference to an object that the save does not write
        becomes null. An encrypted save encrypts each object with the key
        of its new number. The document in memory keeps its numbers, and an
        incremental save, which keeps the opened file's, refuses it.

        ``dedupe=True`` merges each set of identical objects into the one
        with the smallest number and points every reference to it; streams
        merge when their dictionaries and data are identical. Pages,
        annotations, form fields, structure elements, outline items,
        optional-content groups, the objects that the trailer names, and
        objects in cycles of references never merge. It needs
        ``prune=True``, and so a full save. The document in memory keeps its
        objects.

        ``linearize=True`` writes the file linearized for fast web view
        (ISO 32000-2 Annex F): the first page's objects, then a hint stream
        and the other pages' objects in page order, so that a viewer shows
        the first page before the rest arrives. It writes the objects that
        the pages, the trailer, and the catalog reach, numbered anew, so it
        prunes and renumbers whatever ``prune`` and ``renumber`` say, and
        moves the attributes that pages inherit from the page tree into the
        pages. It writes a cross-reference table, so it refuses
        ``cross_reference="stream"`` or ``"hybrid"``, ``object_streams``,
        ``dedupe``, ``ascii``, and ``pretty``, and an incremental save
        refuses it. :attr:`is_linearized` reads whether an opened file is
        linearized.

        ``clean=True`` normalizes every page content stream and annotation
        appearance stream and prunes unnamed resources in a private save
        view before writing; the caller's live document and its undo history
        remain unchanged even if cleaning or saving fails.

        ``ascii=True`` emits only printable ASCII bytes: it omits the binary
        header comment, escapes binary strings and names, defaults
        ``cross_reference=None`` to a classic table, and wraps any stream
        containing non-ASCII bytes in ``ASCII85Decode`` while preserving
        image filters losslessly. It is refused for encrypted and linearized
        saves. ``pretty=True`` formats dictionaries and nested or long arrays
        with deterministic multi-line indentation for inspection and diffing.

        ``stream_filter`` selects an explicit filter for eligible non-image
        streams: ``"keep"``, ``"none"`` (uncompressed), ``"FlateDecode"``
        (at ``compression_level``), ``"ASCII85Decode"``, ``"ASCIIHexDecode"``,
        or ``"RunLengthDecode"``, or a mapping ``{xref: filter}`` (where
        ``None`` means ``"none"``) to override individual objects while
        leaving unlisted streams untouched. It excludes ``compress=True``
        and ``decompress=True``. ``clean``, ``ascii``, ``pretty``, and
        ``stream_filter`` require a full save and are refused when
        ``incremental=True``.
        """
        self._ensure_open()
        options = _save_options(
            incremental=incremental,
            prune=prune,
            compress=compress,
            compression_level=compression_level,
            decompress=decompress,
            keep_id=keep_id,
            cross_reference=cross_reference,
            object_streams=object_streams,
            renumber=renumber,
            dedupe=dedupe,
            linearize=linearize,
            clean=clean,
            ascii=ascii,
            pretty=pretty,
            stream_filter=stream_filter,
        )
        arg = _encryption_arg(encryption)
        if ascii and self._will_encrypt(encryption):
            msg = "ascii=True is not available for encrypted saves"
            raise ValueError(msg)
        with self._save_source(clean=clean) as (source, remap):
            effective = _remap_stream_filters(options, remap)
            _atomic_save_file(path, lambda temporary: source.save_path(temporary, incremental, arg, *effective))

    def to_bytes(  # noqa: PLR0913 - the save options are all keyword-only
        self,
        *,
        incremental: bool = False,
        encryption: Encryption | RecipientEncryption | None = None,
        max_size: int | None = _DEFAULT_MAX_PDF_OUTPUT_SIZE,
        prune: bool = False,
        compress: bool = False,
        compression_level: int = 6,
        decompress: bool = False,
        keep_id: bool = False,
        cross_reference: Literal["table", "stream", "hybrid"] | None = None,
        object_streams: bool = False,
        renumber: bool = False,
        dedupe: bool = False,
        linearize: bool = False,
        clean: bool = False,
        ascii: bool = False,  # noqa: A002 - public full-save option
        pretty: bool = False,
        stream_filter: (
            Literal["keep", "none", "FlateDecode", "ASCII85Decode", "ASCIIHexDecode", "RunLengthDecode"]
            | Mapping[
                int,
                Literal["keep", "none", "FlateDecode", "ASCII85Decode", "ASCIIHexDecode", "RunLengthDecode"] | None,
            ]
            | None
        ) = None,
    ) -> bytes:
        """Return the document as PDF bytes, as :meth:`save` writes them with the same options.

        ``max_size`` bounds the output, 512 MiB by default, and refuses the
        write that would pass it with :class:`LimitError` code
        ``pdf_output_size``; ``None`` leaves it unbounded for trusted input.
        """
        self._ensure_open()
        options = _save_options(
            incremental=incremental,
            prune=prune,
            compress=compress,
            compression_level=compression_level,
            decompress=decompress,
            keep_id=keep_id,
            cross_reference=cross_reference,
            object_streams=object_streams,
            renumber=renumber,
            dedupe=dedupe,
            linearize=linearize,
            clean=clean,
            ascii=ascii,
            pretty=pretty,
            stream_filter=stream_filter,
        )
        _validate_optional_positive_int("max_size", max_size)
        arg = _encryption_arg(encryption)
        if ascii and self._will_encrypt(encryption):
            msg = "ascii=True is not available for encrypted saves"
            raise ValueError(msg)
        with self._save_source(clean=clean) as (source, remap):
            effective = _remap_stream_filters(options, remap)
            return source.to_bytes(incremental, max_size, arg, *effective)

    def _will_encrypt(self, encryption: Encryption | RecipientEncryption | None) -> bool:
        """Return whether a full save with ``encryption`` will write ciphertext."""
        if encryption is None:
            return False
        if encryption is Encryption.KEEP:
            encrypted, _, _, _, _ = _core.security_state(self._doc)
            return encrypted
        return True

    @contextmanager
    def _save_source(self, *, clean: bool) -> Generator[tuple[_Document, dict[int, list[int]]]]:
        """Yield the core handle to save and any content-stream xref remaps from cleaning."""
        if not clean:
            yield self._doc, {}
            return
        view = self._import_source(self._doc.save_view())
        try:
            remap = _clean_document(view)
            yield view._doc, remap  # noqa: SLF001
        finally:
            view.close()

    @property
    def signatures(self) -> list[Signature]:
        """Return the signed signature fields of the opened file, in field order.

        Each :class:`Signature` verifies against the bytes that the document
        was opened from: edits since then are not part of any revision.
        """
        return _signatures(self)

    @property
    def certification(self) -> DocMdpPermission | None:
        """Return the author certification permission from ``Catalog['Perms']['DocMDP']``, or ``None``."""
        self._ensure_open()
        return read_certification(self)

    @property
    def security_store(self) -> SecurityStore | None:
        """Return or set the Document Security Store ``Catalog['DSS']`` (PDF 2.0), or ``None``; ``del`` removes it.

        Assigning a :class:`SecurityStore` writes DER certificates, OCSP
        responses, CRLs, and per-signature ``/VRI`` entries as deduplicated
        indirect Flate streams in one transaction, keeping earlier signatures
        intact across ``save(incremental=True)``.
        """
        self._ensure_open()
        return read_security_store(self)

    @security_store.setter
    def security_store(self, store: SecurityStore | None) -> None:
        self._ensure_open()
        write_security_store(self, store)

    @security_store.deleter
    def security_store(self) -> None:
        self._ensure_open()
        delete_security_store(self)

    @property
    def legal_attestation(self) -> LegalAttestation | None:
        """Return or set ``Catalog['Legal']`` (PDF 1.5), or ``None`` when absent; ``del`` removes it."""
        self._ensure_open()
        return read_legal_attestation(self)

    @legal_attestation.setter
    def legal_attestation(self, attestation: LegalAttestation | None) -> None:
        self._ensure_open()
        write_legal_attestation(self, attestation)

    @legal_attestation.deleter
    def legal_attestation(self) -> None:
        self._ensure_open()
        delete_legal_attestation(self)

    @property
    def encrypted_payload(self) -> EncryptedPayload | None:
        """Return the encrypted file selected by a PDF 2.0 unencrypted wrapper (§7.6.7).

        Return ``None`` when the hidden collection, embedded-file tree and catalog
        association do not identify the same encrypted payload. Malformed filter
        metadata or a missing stream on an identified payload raises
        :class:`MalformedPdfError`.
        """
        self._ensure_open()
        return read_encrypted_payload(self)

    def prepare_signature(  # noqa: PLR0913 - signature preparation options are keyword-only.
        self,
        field: str,
        *,
        doc_mdp: DocMdpPermission | None = None,
        field_lock: FieldLock | None = None,
        seed_values: Mapping[str, object] | None = None,
        is_timestamp: bool = False,
        reason: str | None = None,
        location: str | None = None,
        contact: str | None = None,
        reserve: int = DEFAULT_RESERVE,
    ) -> int:
        """Prepare an unsigned signature field for an external signer in one transaction and return its ``xref``.

        Creates an invisible signature field ``field`` on the first page when
        none exists, writes ``/Lock`` for ``field_lock`` and ``/SV`` seed values
        for ``doc_mdp``, ``is_timestamp``, and ``reason``, and returns the field
        dictionary's object number so external signers such as pyHanko (or a
        subsequent :meth:`sign` call) can fill it cleanly. ``seed_values``
        adds or updates entries of the ISO seed dictionary. Use
        :class:`Name` for PDF names and lists for PDF arrays. Other entries
        and other fields sharing the old seed dictionary retain their values.
        """
        self._ensure_open()
        return _prepare_signature(
            self,
            field,
            doc_mdp=doc_mdp,
            field_lock=field_lock,
            seed_values=seed_values,
            is_timestamp=is_timestamp,
            reason=reason,
            location=location,
            contact=contact,
            reserve=reserve,
        )

    def sign(  # noqa: PLR0913 - the signature's options are all keyword-only
        self,
        field: str,
        signer: Signer,
        *,
        timestamper: Timestamper | None = None,
        doc_mdp: DocMdpPermission | None = None,
        field_lock: FieldLock | None = None,
        reason: str | None = None,
        location: str | None = None,
        contact: str | None = None,
        build_properties: Mapping[str, Mapping[str, object]] | None = None,
        reserve: int = DEFAULT_RESERVE,
    ) -> bytes:
        """Sign the document as PAdES B-B, or B-T with ``timestamper``, in a new revision, and return its bytes.

        ``field`` names an unsigned signature field, or a new invisible one
        on the first page. The signature dictionary, the field, and any
        unsaved edits are saved incrementally after the opened file's bytes,
        so earlier signatures stay intact, and the CMS signature of
        ``signer`` covers every byte but its own (ETSI EN 319 142-1). The
        signature dictionary's ``/M`` is the current time, and ``reason``,
        ``location``, and ``contact`` become ``/Reason``, ``/Location``, and
        ``/ContactInfo``. ``doc_mdp`` certifies an unsigned document with a
        ``DocMDP`` transform and ``Catalog['Perms']['DocMDP']``, and
        ``field_lock`` records a ``FieldMDP`` transform. An existing field's
        lock and required seed values must permit the requested signature.
        The direct ``/Prop_Build`` dictionary records pyropdf's name and version
        by default. Supply ``build_properties`` with PDF build entries for
        ``App``, ``Filter``, ``PubSec`` or ``SigQ`` to identify the signing components.
        Required seed conditions that the CAdES profile cannot satisfy, including
        a named signature appearance or an explicit CMS signature policy, raise
        :class:`ValueError`. Checking certificate issuer, subject DN, policy OIDs
        or key usage requires the optional ``cryptography`` package.

        ``timestamper`` receives the digest of the signature value and the
        name of its hash algorithm, and returns an RFC 3161 time-stamp token
        over that digest; pyropdf makes no network access. A token that
        does not stamp the signature raises :class:`ValueError`.

        ``reserve`` is the bytes kept for the CMS signature, 16 KiB by
        default; a signature that needs more raises :class:`ValueError`.
        Afterwards the document reads the signed revision, so that
        ``save(path, incremental=True)`` writes the returned bytes, and its
        undo history starts anew. A failure leaves the document as it was.

        Signing runs as one transaction, which other threads' edits wait
        for. Signing inside a transaction raises :class:`PdfError`, as does
        a callback that edits the document. An encrypted document requires a valid
        document MAC, which the new signature renews as an unsigned attribute.
        """
        return _sign(
            self,
            field,
            signer,
            timestamper=timestamper,
            doc_mdp=doc_mdp,
            field_lock=field_lock,
            reason=reason,
            location=location,
            contact=contact,
            build_properties=build_properties,
            reserve=reserve,
        )

    def timestamp(
        self,
        timestamper: Timestamper,
        *,
        field: str = "DocTimeStamp",
        reserve: int = DEFAULT_RESERVE,
        digest_algorithm: str = "sha256",
    ) -> bytes:
        """Append an RFC 3161 ``/DocTimeStamp`` revision to the document and return its bytes (ISO 32000-2 §12.8.5).

        ``timestamper`` receives the digest of the signed byte ranges and its name.
        Choose SHA-2 (``sha256`` by default), ``sha3_256``, ``sha3_384``,
        ``sha3_512`` or ``shake256``. The callback returns the DER of an RFC 3161 ``TimeStampToken``
        stamping that digest; pyropdf makes no network access. Afterwards the
        document reads the timestamped revision and earlier signatures remain
        intact.
        """
        return _timestamp(self, timestamper, field=field, reserve=reserve, digest_algorithm=digest_algorithm)

    def render(  # noqa: PLR0913 - the rendering and batch options are all keyword-only
        self,
        pages: Iterable[int] | None = None,
        *,
        dpi: float | None = None,
        matrix: Sequence[float] | None = None,
        fit: int | tuple[int, int] | None = None,
        alpha: bool = False,
        background: tuple[int, int, int] | tuple[int, int, int, int] | None = None,
        annotations: bool = True,
        colorspace: Colorspace | Literal["gray", "rgb", "cmyk"] = Colorspace.RGB,
        hinting: bool = False,
        glyph_cache: bool = False,
        antialias: bool = True,
        format: Literal["png", "jpeg"] = "png",  # noqa: A002 - the public name.
        quality: int = 95,
        workers: int | None = None,
        max_size: int | None = _DEFAULT_MAX_RENDER_BATCH_SIZE,
    ) -> list[bytes]:
        """Render pages of the current version to encoded images, in the order of ``pages``.

        ``dpi``, ``matrix``, ``fit``, ``alpha``, ``background``,
        ``annotations``, ``colorspace``, ``hinting``, ``glyph_cache``, and
        ``antialias`` mean
        what they mean to :meth:`Page.pixmap`, so the default is opaque RGB at
        72 dpi, ``fit`` scales each page individually from its own display
        size, and each image is what
        ``page.pixmap(...).to_bytes(format, quality=quality)`` returns.
        ``format`` is ``"png"`` or ``"jpeg"`` at ``quality``, 1 through 100;
        JPEG has no alpha. ``pages`` holds page indexes, negative ones from
        the end, and may repeat them; it defaults to every page, and may
        hold up to the larger of the page count and 4,096 entries, past
        which :class:`LimitError` code ``page_entry_count`` refuses it.

        Every page renders from the one version that is current when the
        call starts, so commits from other threads leave the batch as it
        was. The pages render on up to ``workers`` threads, 1 through 64,
        and up to four CPUs by default, with the GIL released; the threads
        are fewer when their largest rasters would hold more than about
        512 MB at once. With ``glyph_cache=True``, each thread keeps the
        glyphs that it rasterized, outside :class:`DocumentLimits`, until the
        call returns. ``max_size`` bounds the encoded bytes of all the
        images together, 512 MiB by default, with :class:`LimitError` code
        ``render_output_size``; ``None`` leaves it unbounded.
        """
        linear, fit_box = _render_scale(matrix, dpi, fit)
        rgba = _render_background(background, alpha=alpha)
        _validate_bool("annotations", annotations)
        _validate_bool("hinting", hinting)
        _validate_bool("glyph_cache", glyph_cache)
        _validate_bool("antialias", antialias)
        cs = _render_colorspace(colorspace)
        _validate_encoding(format, quality, alpha=alpha, colorspace=cs)
        if workers is None:
            workers = min(_DEFAULT_RENDER_WORKERS, os.cpu_count() or 1)
        elif isinstance(workers, bool) or not isinstance(workers, int):
            msg = f"workers must be an integer from 1 through {_MAX_RENDER_WORKERS}: {workers!r}"
            raise TypeError(msg)
        if not 1 <= workers <= _MAX_RENDER_WORKERS:
            msg = f"workers must be an integer from 1 through {_MAX_RENDER_WORKERS}: {workers!r}"
            raise ValueError(msg)
        _validate_optional_positive_int("max_size", max_size)
        doc = self._core()
        entries = None if pages is None else _page_entries(pages, _core.page_count(doc))
        return _core.render_pages(
            doc,
            entries,
            linear,
            fit_box,
            alpha,
            cs.value,
            rgba,
            annotations,
            hinting,
            glyph_cache,
            antialias,
            format,
            quality,
            workers,
            max_size,
        )

    def text(  # noqa: PLR0913 - the text options are all keyword-only
        self,
        pages: Iterable[int] | None = None,
        *,
        clip: Sequence[float] | None = None,
        clipped: bool = False,
        ligatures: bool = True,
        whitespace: bool = True,
        dehyphenate: bool = False,
        unmapped: Unmapped = "skip",
        actual_text: bool = True,
        ruby: RubyMode = "omit",
        max_glyphs: int | None = _DEFAULT_MAX_TEXT_GLYPHS,
        max_size: int | None = _DEFAULT_MAX_TEXT_SIZE,
    ) -> str:
        """Return the text of the given pages of the current version, joined in their order.

        ``pages`` holds zero-based page indexes, negative ones counted from
        the end and repeats allowed; ``None`` means every page. It may hold
        up to the larger of the page count and 4,096 entries, past which
        :class:`LimitError` code ``page_entry_count`` refuses it. The text
        equals joining :meth:`Page.text` of each page with the same options,
        read from one version even while other threads edit the document.
        ``max_glyphs`` bounds each page and ``max_size`` the whole text. The
        GIL is released while hayro interprets the pages.
        """
        options = text_options(
            clip=None if clip is None else _clip_box(clip),
            clipped=clipped,
            ligatures=ligatures,
            whitespace=whitespace,
            dehyphenate=dehyphenate,
            unmapped=unmapped,
            actual_text=actual_text,
            ruby=ruby,
            max_glyphs=max_glyphs,
            max_size=max_size,
        )
        doc = self._core()
        entries = None if pages is None else _page_entries(pages, _core.page_count(doc))
        text, skipped = _core.document_text(doc, entries, options, max_glyphs, max_size)
        _warn_skipped(skipped)
        return text

    @contextmanager
    def _export_view(self, pages: Iterable[int] | None) -> Generator[list[_ExportPage]]:
        """Pin one version and page selection for the lifetime of an export."""
        pinned = self._import_source(_core.attachment_reader(self._core()))
        try:
            if self._fallback is not None:
                _set_fallback(pinned, self._fallback)
            snapshot = _core.snapshot_pages(pinned._core())  # noqa: SLF001
            count = len(snapshot)
            indexes = range(count) if pages is None else _page_entries(pages, count)
            yield [_ExportPage(pinned, snapshot, _resolve(index, count)) for index in indexes]
        finally:
            pinned.close()

    def markdown(  # noqa: PLR0913 - keyword-only retrieval export options.
        self,
        pages: Iterable[int] | None = None,
        *,
        table_strategy: Literal["lines", "text"] | None = "lines",
        use_structure: Literal["auto", "always", "never"] = "auto",
        expand_abbreviations: bool = False,
        ruby: RubyMode = "omit",
        margins: float | tuple[float, float] | tuple[float, float, float, float] | None = None,
        ignore_headers_footers: bool = False,
        images: str | os.PathLike[str] | Callable[[ExportedImage], str | None] | None = None,
        max_graphics: int | None = _markdown._DEFAULT_MAX_GRAPHICS,  # noqa: SLF001
        max_size: int | None = _markdown._DEFAULT_MAX_MARKDOWN_SIZE,  # noqa: SLF001
        use_layout: bool = False,
        layout_engine: LayoutEngine | None = None,
    ) -> str:
        """Return the given pages of the current version as Markdown, joined in their order.

        Page selection and extraction use one version even while another thread edits the document.

        With ``use_structure="auto"`` (the default), a tagged document whose
        structure tree passes trustworthiness checks (``/MarkInfo /Marked true``,
        no ``/Suspects``, well-formed tree, and sufficient coverage of
        non-artifact page text) drives headings (``H1``–``H6``, ``H``,
        ``Title``), lists (``L``/``LI``/``Lbl``/``LBody``), tables
        (``Table``/``THead``/``TBody``/``TFoot``/``TR``/``TH``/``TD``),
        block quotes, code, figures with ``/Alt`` descriptions, ``/ActualText``
        replacements, ``/Ruby`` annotations (``/RB``, ``/RT``, ``/RP``), and
        logical reading order while omitting ``Artifact`` content. Custom roles
        resolve through ``/RoleMap`` and PDF 2.0 namespaces. Pass
        ``expand_abbreviations=True`` to prefer ``/E`` abbreviation expansions.
        Pages that are untagged, fail coverage checks, or contain unresolved
        Form XObject marked content fall back deterministically to geometric
        layout extraction. ``use_structure="always"`` reads from the structure
        tree whenever present without trustworthiness checks (raising
        :class:`MalformedPdfError` on broken trees); ``use_structure="never"``
        always uses geometric layout extraction.

        In geometric extraction, headings come from font sizes: the size that
        holds the most text is the body's, and larger sizes map in descending
        order to ``#`` through ``####``. Wrapped CJK lines join without spaces,
        leading bullets and ``1.`` or ``1)`` become Markdown lists, and the
        bold and italic of embedded fonts become emphasis. Multicolumn text
        follows its gutters, vertical CJK columns read top to bottom and right
        to left, and pages mixing horizontal bands or sidebars with vertical
        CJK columns segment into coherent orientation regions.

        ``use_layout=True`` (or passing a :class:`LayoutEngine` via
        ``layout_engine``) enables opt-in ML layout semantic enrichment on
        untagged pages while preserving native geometric reading order and
        table extraction: ``title`` regions promote to ``#`` and ``heading``
        regions promote to ``##`` even when font sizes are uniform, and
        ``header`` / ``footer`` / ``page_number`` regions are suppressed when
        ``ignore_headers_footers=True`` (including on single-page selections).
        Tagged pages driven by ``use_structure`` skip ML inference.

        ``ruby`` controls Japanese ruby (furigana) annotations in both
        structure ``/Ruby`` elements and geometric extraction (see
        :data:`RubyMode`): ``"omit"`` (the default) emits only base text,
        ``"parenthesize"`` formats furigana in parentheses after its base text,
        and ``"keep"`` preserves ruby text as authored.

        ``margins`` excludes content outside the display-space body region
        (inset from the page's top, bottom, left, and right edges after
        rotation): a single non-negative number applies to all four sides, a
        2-tuple gives ``(horizontal, vertical)``, and a 4-tuple gives
        ``(left, top, right, bottom)``. ``ignore_headers_footers=True``
        suppresses repeated running headers and footers (including sequential
        Arabic and Roman page numbers) in the top and bottom bands across
        multi-page selections while keeping unique first-page titles and body
        text. ``images`` controls image export: ``None`` (the default) performs
        no filesystem writes and skips image decoding; a directory path stages
        and writes bounded PNG or JPEG files named
        ``page-{page}-image-{index}.{ext}`` after the export succeeds and emits
        Markdown image links; a callable receives each :class:`ExportedImage`
        and returns a Markdown link destination (or ``None`` to omit the link)
        without writing to disk. ``max_graphics`` bounds the graphic elements
        (paths, segments, clips, and images) inspected per page, raising
        :class:`LimitError` with code ``content_element_count`` when exceeded;
        ``None`` removes the bound for trusted input.

        Complete bordered tables of :meth:`Page.tables` become Markdown
        tables in reading order; ``table_strategy="text"`` adds the
        borderless tables that overlap none of them, and ``None`` converts no
        table (also emitting structure tables as plain paragraphs). ``pages``
        is as for :meth:`text`. More than ``max_size`` bytes of UTF-8 in all
        raise :class:`LimitError` with code ``markdown_output_size`` without a
        partial result; ``max_size=None`` lifts the limit.
        """
        _markdown.validate_options(
            table_strategy,
            max_size,
            use_structure=use_structure,
            expand_abbreviations=expand_abbreviations,
            ruby=ruby,
            margins=margins,
            ignore_headers_footers=ignore_headers_footers,
            images=images,
            max_graphics=max_graphics,
            use_layout=use_layout,
            layout_engine=layout_engine,
        )
        with self._export_view(pages) as export_pages:
            return _markdown.pages_markdown(
                export_pages,
                table_strategy=table_strategy,
                max_size=max_size,
                use_structure=use_structure,
                expand_abbreviations=expand_abbreviations,
                ruby=ruby,
                margins=margins,
                ignore_headers_footers=ignore_headers_footers,
                images=images,
                max_graphics=max_graphics,
                use_layout=use_layout,
                layout_engine=layout_engine,
            )

    def to_json(  # noqa: PLR0913 - keyword-only retrieval export options.
        self,
        pages: Iterable[int] | None = None,
        *,
        provenance: bool = False,
        table_strategy: Literal["lines", "text"] | None = "lines",
        use_structure: Literal["auto", "always", "never"] = "auto",
        expand_abbreviations: bool = False,
        ruby: RubyMode = "omit",
        margins: float | tuple[float, float] | tuple[float, float, float, float] | None = None,
        ignore_headers_footers: bool = False,
        images: str | os.PathLike[str] | Callable[[ExportedImage], str | None] | None = None,
        max_graphics: int | None = _markdown._DEFAULT_MAX_GRAPHICS,  # noqa: SLF001
        max_size: int | None = _chunks._DEFAULT_MAX_EXPORT_SIZE,  # noqa: SLF001
        use_layout: bool = False,
        layout_engine: LayoutEngine | None = None,
    ) -> str:
        """Return the given pages of the current version as JSON: each page's size and its elements.

        Page selection and extraction use one version even while another thread edits the document.
        With ``provenance=True``, each element includes its contributing display locations and known
        PDF stream/operation indexes. A structure-tree block records its display box with an
        unresolved operator. Use ``use_structure="never"`` for geometric glyph evidence.
        The export charges 256 bytes plus UTF-8 text per source record
        against ``max_size``. :meth:`to_chunks` also returns a reader for the captured version.

        The document is ``{"pages": [...]}``, each page ``{"index",
        "width", "height", "elements"}``, and each element as
        :meth:`Element.to_dict` gives it: a heading, paragraph, list item,
        table, image, block quote, or code block in reading order with its
        page index and its box in display space. Structure-tree extraction,
        ``use_structure``, ``expand_abbreviations``, ``ruby``, ``margins``,
        ``ignore_headers_footers``, ``images``, ``max_graphics``,
        ``use_layout``, ``layout_engine``, ``pages``, and ``table_strategy``
        are as for :meth:`markdown`. More than ``max_size`` bytes of UTF-8
        element text raise :class:`LimitError` with code ``export_output_size``
        without a partial result; ``max_size=None`` lifts the limit.
        """
        _chunks.validate_options(
            table_strategy,
            max_size,
            provenance=provenance,
            use_structure=use_structure,
            expand_abbreviations=expand_abbreviations,
            ruby=ruby,
            margins=margins,
            ignore_headers_footers=ignore_headers_footers,
            images=images,
            max_graphics=max_graphics,
            use_layout=use_layout,
            layout_engine=layout_engine,
        )
        with self._export_view(pages) as export_pages:
            return _chunks.export_json(
                export_pages,
                table_strategy=table_strategy,
                max_size=max_size,
                provenance=provenance,
                use_structure=use_structure,
                expand_abbreviations=expand_abbreviations,
                ruby=ruby,
                margins=margins,
                ignore_headers_footers=ignore_headers_footers,
                images=images,
                max_graphics=max_graphics,
                use_layout=use_layout,
                layout_engine=layout_engine,
            )

    def to_chunks(  # noqa: PLR0913 - keyword-only retrieval export options.
        self,
        pages: Iterable[int] | None = None,
        *,
        max_chars: int = _chunks._DEFAULT_MAX_CHARS,  # noqa: SLF001
        provenance: bool = False,
        table_strategy: Literal["lines", "text"] | None = "lines",
        use_structure: Literal["auto", "always", "never"] = "auto",
        expand_abbreviations: bool = False,
        ruby: RubyMode = "omit",
        margins: float | tuple[float, float] | tuple[float, float, float, float] | None = None,
        ignore_headers_footers: bool = False,
        images: str | os.PathLike[str] | Callable[[ExportedImage], str | None] | None = None,
        max_graphics: int | None = _markdown._DEFAULT_MAX_GRAPHICS,  # noqa: SLF001
        max_size: int | None = _chunks._DEFAULT_MAX_EXPORT_SIZE,  # noqa: SLF001
        use_layout: bool = False,
        layout_engine: LayoutEngine | None = None,
    ) -> list[Chunk]:
        """Return the elements of :meth:`to_json` grouped into retrieval chunks of at most ``max_chars`` characters.

        Page selection and extraction use one version even while another thread edits the document.
        With ``provenance=True``, each element supplies :attr:`Element.sources`. Their
        :meth:`RetrievalSource.resolve` reads the original content operator from the captured version.
        A split element keeps the contributors intersecting its own text.

        A chunk is a run of consecutive elements joined as Markdown, headings
        marked with ``#``; each heading starts a chunk, and
        :attr:`Chunk.section` names the headings above it. A paragraph,
        list item, or block quote longer than ``max_chars`` is split at white
        space, its pieces keeping its page and box; a table, image, heading,
        or code block is never split, and a chunk of one that is longer is
        :attr:`Chunk.oversized`. Every element keeps its page index, box, and
        any structure ``alt_text``, ``language``, or exported ``image``
        metadata, and :meth:`Chunk.to_dict` gives JSON-safe values. ``pages``,
        ``table_strategy``, ``use_structure``, ``expand_abbreviations``,
        ``ruby``, ``margins``, ``ignore_headers_footers``, ``images``,
        ``max_graphics``, ``use_layout``, ``layout_engine``, and ``max_size``
        are as for :meth:`to_json`.
        """
        _chunks.validate_max_chars(max_chars)
        _chunks.validate_options(
            table_strategy,
            max_size,
            provenance=provenance,
            use_structure=use_structure,
            expand_abbreviations=expand_abbreviations,
            ruby=ruby,
            margins=margins,
            ignore_headers_footers=ignore_headers_footers,
            images=images,
            max_graphics=max_graphics,
            use_layout=use_layout,
            layout_engine=layout_engine,
        )
        with self._export_view(pages) as export_pages:
            return _chunks.export_chunks(
                export_pages,
                max_chars=max_chars,
                table_strategy=table_strategy,
                max_size=max_size,
                provenance=provenance,
                use_structure=use_structure,
                expand_abbreviations=expand_abbreviations,
                ruby=ruby,
                margins=margins,
                ignore_headers_footers=ignore_headers_footers,
                images=images,
                max_graphics=max_graphics,
                use_layout=use_layout,
                layout_engine=layout_engine,
            )

    def flatten(self, *, annotations: bool = True, widgets: bool = True) -> None:
        """Draw annotation and widget appearances into page content and take them off their pages.

        ``annotations`` covers every annotation but links, which stay, and
        takes popups off with them; ``widgets`` covers form widgets and
        removes the interactive form. Each one is drawn as rendering shows
        it: its normal appearance mapped onto its rectangle, or the
        appearance that rendering draws for one stored without, and hidden
        ones leave undrawn. A widget without an appearance draws nothing;
        fill fields first, which draws them. The edit is one step.
        """
        _validate_bool("annotations", annotations)
        _validate_bool("widgets", widgets)
        _core.flatten(self._core(), None, annotations, widgets)

    def sanitize(  # noqa: PLR0913 - one switch per kind
        self,
        path: str | os.PathLike[str],
        /,
        *,
        javascript: bool = True,
        actions: bool = True,
        attachments: bool = True,
        metadata: bool = True,
        comments: bool = True,
        hidden_text: bool = True,
        unused: bool = True,
    ) -> SanitizeReport:
        """Remove hidden or active content in one transaction and save the document in full to ``path``.

        ``javascript`` removes every action whose ``/Next`` chain runs
        JavaScript and the document's JavaScript name tree; ``actions``
        removes every action: ``/A``, ``/OpenAction``, and ``/AA``, while
        links keep their ``/Dest`` destinations. ``attachments`` removes
        the embedded file name tree, portfolios, ``/AF`` associations, and
        file attachment annotations. ``metadata`` removes the Info
        dictionary and every ``/Metadata`` and ``/PieceInfo``. ``comments``
        removes markup annotations and their pop-ups, keeping links and
        widgets. ``hidden_text`` removes text shown in rendering mode 3, as
        OCR layers are, from page content and from the form XObjects that
        pages and appearances paint, each with the mode it is painted in; a
        form painted both invisibly and visibly keeps the text that it
        does not hide itself. ``unused`` writes only the objects that the
        trailer reaches.

        The save is never incremental, so the file has one revision. The
        returned :class:`SanitizeReport` counts what each kind removed and
        reports, as :meth:`changes` does before the save, the signatures
        and profile claims that the result breaks, and the claims that it
        no longer makes, as removing the XMP metadata drops them. The
        document in memory
        keeps the edits, which :attr:`history` can undo.
        """
        self._ensure_open()
        return sanitize(
            self,
            path,
            javascript=javascript,
            actions=actions,
            attachments=attachments,
            metadata=metadata,
            comments=comments,
            hidden_text=hidden_text,
            unused=unused,
        )

    def subset_fonts(self) -> tuple[SubsetFont, ...]:
        """Subset embedded Type 1, TrueType, OpenType and CFF programs to the glyphs that the pages draw, as one step.

        The glyphs are those that rendering draws with every optional
        content group on, with the glyphs that they draw as composite
        components or ``seac`` accents. A subset keeps every glyph ID and
        empties the outlines of the others, so text, encodings, widths, and
        ToUnicode are unchanged; the font names gain a subset tag. Programs
        that annotation appearances or the form's default resources reach,
        and Type 3 fonts, stay whole. Type 1 subsets retain the clear dictionary,
        hints, subroutines, and glyph order and update the encrypted segment
        length. Unrecognized CMap or font layouts stay whole. The result
        lists programs that shrank. :attr:`history` can undo the step.
        """
        self._ensure_open()
        return subset_fonts(self)

    def write_cmap(  # noqa: PLR0913 - the identifiers and writing mode are PDF CMap fields.
        self,
        mapping: Mapping[bytes, int],
        /,
        *,
        name: str,
        registry: bytes = b"Adobe",
        ordering: bytes = b"Identity",
        supplement: int = 0,
        vertical: bool = False,
        stream: Stream | None = None,
    ) -> Stream:
        """Create or replace an embedded code-to-CID encoding CMap for a Type 0 font.

        Map one-to-four-byte character codes to integer CIDs from 0 through
        65535. Codes must be prefix-free, so a reader can tell their lengths.
        Choose registry, ordering and supplement for the descendant CIDFont's
        character collection. The stream and its dictionary share the same
        name and writing mode. Assign the result to the font's ``/Encoding``.
        Passing an existing CMap stream updates it in one undo step, retaining
        its object number and clearing its previous base CMap.
        """
        return write_cmap(
            self,
            mapping,
            name=name,
            registry=registry,
            ordering=ordering,
            supplement=supplement,
            vertical=vertical,
            stream=stream,
        )

    def font_program(self, font: int | FontInfo) -> FontProgram | None:
        """Return the embedded program of a font, by its object number or a :class:`FontInfo` from ``page.fonts()``.

        The program is the decoded ``FontFile``, ``FontFile2``, or
        ``FontFile3`` stream of the font's descriptor, or of a ``Type0``
        font's descendant font; ``None`` when the font embeds none, as Type 3
        fonts and the standard 14 fonts do. A value that is not a font
        dictionary, or a :class:`FontInfo` of another document, raises
        :class:`ValueError`.
        """
        self._ensure_open()
        return font_program(self, font)

    def close(self) -> None:
        """Close the document and release its data; later operations raise :class:`DocumentClosedError`."""
        self._doc.close()
        with self._lock:
            self._closed = True
            self._drawn = None
            self._fallback = None
            self._form_font = None
            self._access = None

    def _ensure_open(self) -> None:
        """Refuse operations on a closed document."""
        if self._closed:
            msg = "document closed"
            raise DocumentClosedError(msg)

    def __enter__(self) -> Self:
        """Enter a context manager and return this document."""
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_value: BaseException | None,
        traceback: TracebackType | None,
    ) -> None:
        """Close the document when leaving a context manager."""
        self.close()

    def __repr__(self) -> str:
        """Return a representation containing the open or closed state."""
        state = "closed " if self._closed else ""
        return f"<{state}pyropdf.Document>"


#: zlib's highest compression level, which ``compression_level`` takes.
_MAX_COMPRESSION_LEVEL = 9
#: Highest 32-bit PDF object number accepted in a per-stream filter mapping.
_MAX_OBJECT_NUMBER = 0xFFFF_FFFF
#: Supported explicit stream filter names for ``Document.save(stream_filter=...)``.
_STREAM_FILTERS = frozenset({"keep", "none", "FlateDecode", "ASCII85Decode", "ASCIIHexDecode", "RunLengthDecode"})


def _validate_bool(name: str, value: object) -> None:
    """Refuse a value that is not a bool."""
    if not isinstance(value, bool):
        msg = f"{name} must be a bool: {value!r}"
        raise TypeError(msg)


def _normalize_stream_filter_entry(xref: object, name: object) -> tuple[int, str]:
    """Validate one ``(xref, filter)`` pair from a per-stream filter mapping."""
    if isinstance(xref, bool) or not isinstance(xref, int):
        msg = f"stream_filter keys must be object-number ints: {xref!r}"
        raise TypeError(msg)
    if not 1 <= xref <= _MAX_OBJECT_NUMBER:
        msg = f"stream_filter object number must be positive and 32-bit: {xref}"
        raise ValueError(msg)
    if name is None:
        return xref, "none"
    if not isinstance(name, str):
        msg = f"stream_filter values must be filter names or None: {name!r}"
        raise TypeError(msg)
    if name not in _STREAM_FILTERS:
        msg = f"unsupported stream_filter for object {xref}: {name!r}"
        raise ValueError(msg)
    return xref, name


def _normalize_stream_filter(stream_filter: object) -> tuple[str | None, list[tuple[int, str]] | None]:
    """Validate ``stream_filter`` and split it into document-wide or per-object core arguments."""
    if stream_filter is None:
        return None, None
    if isinstance(stream_filter, str):
        if stream_filter not in _STREAM_FILTERS:
            msg = (
                "stream_filter must be 'keep', 'none', 'FlateDecode', 'ASCII85Decode', "
                f"'ASCIIHexDecode', 'RunLengthDecode', a mapping, or None: {stream_filter!r}"
            )
            raise ValueError(msg)
        return stream_filter, None
    if isinstance(stream_filter, Mapping):
        return None, [_normalize_stream_filter_entry(xref, name) for xref, name in stream_filter.items()]
    msg = f"stream_filter must be a filter name, a mapping of xref to filter, or None: {stream_filter!r}"
    raise TypeError(msg)


def _check_save_option_conflicts(  # noqa: PLR0913 - mirrors Document.save keyword options
    *,
    compress: bool,
    decompress: bool,
    cross_reference: object,
    object_streams: bool,
    prune: bool,
    dedupe: bool,
    linearize: bool,
    ascii: bool,  # noqa: A002 - public full-save option
    pretty: bool,
    stream_filter: object,
) -> None:
    """Validate cross-option invariants for full saves."""
    if compress and decompress:
        msg = "decompress=True needs compress=False, which would compress the streams again"
        raise ValueError(msg)
    if stream_filter is not None and (compress or decompress):
        msg = "stream_filter cannot be combined with compress=True or decompress=True"
        raise ValueError(msg)
    if cross_reference not in (None, "table", "stream", "hybrid"):
        msg = f"cross_reference must be 'table', 'stream', 'hybrid', or None: {cross_reference!r}"
        raise ValueError(msg)
    if dedupe and not prune:
        msg = "dedupe=True needs prune=True, which leaves the merged objects out"
        raise ValueError(msg)
    if object_streams and cross_reference == "table":
        msg = "object_streams=True needs cross_reference='stream', 'hybrid', or None"
        raise ValueError(msg)
    if linearize:
        _refuse_linearized_options(
            cross_reference=cross_reference,
            object_streams=object_streams,
            dedupe=dedupe,
            ascii=ascii,
            pretty=pretty,
        )


#: Tuple of normalized save options passed to core ``save_path`` / ``to_bytes``.
_CoreSaveOptions = tuple[
    bool,
    int | None,
    bool,
    bool,
    bool | None,
    bool,
    bool,
    bool,
    bool,
    bool,
    bool,
    bool,
    str | None,
    list[tuple[int, str]] | None,
    int,
]


def _remap_stream_filters(
    options: _CoreSaveOptions,
    remap: Mapping[int, list[int]],
) -> _CoreSaveOptions:
    """Apply content-stream xref remaps produced by ``clean=True`` to per-stream overrides."""
    (
        prune,
        compress,
        decompress,
        renew_id,
        stream,
        object_streams,
        renumber,
        dedupe,
        linearize,
        hybrid,
        ascii_mode,
        pretty,
        default_filter,
        per_stream,
        filter_level,
    ) = options
    if not remap or not per_stream:
        return options
    remapped: list[tuple[int, str]] = []
    for xref, name in per_stream:
        targets = remap.get(xref)
        if targets:
            remapped.extend((target, name) for target in targets)
        else:
            remapped.append((xref, name))
    return (
        prune,
        compress,
        decompress,
        renew_id,
        stream,
        object_streams,
        renumber,
        dedupe,
        linearize,
        hybrid,
        ascii_mode,
        pretty,
        default_filter,
        remapped,
        filter_level,
    )


def _save_options(  # noqa: PLR0913 - the save options are all keyword-only
    *,
    incremental: bool,
    prune: bool,
    compress: bool,
    compression_level: int,
    decompress: bool,
    keep_id: bool,
    cross_reference: object,
    object_streams: bool,
    renumber: bool,
    dedupe: bool,
    linearize: bool,
    clean: bool,
    ascii: bool,  # noqa: A002 - public full-save option
    pretty: bool,
    stream_filter: object,
) -> _CoreSaveOptions:
    """Check the save options, and return them as the core's save methods take them.

    They are ``prune``, the ``compress`` level, ``decompress``, ``renew_id``,
    ``cross_reference_stream``, ``object_streams``, ``renumber``,
    ``dedupe``, ``linearize``, ``hybrid_reference``, ``ascii``, ``pretty``,
    ``stream_filter``, ``stream_filters``, and ``filter_level``.
    """
    flags = {
        "incremental": incremental,
        "prune": prune,
        "compress": compress,
        "decompress": decompress,
        "keep_id": keep_id,
        "object_streams": object_streams,
        "renumber": renumber,
        "dedupe": dedupe,
        "linearize": linearize,
        "clean": clean,
        "ascii": ascii,
        "pretty": pretty,
    }
    for name, value in flags.items():
        _validate_bool(name, value)
    if isinstance(compression_level, bool) or not isinstance(compression_level, int):
        msg = f"compression_level must be an integer from 0 through 9: {compression_level!r}"
        raise TypeError(msg)
    if not 0 <= compression_level <= _MAX_COMPRESSION_LEVEL:
        msg = f"compression_level must be from 0 through 9: {compression_level}"
        raise ValueError(msg)
    default_filter, per_stream_filters = _normalize_stream_filter(stream_filter)
    if incremental:
        _refuse_full_save_options(
            prune=prune,
            decompress=decompress,
            cross_reference=cross_reference,
            object_streams=object_streams,
            renumber=renumber,
            dedupe=dedupe,
            linearize=linearize,
            clean=clean,
            ascii=ascii,
            pretty=pretty,
            stream_filter=stream_filter,
        )
    _check_save_option_conflicts(
        compress=compress,
        decompress=decompress,
        cross_reference=cross_reference,
        object_streams=object_streams,
        prune=prune,
        dedupe=dedupe,
        linearize=linearize,
        ascii=ascii,
        pretty=pretty,
        stream_filter=stream_filter,
    )
    stream = None if cross_reference in (None, "hybrid") else cross_reference == "stream"
    return (
        prune,
        compression_level if compress else None,
        decompress,
        not keep_id,
        stream,
        object_streams,
        renumber,
        dedupe,
        linearize,
        cross_reference == "hybrid",
        ascii,
        pretty,
        default_filter,
        per_stream_filters,
        compression_level,
    )


def _refuse_linearized_options(
    *,
    cross_reference: object,
    object_streams: bool,
    dedupe: bool,
    ascii: bool,  # noqa: A002 - public full-save option
    pretty: bool,
) -> None:
    """Raise ValueError for an option that a linearized file cannot hold."""
    conflicts = {
        "cross_reference='stream'": cross_reference == "stream",
        "cross_reference='hybrid'": cross_reference == "hybrid",
        "object_streams=True": object_streams,
        "dedupe=True": dedupe,
        "ascii=True": ascii,
        "pretty=True": pretty,
    }
    for name, given in conflicts.items():
        if given:
            msg = (
                "linearize=True writes a cross-reference table without object streams, merged objects, "
                f"or ASCII/pretty formatting, so it refuses {name}"
            )
            raise ValueError(msg)


def _refuse_full_save_options(  # noqa: PLR0913 - the save options are all keyword-only
    *,
    prune: bool,
    decompress: bool,
    cross_reference: object,
    object_streams: bool,
    renumber: bool,
    dedupe: bool,
    linearize: bool,
    clean: bool,
    ascii: bool,  # noqa: A002 - public full-save option
    pretty: bool,
    stream_filter: object,
) -> None:
    """Raise :class:`ValueError` for an option that an incremental save refuses, as only a full save takes it."""
    kept = {
        "prune": (prune, "the objects"),
        "decompress": (decompress, "the streams"),
        "cross_reference and object_streams": (cross_reference is not None or object_streams, "the form"),
        "renumber": (renumber, "the numbers"),
        "dedupe": (dedupe, "the objects"),
        "linearize": (linearize, "the order"),
        "clean": (clean, "the original content streams"),
        "ascii": (ascii, "the original bytes"),
        "pretty": (pretty, "the original formatting"),
        "stream_filter": (stream_filter is not None, "the streams"),
    }
    for name, (given, what) in kept.items():
        if given:
            verb = "require" if " and " in name else "requires"
            msg = f"{name} {verb} a full save: an incremental save keeps {what} of the opened file"
            raise ValueError(msg)


def _resolve_limits(limits: object) -> DocumentLimits:
    """Return ``limits``, or the default limits for ``None``."""
    if limits is None:
        return DocumentLimits()
    if not isinstance(limits, DocumentLimits):
        msg = f"limits must be a DocumentLimits instance or None: {limits!r}"
        raise TypeError(msg)
    return limits


def _open_source(source: object) -> tuple[str | None, bytes | bytearray | memoryview | None]:
    """Split a source into a file path or a buffer holding the document."""
    if isinstance(source, (bytes, bytearray, memoryview)):
        return None, source
    if isinstance(source, (str, os.PathLike)):
        path = os.fspath(source)
        if isinstance(path, str):
            return path, None
    if hasattr(source, "read"):
        msg = f"source must be a path or bytes; read the file object first: {type(source).__name__}"
        raise TypeError(msg)
    msg = f"source must be a path (str or os.PathLike[str]) or bytes, bytearray, or memoryview: {type(source).__name__}"
    raise TypeError(msg)


def open(  # noqa: A001 - the package's entry point, pyropdf.open.
    source: str | os.PathLike[str] | bytes | bytearray | memoryview,
    /,
    *,
    password: str | None = None,
    credential: RecipientCredential | None = None,
    limits: DocumentLimits | None = None,
) -> Document:
    """Open a PDF from a file path or from the bytes of a document.

    A document with an empty user password decrypts on its own; any other
    encrypted document needs ``password``, or :meth:`Document.unlock` after
    opening, and refuses to read its objects until then. A wrong password
    raises :class:`PasswordError`. Passwords are capped at 127 UTF-8 bytes.

    Use ``credential`` for an RSA recipient-encrypted PDF.

    Opening reads the cross-reference data only; ``bytes`` are read in place,
    without a copy, and other buffers are copied. ``limits`` bounds the work,
    and :meth:`DocumentLimits.web` also reads every object at open. Input that is not a readable PDF, including empty
    input, raises :class:`MalformedPdfError`, and a missing file raises
    :class:`FileNotFoundError`.
    """
    path, data = _open_source(source)
    secret, recipient = _open_credentials(password, credential)
    resolved = _resolve_limits(limits)
    document = Document.__new__(Document)
    if data is not None:
        buffer = data
        document._setup(lambda lim: _Document.open_buffer(buffer, lim, secret, recipient), resolved)  # noqa: SLF001
    elif path is not None:
        file = path
        document._setup(lambda lim: _Document.open_path(file, lim, secret, recipient), resolved)  # noqa: SLF001
    return document


@dataclass(frozen=True, slots=True, kw_only=True)
class Probe:
    """What :func:`probe` reads without loading the whole document."""

    #: The number of pages, as the page tree's root counts them.
    page_count: int
    #: The PDF version of the header, such as ``"1.7"``.
    version: str
    #: Whether the document is encrypted and the password given, if any, did not unlock it.
    needs_password: bool
    #: Whether reading it needed cross-reference recovery.
    is_repaired: bool
    #: The Info dictionary's text entries that are present: ``title``,
    #: ``author``, ``subject``, ``keywords``, ``creator``, ``producer``,
    #: ``created``, and ``modified``, the last two as PDF date strings.
    #: A locked document reports none.
    metadata: Mapping[str, str]

    def __post_init__(self) -> None:
        """Take a read-only snapshot of the supplied metadata mapping."""
        object.__setattr__(self, "metadata", MappingProxyType(dict(self.metadata)))


def probe(
    source: str | os.PathLike[str] | bytes | bytearray | memoryview,
    /,
    *,
    password: str | None = None,
    credential: RecipientCredential | None = None,
    max_file_size: int | None = None,
) -> Probe:
    """Read the page count, version, encryption, and metadata without loading the whole document.

    Use ``credential`` for a recipient-encrypted PDF. This suits scanning many files.
    ``max_file_size`` refuses larger input
    before parsing with :class:`LimitError` code ``file_size``; ``None``, the
    default, leaves it unbounded. The metadata text is capped at 1 MiB, and
    passwords at 127 UTF-8 bytes; a wrong password raises :class:`PasswordError`.
    """
    path, data = _open_source(source)
    _validate_optional_positive_int("max_file_size", max_file_size)
    secret, recipient = _open_credentials(password, credential)
    page_count, version, encrypted, repaired, raw = _probe(path, data, max_file_size, secret, recipient)
    return Probe(
        page_count=page_count,
        version=version,
        needs_password=encrypted,
        is_repaired=repaired,
        metadata={name: raw[key] for name, key in _PROBE_METADATA_KEYS if key in raw},
    )


def _temporary_sibling_path(target: Path) -> Path:
    """Create one same-directory output path with normal umask permissions."""
    for _ in range(_TEMPORARY_FILE_ATTEMPTS):
        candidate = target.parent / f".pyropdf-{secrets.token_hex(16)}.tmp"
        try:
            descriptor = os.open(candidate, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o666)
        except FileExistsError:
            continue
        os.close(descriptor)
        return candidate
    msg = f"failed to create a unique temporary output beside {target}"
    raise FileExistsError(msg)


def _save_target_path(requested: Path) -> Path:
    """Return the file that a save replaces: the target of a final symlink, with Windows long paths supported.

    On Windows the path takes the verbatim prefix, after lexical
    normalization, which the prefix does not do, so that paths beyond 260
    characters save. Errors keep naming the caller's path.
    """
    target = requested
    if sys.platform == "win32":
        absolute = os.path.abspath(requested)  # noqa: PTH100 - lexical normalization must precede the prefix.
        if not absolute.startswith(("\\\\?\\", "\\\\.\\")):
            absolute = "\\\\?\\UNC\\" + absolute[2:] if absolute.startswith("\\\\") else "\\\\?\\" + absolute
        target = Path(absolute)
    return target.resolve(strict=False) if target.is_symlink() else target


def _copy_access_control(target: Path, temporary: Path, requested: Path) -> None:
    """Give a Windows sibling the target's access control list before any PDF data is written."""
    try:
        _core._copy_windows_dacl(target, temporary)  # noqa: SLF001
    except OSError as exc:
        msg = f"failed to save {requested}: {exc}"
        raise PdfError(msg) from exc


def _remove_temporary_output(temporary: Path) -> None:
    """Remove a temporary output, best effort, including a Windows file made read-only."""
    if sys.platform == "win32":
        with suppress(OSError):
            temporary.chmod(stat.S_IWRITE)
    with suppress(OSError):
        temporary.unlink()


def _atomic_save_file(filename: str | os.PathLike[str], writer: Callable[[str], None]) -> None:
    """Write a sibling file completely before atomically replacing the target."""
    requested = Path(filename)
    try:
        target = _save_target_path(requested)
        try:
            target_metadata = target.stat()
        except FileNotFoundError:
            target_mode = None
        else:
            target_mode = stat.S_IMODE(target_metadata.st_mode) if stat.S_ISREG(target_metadata.st_mode) else None
        temporary = _temporary_sibling_path(target)
    except (OSError, RuntimeError) as exc:
        msg = f"failed to save {requested}: {exc}"
        raise PdfError(msg) from exc
    replaced = False
    try:
        if sys.platform == "win32" and target_mode is not None:
            _copy_access_control(target, temporary, requested)
        try:
            writer(str(temporary))
        except PdfError as exc:
            # I/O errors name the output; name the caller's path instead.
            if str(temporary) not in str(exc):
                raise
            message = str(exc).replace(str(temporary), str(requested))
            raise PdfError(message) from exc
        try:
            if target_mode is not None:
                temporary.chmod(target_mode)
            temporary.replace(target)
        except OSError as exc:
            msg = f"failed to save {requested}: {exc}"
            raise PdfError(msg) from exc
        replaced = True
    finally:
        if not replaced:
            _remove_temporary_output(temporary)


__all__ = ["Document", "Probe", "open", "probe"]

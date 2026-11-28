"""Cleaning: normalize a page's content and drop the resources that it never names.

``page.clean_contents()`` writes the content again from the values of its
operations, one operation per line, so comments and redundant white space
go. A ``Q`` without its ``q`` is dropped, a ``q`` left open is closed at the
end, and an empty ``q Q`` or ``BT ET`` pair is removed: none of these change
what renders. The page then holds its own ``/Resources`` with only the
fonts, XObjects, graphics states, color spaces, patterns, shadings, and
property lists that the content names, and every other entry as it was.
Annotation and widget appearance streams are cleaned the same way, each
with its own resources.

Resources stay whole where something drawn may borrow them: a Form XObject
or a Type 3 font without resources of its own draws with the resources of
the content that uses it (ISO 32000-2 7.8.3 and 9.6.4). The default color
spaces stay too, since device color operators use them by name.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from pyropdf import _core

if TYPE_CHECKING:
    from pyropdf._document import Document
    from pyropdf._page import Page

#: Annotations and distinct appearance streams that ``clean_page`` collects on one page.
_MAX_APPEARANCES = 4096


def clean_page(page: Page, *, annotations: bool) -> None:
    """Clean ``page``'s content and, with ``annotations``, its appearance streams, in one transaction."""
    if not _core.clean_page(
        page._document._core(),  # noqa: SLF001
        page._number,  # noqa: SLF001
        page._generation,  # noqa: SLF001
        annotations,
        _MAX_APPEARANCES,
    ):
        raise page._stale()  # noqa: SLF001


def clean_document(document: Document, *, annotations: bool = True) -> dict[int, list[int]]:
    """Clean every page's content and annotation appearance streams in one transaction.

    Unshared single-stream page contents are rewritten in place so their object
    numbers stay intact; when multi-stream or shared contents are replaced by a
    new stream, returns ``{old_xref: [new_xref, ...]}`` so callers can remap
    per-stream save options such as ``stream_filter``.
    """
    return _core.clean_document(document._core(), annotations, _MAX_APPEARANCES)  # noqa: SLF001

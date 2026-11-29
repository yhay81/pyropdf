"""Page labels: ``Document.page_labels`` ranges and ``Page.label`` (ISO 32000-2 12.4.2).

The store keeps each page's label when pages are inserted, moved, or
removed (``pyropdf_store::refs::labels``), so this module only reads and
replaces the catalog's ``/PageLabels`` number tree.
"""

from __future__ import annotations

import enum
from dataclasses import dataclass
from typing import TYPE_CHECKING

from pyropdf import _core
from pyropdf._errors import LimitError
from pyropdf._objects import Name, _encode, _unlocked

if TYPE_CHECKING:
    from collections.abc import Iterable

    from pyropdf._document import Document
    from pyropdf._limit_codes import LimitCode

#: Ranges that one tree holds or that one assignment writes.
_MAX_PAGE_LABEL_RANGES = 4096
#: UTF-8 bytes of the styles and prefixes of one tree or one assignment.
_MAX_PAGE_LABEL_TEXT_SIZE = 1024 * 1024


class PageLabelStyle(enum.StrEnum):
    """How a page-label range numbers its pages (``/S``, ISO 32000-2 table 161)."""

    DECIMAL = "D"
    """1, 2, 3"""
    UPPER_ROMAN = "R"
    """I, II, III"""
    LOWER_ROMAN = "r"
    """i, ii, iii"""
    UPPER_LETTERS = "A"
    """A to Z, then AA to ZZ"""
    LOWER_LETTERS = "a"
    """a to z, then aa to zz"""


@dataclass(frozen=True, slots=True, init=False)
class PageLabelRange:
    """The labels of the pages from ``start`` up to the next range.

    A page is labeled ``prefix`` followed by its number in ``style``,
    counting from ``first`` at ``start``; ``style=None`` labels it with the
    prefix alone.
    """

    start: int
    """The zero-based first page of the range."""
    style: PageLabelStyle | None
    prefix: str
    first: int
    """The number of the range's first page."""

    def __init__(
        self,
        start: int,
        style: PageLabelStyle | str | None = PageLabelStyle.DECIMAL,
        prefix: str = "",
        first: int = 1,
    ) -> None:
        """Validate the fields; ``style`` takes a member or its value, such as ``"r"``."""
        for name, value in (("start", start), ("first", first)):
            if isinstance(value, bool) or not isinstance(value, int):
                msg = f"{name} must be an int: {value!r}"
                raise TypeError(msg)
        if start < 0:
            msg = f"start must not be negative: {start}"
            raise ValueError(msg)
        if first < 1:
            msg = f"first must be at least 1: {first}"
            raise ValueError(msg)
        if style is not None:
            try:
                style = PageLabelStyle(style)
            except ValueError:
                msg = f"style must be a PageLabelStyle or None: {style!r}"
                raise ValueError(msg) from None
        if not isinstance(prefix, str):
            msg = f"prefix must be a str: {prefix!r}"
            raise TypeError(msg)
        object.__setattr__(self, "start", start)
        object.__setattr__(self, "style", style)
        object.__setattr__(self, "prefix", prefix)
        object.__setattr__(self, "first", first)

    def label(self, page: int) -> str:
        """Return the label of zero-based ``page``, which the range must cover."""
        return _format_label(page - self.start + self.first, self.style, self.prefix)


def _format_label(number: int, style: PageLabelStyle | str | None, prefix: str) -> str:
    """Format validated public ranges and rows returned directly from the native index."""
    match style:
        case PageLabelStyle.DECIMAL:
            digits = str(number)
        case PageLabelStyle.UPPER_ROMAN:
            digits = _roman(number)
        case PageLabelStyle.LOWER_ROMAN:
            digits = _roman(number).lower()
        case PageLabelStyle.UPPER_LETTERS:
            digits = _letters(number)
        case PageLabelStyle.LOWER_LETTERS:
            digits = _letters(number).lower()
        case _:
            digits = ""
    return prefix + digits


_ROMAN = (
    (1000, "M"),
    (900, "CM"),
    (500, "D"),
    (400, "CD"),
    (100, "C"),
    (90, "XC"),
    (50, "L"),
    (40, "XL"),
    (10, "X"),
    (9, "IX"),
    (5, "V"),
    (4, "IV"),
    (1, "I"),
)


def _roman(n: int) -> str:
    """Convert a positive integer to uppercase Roman numerals."""
    out = []
    for value, symbol in _ROMAN:
        count, n = divmod(n, value)
        out.append(symbol * count)
    return "".join(out)


def _letters(n: int) -> str:
    """Convert a positive integer to PDF's A..Z, AA..ZZ, AAA... form."""
    letter = chr(ord("A") + (n - 1) % 26)
    return letter * ((n - 1) // 26 + 1)


def _text_size(text: str) -> int:
    return len(text.encode("utf-8", "surrogatepass"))


def _read_page_labels(document: Document) -> list[PageLabelRange]:
    """Materialize the public ranges from the current version's sorted index."""
    return [PageLabelRange(*row) for row in _core.page_label_ranges(_unlocked(document))]


def _labeled(document: Document, label: str) -> list[int]:
    """Search each range once, clipped to the pages of the same version."""
    count, rows = _core.page_label_intervals(_unlocked(document))
    matches: list[int] = []
    for at, (start, style, prefix, first) in enumerate(rows):
        if start >= count:
            break
        end = min(count, rows[at + 1][0]) if at + 1 < len(rows) else count
        if style is None:
            if label == prefix:
                matches.extend(range(start, end))
            continue
        if not label.startswith(prefix):
            continue
        # Some PDF labels repeat a letter once per 26 or a Roman M per 1,000.
        # Bound prospective formatting by the query even for a very large /St.
        width = len(label) - len(prefix)
        if style in ("A", "a"):
            end = min(end, start + 26 * width - first + 1)
        elif style in ("R", "r"):
            end = min(end, start + 1000 * (width + 1) - first)
        matches.extend(
            index for index in range(start, end) if _format_label(index - start + first, style, prefix) == label
        )
    return matches


def _validated(ranges: Iterable[PageLabelRange]) -> list[PageLabelRange]:
    """Return ``ranges`` in page order, checked against the limits and ISO 32000-2 12.4.2."""
    items: list[PageLabelRange] = []
    text = 0
    for page_range in ranges:
        if len(items) == _MAX_PAGE_LABEL_RANGES:
            msg = f"page labels cannot hold more than {_MAX_PAGE_LABEL_RANGES} ranges"
            raise ValueError(msg)
        if not isinstance(page_range, PageLabelRange):
            msg = f"page labels are PageLabelRange records: {type(page_range).__name__}"
            raise TypeError(msg)
        text += _text_size(page_range.prefix)
        if text > _MAX_PAGE_LABEL_TEXT_SIZE:
            msg = f"the page label prefixes are longer than {_MAX_PAGE_LABEL_TEXT_SIZE} bytes in UTF-8"
            code: LimitCode = "page_label_input_size"
            raise LimitError(code, msg)
        items.append(page_range)
    starts = [page_range.start for page_range in items]
    if len(set(starts)) != len(starts):
        msg = f"page label ranges start on distinct pages: {sorted(starts)}"
        raise ValueError(msg)
    if items and min(starts) != 0:
        msg = "the first page label range must start at page 0 (ISO 32000-2 12.4.2)"
        raise ValueError(msg)
    return sorted(items, key=lambda page_range: page_range.start)


def _entry(page_range: PageLabelRange) -> dict[str, object]:
    """Return the label dictionary of ``page_range``, without its defaults."""
    entry: dict[str, object] = {}
    if page_range.style is not None:
        entry["S"] = Name(page_range.style.value)
    if page_range.prefix:
        entry["P"] = page_range.prefix
    if page_range.first != 1:
        entry["St"] = page_range.first
    return entry


def _write_page_labels(document: Document, ranges: Iterable[PageLabelRange]) -> None:
    """Replace the page labels with ``ranges``; an empty iterable removes them."""
    items = _validated(ranges)
    _core.page_labels_write(
        document._core(),  # noqa: SLF001
        [(item.start, _encode(document, _entry(item), 1)) for item in items],
    )


# The package re-exports these names; reprs, pickles, and documentation name them.
for _public in (PageLabelStyle, PageLabelRange):
    _public.__module__ = "pyropdf"

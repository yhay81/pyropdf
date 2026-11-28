"""ISO 32000-2 Annex Q transparency detection on the current store version.

The walk executes in Rust on the current store version under the operation's
budget, retaining only the pieces of graphics state Annex Q tests at paint time;
it never rasterizes the page.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from pyropdf import _core

if TYPE_CHECKING:
    from pyropdf._page import Page


def uses_transparency(page: Page) -> bool:
    """Evaluate the page in one read budget, including all annotation appearances."""
    result = _core.page_uses_transparency(page._document._core(), page._number, page._generation)  # noqa: SLF001
    if result is None:
        raise page._stale()  # noqa: SLF001
    return result

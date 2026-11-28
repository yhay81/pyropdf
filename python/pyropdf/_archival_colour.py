"""Static evidence for the PDF/A restrictions on *used* device colour spaces."""

from __future__ import annotations

from typing import TYPE_CHECKING

from pyropdf import _core

if TYPE_CHECKING:
    from pyropdf._document import Document


def archival_colour(document: Document, claim: str) -> tuple[str | None, bool]:
    """Return a demonstrated device violation and whether some colour uses remain unchecked."""
    return _core.archival_colour(document._core(), claim)  # noqa: SLF001

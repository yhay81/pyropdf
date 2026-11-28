"""Sanitizing: remove hidden or active content and write the document as one revision.

``doc.sanitize(path)`` removes each chosen kind of content in one
transaction, reports the signatures and PDF/A or PDF/UA claims that the
result breaks, and saves the document in full, so the file has no
incremental history; with ``unused=True`` the save writes only the objects
that the trailer reaches (ISO 32000-2 section 7.5.6).
"""

from __future__ import annotations

from dataclasses import dataclass
from types import MappingProxyType
from typing import TYPE_CHECKING

from pyropdf import _core

if TYPE_CHECKING:
    import os
    from collections.abc import Mapping

    from pyropdf._changes import ChangeReport
    from pyropdf._document import Document
    from pyropdf._objects import Dictionary

#: Form XObjects, appearance streams included, that hidden text removal visits.
_MAX_FORMS = 4096
#: The order in which the kinds are removed and reported.
KINDS = ("javascript", "actions", "attachments", "metadata", "comments", "hidden_text")


@dataclass(frozen=True, slots=True, kw_only=True)
class SanitizeReport:
    """What :meth:`Document.sanitize` removed, and what the result invalidates."""

    removed: Mapping[str, int]
    """For each chosen kind, the entries, annotations, or text operations removed."""
    changes: ChangeReport
    """The signatures and profile claims that the sanitized, fully saved document breaks."""
    dropped_claims: tuple[str, ...]
    """The PDF/A, PDF/UA, PDF/X, and PDF/VT claims that the document no longer makes, such as ``"PDF/A-2B"``."""

    def __post_init__(self) -> None:
        """Take a read-only snapshot of the supplied removed mapping."""
        object.__setattr__(self, "removed", MappingProxyType(dict(self.removed)))


def _claims(document: Document) -> tuple[str, ...]:
    profiles = document.profiles
    return tuple(claim for claim in (profiles.pdfa, profiles.pdfua, profiles.pdfx, profiles.pdfvt) if claim)


def _non_action_a(dictionary: Dictionary) -> bool:
    """Return whether ``/A`` on ``dictionary`` is structure attributes or movie activation, not an action."""
    kind = dictionary.get("Type")
    if kind == "StructElem":
        return True
    if kind is None and "S" in dictionary and "P" in dictionary and "Subtype" not in dictionary:
        return True
    return dictionary.get("Subtype") == "Movie"


def sanitize(  # noqa: PLR0913 - one switch per kind
    document: Document,
    path: str | os.PathLike[str],
    *,
    javascript: bool,
    actions: bool,
    attachments: bool,
    metadata: bool,
    comments: bool,
    hidden_text: bool,
    unused: bool,
) -> SanitizeReport:
    """Remove the chosen kinds in one transaction, then save the document in full to ``path``."""
    chosen = {
        "javascript": javascript,
        "actions": actions,
        "attachments": attachments,
        "metadata": metadata,
        "comments": comments,
        "hidden_text": hidden_text,
        "unused": unused,
    }
    for name, value in chosen.items():
        if not isinstance(value, bool):
            msg = f"{name} must be a bool: {value!r}"
            raise TypeError(msg)

    claims = _claims(document)
    removed = _core.sanitize_document(
        document._core(),  # noqa: SLF001
        javascript,
        actions,
        attachments,
        metadata,
        comments,
        hidden_text,
        _MAX_FORMS,
    )
    kept = set(_claims(document))
    report = SanitizeReport(
        removed=removed,
        changes=document.changes(incremental=False),
        dropped_claims=tuple(claim for claim in claims if claim not in kept),
    )
    document.save(path, prune=unused)
    return report


# The package re-exports this name; reprs, pickles, and documentation name it.
SanitizeReport.__module__ = "pyropdf"

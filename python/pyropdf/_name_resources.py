"""The catalog's resource name trees (ISO 32000-2, 7.7.4 and 7.9.6)."""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from typing import TYPE_CHECKING, Any

from pyropdf import _core
from pyropdf._attachments import _version
from pyropdf._errors import MalformedPdfError
from pyropdf._metadata import _require_version
from pyropdf._objects import (
    _CONTAINERS,
    Array,
    Dictionary,
    Name,
    Stream,
    _catalog,
    _decode,
    _encode,
    _unlocked,
)

if TYPE_CHECKING:
    from pyropdf._document import Document

# The other catalog trees have dedicated public writers.
_RESOURCE_VERSIONS = {
    "Dests": (1, 2),
    "AP": (1, 3),
    "Templates": (1, 3),
    "IDS": (1, 3),
    "URLS": (1, 3),
    "AlternatePresentations": (1, 4),
    "Renditions": (1, 5),
}
_DEPRECATED = frozenset({"IDS", "URLS", "AlternatePresentations"})


def _resource_key(key: object) -> bytes:
    if not isinstance(key, bytes):
        msg = "catalog resource keys must be PDF byte strings"
        raise TypeError(msg)
    return bytes(key)


def _check_resource_owner(document: Document, value: Dictionary | Array) -> None:
    if value._document is not document:  # noqa: SLF001 - a resource must belong to this store.
        msg = "a catalog resource from another document cannot be written"
        raise ValueError(msg)


def _is_capture_set(document: Document, value: object) -> bool:
    if not isinstance(value, Dictionary) or isinstance(value, Stream):
        return False
    _check_resource_owner(document, value)
    return value.get("Type", Name("SpiderContentSet")) == Name("SpiderContentSet") and value.get("S") in (
        Name("SPS"),
        Name("SIS"),
    )


def _capture_value(document: Document, value: object, budget: _core._OperationBudget) -> bool:
    if not isinstance(value, (Array, list, tuple)):
        return isinstance(value, Dictionary) and value.is_indirect and _is_capture_set(document, value)
    if isinstance(value, Array):
        _check_resource_owner(document, value)
    count = len(value)
    budget.charge("named_destination_edge_count", count)
    budget.charge("memory_size", 128 * count)
    for member in value:
        budget.poll()
        if not _is_capture_set(document, member):
            return False
    return True


def _decode_tree_value(
    document: Document,
    leaf_root: tuple[int, int] | None,
    leaf_path: list[int | bytes],
    tagged_val: object,
) -> Any:  # noqa: ANN401 - a PDF value is any of several types.
    if isinstance(tagged_val, tuple) and tagged_val[0] in _CONTAINERS and tagged_val[1] is None:
        return _CONTAINERS[tagged_val[0]](document, leaf_root, tuple(leaf_path))
    return _decode(document, tagged_val, None, 0)


class NamedResources(Mapping[bytes, object]):
    """Live byte-string keys and PDF objects in one catalog resource name tree.

    Use :meth:`Document.named_resources` with ``AP``, ``Templates``, ``IDS``,
    ``URLS``, ``AlternatePresentations``, ``Renditions`` or ``Dests``.
    Values use the document's object model. An ``IDS`` or ``URLS`` value
    can also be an array of Web Capture page and image sets. Reading a target
    has no viewer side effects. Malformed or cyclic trees raise :class:`MalformedPdfError`.
    """

    __slots__ = ("_document", "_kind")

    def __init__(self, document: Document, kind: str) -> None:
        """Select an ISO catalog resource tree by its PDF key."""
        if kind not in _RESOURCE_VERSIONS:
            msg = f"unsupported resource name tree: {kind!r}"
            raise ValueError(msg)
        self._document, self._kind = document, kind

    def _root(self) -> Dictionary | None:
        names = _catalog(self._document).get("Names")
        if names is None:
            return None
        if not isinstance(names, Dictionary) or isinstance(names, Stream):
            msg = "the catalog Names entry must be a dictionary"
            raise MalformedPdfError(msg)
        root = names.get(self._kind)
        if root is not None and (not isinstance(root, Dictionary) or isinstance(root, Stream)):
            msg = "the catalog name tree root must be a dictionary"
            raise MalformedPdfError(msg)
        return root

    def __iter__(self) -> Iterator[bytes]:
        """Return the raw keys in PDF byte order."""
        root = self._root()
        if root is None:
            return iter(())
        return iter(_core.name_tree_keys(_unlocked(self._document), root._root, list(root._path), named_resources=True))  # noqa: SLF001

    def __len__(self) -> int:
        """Return the number of entries."""
        root = self._root()
        if root is None:
            return 0
        return _core.name_tree_len(_unlocked(self._document), root._root, list(root._path), named_resources=True)  # noqa: SLF001

    def __getitem__(self, key: bytes) -> object:
        """Return the referenced PDF object; a missing key raises :class:`KeyError`."""
        raw = _resource_key(key)
        root = self._root()
        if root is None:
            raise KeyError(raw)
        found = _core.name_tree_get(
            _unlocked(self._document),
            root._root,  # noqa: SLF001
            list(root._path),  # noqa: SLF001
            raw,
            validate=True,
            named_resources=True,
        )
        if found is None:
            raise KeyError(raw)
        leaf_root, leaf_path, tagged_val = found
        return _decode_tree_value(self._document, leaf_root, leaf_path, tagged_val)

    def __setitem__(self, key: bytes, value: object) -> None:
        """Insert or replace one resource, preserving the other names and trees."""
        self._edit(_resource_key(key), value, remove=False)

    def __delitem__(self, key: bytes) -> None:
        """Remove a resource name while retaining the resource object for other owners."""
        self._edit(_resource_key(key), None, remove=True)

    def _edit(self, key: bytes, value: object, *, remove: bool) -> None:
        doc, kind = self._document, self._kind
        with doc.transaction("edit catalog named resource"):
            if remove:
                _core.catalog_name_tree_remove(_unlocked(doc), kind, key)
                return

            def apply(budget: _core._OperationBudget) -> None:
                budget.check("named_destination_text_size", len(key))
                self._validate_value(value, budget)
                allow_new = not (kind in _DEPRECATED and _version(doc) >= (2, 0))
                encoded = _encode(doc, value, 0)
                _core.catalog_name_tree_insert(_unlocked(doc), kind, key, encoded, allow_new)
                _require_version(doc, _catalog(doc), _RESOURCE_VERSIONS[kind])

            _core.read_operation(_unlocked(doc), apply)

    def _validate_value(self, value: object, budget: _core._OperationBudget) -> None:
        if self._kind == "Dests":
            if isinstance(value, (Dictionary, Array, dict, list, tuple)):
                return
        elif self._kind in {"IDS", "URLS"}:
            if _capture_value(self._document, value, budget):
                return
        elif isinstance(value, Dictionary) and value.is_indirect:
            if self._kind == "AP" and isinstance(value, Stream) and value.get("Subtype") == Name("Form"):
                return
            if self._kind == "Templates" and value.get("Type") == Name("Page"):
                return
            if self._kind == "Renditions" and value.get("S") in (Name("MR"), Name("SR")):
                return
            if self._kind == "AlternatePresentations" and value.get("Type") == Name("SlideShow"):
                return
        msg = f"invalid resource object for the {self._kind} name tree"
        raise ValueError(msg)


NamedResources.__module__ = "pyropdf"

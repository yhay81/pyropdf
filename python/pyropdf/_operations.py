"""Operator-level content: content streams as sequences of operations.

``Page.operations`` reads a page's content as hayro tokenizes it. Every
operation that a parse produced remembers its bytes, so writing an unchanged
operation writes those bytes again, and only new or replaced operations are
written from their values. Ported from pylopdf's src/pylopdf/_operations.py
at 036be111cafe77755db4bb2be17bc70a8f2f9d82.
"""

from __future__ import annotations

import math
import operator
import sys
from collections.abc import Iterable, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from decimal import Decimal
from typing import Any, cast, overload

from pyropdf import _core
from pyropdf._errors import LimitError
from pyropdf._limits import _validate_optional_positive_int
from pyropdf._objects import Name, Real, String, _decimal_lexeme, _encode_text_string, _name_bytes, _name_text

#: Operations that a parse returns by default (``content_operation_count``).
_DEFAULT_MAX_OPERATIONS = 1 << 20

#: Bytes of content that ``Operations.parse`` accepts by default (``content_input_size``).
_DEFAULT_MAX_CONTENT_SIZE = 64 * 1024 * 1024

#: Nesting of arrays and dictionaries in one operand, the depth that the
#: core reads.
_MAX_OPERAND_DEPTH = 64

_WHITESPACE = b"\x00\t\n\x0c\r "
_DELIMITERS = b"()<>[]{}/%"
#: Regular characters, which operators consist of (ISO 32000-2 §7.2.3).
_REGULAR_BYTES = frozenset(range(256)) - frozenset(_WHITESPACE) - frozenset(_DELIMITERS)
#: Regular characters that a name writes without a ``#`` escape.
_PLAIN_NAME_BYTES = frozenset(range(0x21, 0x7F)) - frozenset(_DELIMITERS) - {ord("#")}


@dataclass(frozen=True, slots=True)
class Operation:
    """One content-stream operation: an operator and its operands.

    ``operator`` is the operator's text, such as ``"Tj"`` or ``"cm"``.
    ``operands`` holds the values that precede it, as the object model reads
    them: ``None``, ``bool``, ``int``, :class:`Real`, :class:`Name`,
    :class:`String`, tuples for arrays, and read-only mappings keyed by name text.
    A plain ``str`` operand is written as a text string, as in the object
    model; write :class:`String` or ``bytes`` for the bytes that a font
    shows.
    """

    operator: str
    operands: tuple[Any, ...] = ()
    _source: bytes | None = field(default=None, init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        """Check the operator and turn the operands into a tuple."""
        if not isinstance(self.operator, str):
            msg = f"operator must be a str: {self.operator!r}"
            raise TypeError(msg)
        data = _name_bytes(self.operator)
        if not data or not all(byte in _REGULAR_BYTES for byte in data):
            msg = f"an operator is a run of regular characters, such as 'Tj': {self.operator!r}"
            raise ValueError(msg)
        if data == b"BI":
            msg = "write an inline image as InlineImage(dictionary, data)"
            raise ValueError(msg)
        if isinstance(self.operands, (str, bytes)) or not isinstance(self.operands, Iterable):
            msg = f"operands must be a sequence of values: {self.operands!r}"
            raise TypeError(msg)
        object.__setattr__(self, "operands", tuple(_freeze_value(operand, 0) for operand in self.operands))


@dataclass(frozen=True, slots=True)
class InlineImage:
    """An inline image: its dictionary, keyed by name text as written, and its data.

    The read-only dictionary keeps the abbreviations of ISO 32000-2 §8.9.7 as the
    stream wrote them (``W``, ``H``, ``BPC``, ``CS``, ``F``), and ``data``
    holds the bytes between ``ID`` and ``EI``, still encoded with the
    dictionary's filters, without the white-space byte before ``EI``, which
    writing adds back.
    """

    dictionary: Mapping[str, Any]
    data: bytes
    _source: bytes | tuple[bytes, bytes] | None = field(default=None, init=False, repr=False, compare=False)

    def __post_init__(self) -> None:
        """Check the dictionary and copy it and the data."""
        if not isinstance(self.dictionary, Mapping):
            msg = f"dictionary must be a mapping: {self.dictionary!r}"
            raise TypeError(msg)
        if not isinstance(self.data, (bytes, bytearray, memoryview)):
            msg = f"data must be bytes: {type(self.data).__name__}"
            raise TypeError(msg)
        object.__setattr__(self, "dictionary", _freeze_value(self.dictionary, 0))
        object.__setattr__(self, "data", bytes(self.data))

    def __getstate__(self) -> list[object]:
        """Store the original three dataclass fields in a pickle readable by earlier releases."""
        source = self._source
        if isinstance(source, tuple):
            before, after = source
            return [self.dictionary, self.data, b"".join((before, self.data, after))]
        return [self.dictionary, self.data, source]

    @property
    def operator(self) -> str:
        """Return ``"BI"``, so that every item of :class:`Operations` has an operator."""
        return "BI"

    @property
    def operands(self) -> tuple[Any, ...]:
        """Return ``()``: an inline image holds its dictionary and data instead."""
        return ()


class _ParsedItems(Sequence[Operation | InlineImage]):
    """A slice of an immutable native snapshot with shared, on-demand public rows."""

    __slots__ = ("cache", "indices", "native")

    def __init__(
        self, native: _core._ParsedOperations, indices: range, cache: dict[int, Operation | InlineImage]
    ) -> None:
        self.native, self.indices, self.cache = native, indices, cache

    @overload
    def __getitem__(self, index: int) -> Operation | InlineImage: ...
    @overload
    def __getitem__(self, index: slice) -> _ParsedItems: ...
    def __getitem__(self, index: int | slice) -> Operation | InlineImage | _ParsedItems:
        if isinstance(index, slice):
            return _ParsedItems(self.native, self.indices[index], self.cache)
        if not hasattr(type(index), "__index__"):
            msg = f"tuple indices must be integers or slices, not {type(index).__name__}"
            raise TypeError(msg)
        offset = operator.index(index)
        try:
            at = self.indices[offset]
        except IndexError:
            # Preserve the public tuple-backed sequence's overflow and bounds errors.
            if not -sys.maxsize - 1 <= offset <= sys.maxsize:
                msg = f"cannot fit '{type(index).__name__}' into an index-sized integer"
            else:
                msg = "tuple index out of range"
            raise IndexError(msg) from None
        return self._row(at)

    def _row(self, at: int) -> Operation | InlineImage:
        existing = self.cache.get(at)
        if existing is not None:
            return existing
        entry = self.native.row(at)
        if entry[0] == "i":
            item: Operation | InlineImage = InlineImage(_entries(entry[1]), entry[2])
        else:
            item = _read_operation(_name_text(entry[1]), tuple(_value(value) for value in entry[2]))
        object.__setattr__(item, "_source", entry[3])
        return self.cache.setdefault(at, item)

    def __len__(self) -> int:
        return len(self.indices)

    def __iter__(self) -> Iterator[Operation | InlineImage]:
        return (self._row(at) for at in self.indices)


class Operations(Sequence["Operation | InlineImage"]):
    """An immutable sequence of content-stream operations.

    ``Operations.parse(data)`` reads a content stream as hayro tokenizes it,
    and ``to_bytes()`` writes it back: operations that the parse produced
    write their original bytes, comments and white space included, so
    ``Operations.parse(data).to_bytes() == data``, and new operations are
    written from their values. Bytes after the last operation that hayro
    reads, such as content after an operation that it cannot read, stay in
    ``tail`` and are written last.
    """

    __slots__ = ("_items", "_tail")

    def __init__(self, items: Iterable[Operation | InlineImage] = (), *, tail: bytes = b"") -> None:
        """Collect the operations; each must be an :class:`Operation` or :class:`InlineImage`."""
        collected = tuple(items)
        for item in collected:
            if not isinstance(item, (Operation, InlineImage)):
                msg = f"an Operations item is an Operation or InlineImage: {item!r}"
                raise TypeError(msg)
        if not isinstance(tail, bytes):
            msg = f"tail must be bytes: {type(tail).__name__}"
            raise TypeError(msg)
        self._items: tuple[Operation | InlineImage, ...] | _ParsedItems = collected
        self._tail: bytes | None = tail

    @classmethod
    def parse(
        cls,
        data: bytes,
        /,
        *,
        max_operations: int | None = _DEFAULT_MAX_OPERATIONS,
        max_size: int | None = _DEFAULT_MAX_CONTENT_SIZE,
    ) -> Operations:
        """Read a decoded content stream, such as a Form XObject's ``Stream.read()``.

        ``max_size`` bounds the input in bytes (``content_input_size``) and
        ``max_operations`` the operations returned
        (``content_operation_count``); ``None`` lifts either for trusted
        input. The GIL is released while the content is read.
        """
        if not isinstance(data, (bytes, bytearray, memoryview)):
            msg = f"data must be bytes: {type(data).__name__}"
            raise TypeError(msg)
        _validate_optional_positive_int("max_operations", max_operations)
        _validate_optional_positive_int("max_size", max_size)
        return _from_core(_core.parse_operations(bytes(data), max_operations, max_size))

    @property
    def tail(self) -> bytes:
        """Return the bytes after the last operation."""
        if self._tail is None:
            self._tail = cast("_ParsedItems", self._items).native.tail()
        return self._tail

    def to_bytes(self) -> bytes:
        """Write the operations as content-stream bytes."""
        return self._to_bytes(max_size=_DEFAULT_MAX_CONTENT_SIZE)

    def _to_bytes(
        self,
        *,
        max_size: int | None = _DEFAULT_MAX_CONTENT_SIZE,
        document: _core._Document | None = None,
    ) -> bytes:
        """Serialize operations in Rust with F6 ``content_input_size`` accounting."""
        _validate_optional_positive_int("max_size", max_size)
        if isinstance(self._items, _ParsedItems):
            indices = self._items.indices
            count = len(indices)
            # Python ranges accept arbitrary precision steps. After slicing,
            # only steps between two retained rows need to cross the boundary.
            return self._items.native.serialize(
                (indices.start if count else 0, indices.step if count > 1 else 1, count),
                self._tail != b"",
                max_size,
                document,
            )
        return _core.serialize_operations([_encode_item(item) for item in self._items], self.tail, max_size, document)

    @overload
    def __getitem__(self, index: int) -> Operation | InlineImage: ...
    @overload
    def __getitem__(self, index: slice) -> Operations: ...
    def __getitem__(self, index: int | slice) -> Operation | InlineImage | Operations:
        """Return one operation, or the operations of a slice without the tail."""
        if isinstance(index, slice):
            items = self._items[index]
            if isinstance(items, _ParsedItems):
                return _from_items(items, b"")
            return Operations(items)
        return self._items[index]

    def __len__(self) -> int:
        """Return the number of operations."""
        return len(self._items)

    def __iter__(self) -> Iterator[Operation | InlineImage]:
        """Iterate over the operations."""
        return iter(self._items)

    def __eq__(self, other: object) -> bool:
        """Compare the operations and the tail."""
        if not isinstance(other, Operations):
            return NotImplemented
        return self is other or (
            len(self) == len(other)
            and all(left == right for left, right in zip(self, other, strict=True))
            and self.tail == other.tail
        )

    def __hash__(self) -> int:
        """Hash the operations and the tail."""
        return hash((tuple(self._items), self.tail))

    def __repr__(self) -> str:
        """Return ``Operations(<count> operations)``."""
        return f"Operations({len(self._items)} operations)"

    def __getstate__(self) -> tuple[object, dict[str, object]]:
        """Preserve the original portable slot state, including for native snapshots."""
        attributes, slots = cast("tuple[object, dict[str, object]]", object.__getstate__(self))
        return attributes, {**slots, "_items": tuple(self._items), "_tail": self.tail}


def _from_items(items: _ParsedItems, tail: bytes | None) -> Operations:
    result = object.__new__(Operations)
    result._items, result._tail = items, tail
    return result


def _from_core(raw: _core._ParsedOperations) -> Operations:
    """Keep the owned Rust snapshot after closing or editing its source document."""
    return _from_items(_ParsedItems(raw, range(len(raw)), {}), None)


def _read_operation(operator: str, operands: tuple[Any, ...]) -> Operation:
    """Return an operation as the core read it.

    A ``BI`` whose image the content does not finish, without ``ID`` or
    ``EI``, reaches here as an operation. A program must write an inline
    image as :class:`InlineImage`, but reading keeps this one, whose source
    bytes write the content back as it was.
    """
    if operator != "BI":
        return Operation(operator, operands)
    item = object.__new__(Operation)
    object.__setattr__(item, "operator", operator)
    object.__setattr__(item, "operands", operands)
    object.__setattr__(item, "_source", None)
    return item


def _value(value: Any) -> Any:  # noqa: ANN401 - operands are any object-model value.
    """Convert one tagged operand that the core read, which nests at most 64 levels."""
    if not isinstance(value, tuple):
        return value
    tag = value[0]
    if tag == "f":
        return Real._make(value[1], value[2])
    if tag == "n":
        # A name read from content may begin with an escaped slash, which
        # the constructor refuses as a likely mistake.
        return str.__new__(Name, _name_text(value[1]))
    if tag == "s":
        return String(value[1])
    if tag == "a":
        return tuple(_value(item) for item in value[1])
    return _OperandDictionary(_entries(value[1]))


def _entries(entries: list[tuple[bytes, Any]]) -> dict[str, Any]:
    """Convert the tagged entries of a dictionary, keyed by name text."""
    return {_name_text(key): _value(item) for key, item in entries}


class _OperandDictionary(Mapping[str, Any]):
    """A read-only, picklable dictionary with owned, recursively frozen values."""

    __slots__ = ("_entries",)

    def __init__(self, entries: dict[str, Any]) -> None:
        self._entries = entries

    def __getitem__(self, key: str) -> Any:  # noqa: ANN401 - any PDF operand.
        return self._entries[key]

    def __iter__(self) -> Iterator[str]:
        return iter(self._entries)

    def __len__(self) -> int:
        return len(self._entries)

    def __repr__(self) -> str:
        return repr(self._entries)


def _freeze_value(value: Any, depth: int) -> Any:  # noqa: ANN401 - any operand.
    """Validate one operand and detach nested containers and mutable byte buffers."""
    if isinstance(value, (float, Decimal)):
        if not (value.is_finite() if isinstance(value, Decimal) else math.isfinite(value)):
            msg = f"a PDF number is finite: {value!r}"
            raise ValueError(msg)
        return value
    if isinstance(value, (bytearray, memoryview)):
        return bytes(value)
    if value is None or isinstance(value, (bool, int, str, bytes)):
        return value
    if depth >= _MAX_OPERAND_DEPTH:
        msg = f"an operand nests arrays and dictionaries deeper than {_MAX_OPERAND_DEPTH} levels"
        code = "object_value_depth"
        raise LimitError(code, msg)
    if isinstance(value, Mapping):
        entries: dict[str, Any] = {}
        for key, item in value.items():
            if not isinstance(key, str) or not key:
                msg = f"a dictionary key is non-empty name text: {key!r}"
                raise TypeError(msg)
            entries[key] = _freeze_value(item, depth + 1)
        return _OperandDictionary(entries)
    if isinstance(value, (list, tuple)):
        return tuple(_freeze_value(item, depth + 1) for item in value)
    msg = f"cannot write a {type(value).__name__} as a content operand: {value!r}"
    raise TypeError(msg)


def _encode_item(item: Operation | InlineImage) -> tuple[Any, ...]:
    """Encode one operation or inline image for Rust serialization."""
    source = item._source  # noqa: SLF001 - the module's own records.
    if isinstance(source, tuple) and isinstance(item, InlineImage):
        before, after = source
        return ("p", before, item.data, after)
    if source is not None:
        return ("r", source, isinstance(item, InlineImage))
    if isinstance(item, InlineImage):
        entries = [(_name_bytes(k), _encode_operand(v)) for k, v in item.dictionary.items()]
        return ("i", entries, item.data)
    return ("o", _name_bytes(item.operator), [_encode_operand(op) for op in item.operands])


def _encode_operand(value: Any) -> Any:  # noqa: ANN401, PLR0911 - operands are any frozen object-model value.
    """Convert one frozen operand to the tagged form that Rust writes."""
    if value is None or isinstance(value, (bool, int)):
        return value
    if isinstance(value, Real):
        return ("f", float(value), value.lexeme)
    if isinstance(value, Decimal):
        return ("f", float(value), _decimal_lexeme(value))
    if isinstance(value, float):
        return ("f", value, None)
    if isinstance(value, Name):
        return ("n", _name_bytes(value))
    if isinstance(value, str):
        return ("s", _encode_text_string(value))
    if isinstance(value, bytes):
        return ("s", value)
    if isinstance(value, Mapping):
        return ("d", [(_name_bytes(k), _encode_operand(v)) for k, v in value.items()])
    return ("a", [_encode_operand(item) for item in value])


def _real(value: float) -> bytes:
    """Write a real in its shortest form without an exponent, which PDF numbers cannot hold."""
    text = repr(float(value))
    if "e" in text or "E" in text:
        text = format(Decimal(text), "f")
    text = text.removesuffix(".0")
    if text == "-0":
        text = "0"
    return text.encode()


__all__ = ["InlineImage", "Operation", "Operations"]

"""Measure Python allocations while reading placement metadata from a large single-IDAT PNG."""

# ruff: noqa: INP001, T201 -- standalone evidence driver writes JSON.
from __future__ import annotations

import argparse
import json
import platform
import statistics
import struct
import tracemalloc
import zlib
from typing import TYPE_CHECKING

from pyropdf import _core, _pages

if TYPE_CHECKING:
    from collections.abc import Callable


def _chunk(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(body, zlib.crc32(kind)))


def _gray_png(height: int) -> tuple[bytes, int]:
    width = 8192
    # One zero filter byte followed by 8-bit gray samples on each row.
    data = zlib.compress(bytes((width + 1) * height), level=0)
    image = (
        b"\x89PNG\r\n\x1a\n"
        + _chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
        + _chunk(b"pHYs", struct.pack(">IIB", 2835, 3780, 1))
        + _chunk(b"IDAT", data)
        + _chunk(b"IEND", b"")
    )
    return image, len(data)


def _measure(height: int, reader: Callable[[bytes], object], *, native: bool) -> dict[str, object]:
    png, idat = _gray_png(height)
    expected = (8192, height, (72.0, 96.0), 1) if native else ((72.0, 96.0), 1)
    peaks = []
    for _ in range(5):
        tracemalloc.start()
        try:
            result = reader(png)
            peak = tracemalloc.get_traced_memory()[1]
        finally:
            tracemalloc.stop()
        if result != expected:
            msg = f"unexpected metadata: {result!r}"
            raise ValueError(msg)
        peaks.append(peak)
    return {"idat_bytes": idat, "python_peak_bytes": peaks, "median_peak_bytes": statistics.median(peaks)}


def main() -> None:
    """Benchmark the selected implementation after constructing each input."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("implementation", choices=("python", "rust"))
    native = parser.parse_args().implementation == "rust"
    reader = _core.image_placement if native else vars(_pages)["_png_info"]
    result = {
        "implementation": "rust" if native else "python",
        "python": platform.python_version(),
        "platform": platform.platform(),
        "1_mib": _measure(128, reader, native=native),
        "32_mib": _measure(4096, reader, native=native),
    }
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()

"""Count public Python glyph records and time hybrid OCR on text-only corpus pages (#1307)."""

# ruff: noqa: INP001, S101 - standalone measurement with contract checks.
from __future__ import annotations

import sys
from pathlib import Path
from statistics import median
from time import perf_counter_ns
from unittest.mock import patch

import pyropdf
from pyropdf import _content

ASSETS = Path(__file__).resolve().parents[2] / "tests" / "assets" / "real_world"


def measure(path: Path) -> tuple[int, float]:
    """Count glyph construction once, then time seven fresh reads without instrumentation."""
    with pyropdf.open(path) as doc, patch.object(_content, "_glyph", wraps=_content._glyph) as glyph:  # noqa: SLF001
        assert doc.pages[0].ocr(mode="hybrid") == []
        count = glyph.call_count
    times = []
    for _ in range(7):
        with pyropdf.open(path) as doc:
            page = doc.pages[0]
            start = perf_counter_ns()
            result = page.ocr(mode="hybrid")
            times.append((perf_counter_ns() - start) / 1e6)
            assert result == []
    return count, median(times)


if __name__ == "__main__":
    for name in ("bill-hr815.pdf", "usrguide.pdf"):
        count, elapsed = measure(ASSETS / name)
        sys.stdout.write(f"{name}: {count:,} Python Glyph objects; {elapsed:.2f} ms\n")

"""Measure the public character layout and check it against the independent column view."""

# ruff: noqa: INP001, S101 - standalone benchmark with private phase instrumentation.
from __future__ import annotations

import gc
import hashlib
import json
import platform
import sys
import tracemalloc
from pathlib import Path
from statistics import median
from time import perf_counter_ns
from typing import TYPE_CHECKING, Any
from unittest.mock import patch

import pyropdf
from pyropdf import _core, _page

if TYPE_CHECKING:
    from collections.abc import Callable

ASSETS = Path(__file__).resolve().parents[2] / "tests" / "assets" / "real_world"
TIME_REPEATS = 7
CASES = (
    ("f1040.pdf", {}),
    ("bill-hr815.pdf", {}),
    ("mhlw-doc.pdf", {"styles": True, "exact_bboxes": True, "unmapped": "glyph_id"}),
)


def fingerprint(layout: pyropdf.Layout) -> tuple[int, str]:
    """Include public serialization and every column's raw bytes in the comparison."""
    digest = hashlib.sha256()
    for value in (layout.to_html(), layout.to_xml(), json.dumps(layout.to_dict(), sort_keys=True)):
        digest.update(value.encode())
    if layout.chars is None:
        return 0, digest.hexdigest()
    for name in layout.chars.names:
        digest.update(layout.chars.column(name))
    records = [char for block in layout.blocks for line in block.lines for span in line.spans for char in span.chars]
    assert list(layout.chars) == records
    return len(records), digest.hexdigest()


def measure(page: pyropdf.Page, options: dict[str, Any]) -> dict[str, object]:
    """Time seven warm public calls, then measure Python heap peaks separately."""
    layout = page.layout(**options)
    count, digest = fingerprint(layout)
    del layout
    total: list[float] = []
    binding: list[float] = []
    assembly: list[float] = []

    def timed(function: Callable[..., Any], times: list[float]) -> Callable[..., Any]:
        def call(*args: Any, **kwargs: Any) -> Any:  # noqa: ANN401
            start = perf_counter_ns()
            value = function(*args, **kwargs)
            times.append((perf_counter_ns() - start) / 1e6)
            return value

        return call

    with (
        patch.object(_core, "page_layout", timed(_core.page_layout, binding)),
        patch.object(_page, "build_layout", timed(_page.build_layout, assembly)),
    ):
        for _ in range(TIME_REPEATS):
            gc.collect()
            start = perf_counter_ns()
            layout = page.layout(**options)
            total.append((perf_counter_ns() - start) / 1e6)
            del layout
    assert len(total) == len(binding) == len(assembly) == TIME_REPEATS

    peaks: list[int] = []
    for _ in range(3):
        gc.collect()
        tracemalloc.start()
        try:
            layout = page.layout(**options)
            peaks.append(tracemalloc.get_traced_memory()[1])
        finally:
            tracemalloc.stop()
        del layout
    return {
        "span_chars": count,
        "layout_sha256": digest,
        "total_median_ms": round(median(total), 3),
        "binding_median_ms": round(median(binding), 3),
        "python_assembly_median_ms": round(median(assembly), 3),
        "python_peak_median_bytes": median(peaks),
    }


if __name__ == "__main__":
    rows = []
    for name, base_options in CASES:
        with pyropdf.open(ASSETS / name) as doc:
            for chars in (False, True):
                options = {**base_options, "chars": chars}
                rows.append({"file": name, "options": options, **measure(doc.pages[0], options)})
    sys.stdout.write(
        json.dumps({"python": platform.python_version(), "machine": platform.machine(), "rows": rows}, indent=2) + "\n"
    )

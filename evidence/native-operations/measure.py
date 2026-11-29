"""Measure public Operations reads and writes on prepared content streams."""

# ruff: noqa: INP001, T201 -- standalone evidence script.
from __future__ import annotations

import gc
import json
import platform
import statistics
import time
import tracemalloc
from typing import TYPE_CHECKING

from pyropdf import Operations

if TYPE_CHECKING:
    from collections.abc import Callable


def measure(call: Callable[[], object], expected: object) -> dict[str, object]:
    """Check every public result, measuring time and traced allocations in separate runs."""
    if call() != expected:
        msg = "unexpected warm-up result"
        raise ValueError(msg)
    elapsed, peaks = [], []
    for _ in range(5):
        gc.collect()
        start = time.perf_counter_ns()
        result = call()
        elapsed.append((time.perf_counter_ns() - start) / 1_000_000)
        if result != expected:
            msg = "unexpected timed result"
            raise ValueError(msg)
        del result
    for _ in range(3):
        gc.collect()
        tracemalloc.start()
        try:
            result = call()
            peaks.append(tracemalloc.get_traced_memory()[1])
        finally:
            tracemalloc.stop()
        if result != expected:
            msg = "unexpected allocation result"
            raise ValueError(msg)
        del result
    return {
        "times_ms": [round(x, 3) for x in elapsed],
        "median_ms": round(statistics.median(elapsed), 3),
        "peaks_python_bytes": peaks,
        "median_peak_python_bytes": statistics.median(peaks),
    }


def main() -> None:
    """Inspect a page-like stream of vector operations and one four-MiB inline image."""
    drawing = b"0.1 0.2 0.3 rg 1 2 3 4 re f\n" * 2000 + b"% retained\n"
    image = b"BI /W 2048 /H 2048 /BPC 8 /CS /G ID " + b"A" * (2048 * 2048) + b"\nEI\n"
    print(
        json.dumps(
            {
                "python": platform.python_version(),
                "platform": platform.platform(),
                "drawing_bytes": len(drawing),
                "inline_bytes": len(image),
                "drawing_count": measure(lambda: len(Operations.parse(drawing)), 6000),
                "drawing_first": measure(lambda: Operations.parse(drawing)[0].operator, "rg"),
                "drawing_iterate": measure(lambda: sum(op.operator == "re" for op in Operations.parse(drawing)), 2000),
                "drawing_roundtrip": measure(lambda: Operations.parse(drawing).to_bytes(), drawing),
                "inline_count": measure(lambda: len(Operations.parse(image)), 1),
                "inline_first": measure(lambda: Operations.parse(image)[0].operator, "BI"),
                "inline_roundtrip": measure(lambda: Operations.parse(image).to_bytes(), image),
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()

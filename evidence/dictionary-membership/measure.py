# ruff: noqa: INP001, T201 - standalone measurement driver
"""Measure raw key membership time and single-query traced Python allocation separately."""

from __future__ import annotations

import argparse
import hashlib
import json
import platform
import statistics
import timeit
import tracemalloc
from pathlib import Path

import pyropdf
from pyropdf import _core

REPEATS = 7
QUERIES = 100


def measure(size: int) -> dict[str, dict[str, float | int]]:
    """Open one fixed dictionary and test the first, last and missing key."""
    source = pyropdf.Document()
    number = source.objects.add({f"K{i:05}": i for i in range(size)})
    source.catalog["Payload"] = source.objects[number]
    document = pyropdf.open(source.to_bytes())
    dictionary = document.catalog["Payload"]
    results = {}
    for position, key in (("first", "K00000"), ("last", f"K{size - 1:05}"), ("absent", "Missing")):
        expected = position != "absent"
        if (key in dictionary) != expected:
            msg = f"wrong membership result for {position}"
            raise RuntimeError(msg)
        timer = timeit.Timer("key in dictionary", globals={"dictionary": dictionary, "key": key})
        times = timer.repeat(REPEATS, QUERIES)
        peaks = []
        for _ in range(REPEATS):
            tracemalloc.start()
            _ = key in dictionary
            peaks.append(tracemalloc.get_traced_memory()[1])
            tracemalloc.stop()
        results[position] = {
            "median_ms_per_100": round(statistics.median(times) * 1000, 4),
            "median_peak_python_bytes_per_query": int(statistics.median(peaks)),
        }
    return results


def form_export() -> dict[str, int | float | str]:
    """Time the existing public XFDF export using a form with many membership queries."""
    path = Path(__file__).resolve().parents[2] / "tests/assets/real_world/f1040.pdf"
    document = pyropdf.open(path)
    form = document.form
    exported = form.to_xfdf().encode("utf-8")
    trials = timeit.Timer(form.to_xfdf).repeat(REPEATS, 10)
    return {
        "fields": len(form),
        "bytes": len(exported),
        "sha256": hashlib.sha256(exported).hexdigest(),
        "median_ms_per_export": round(statistics.median(trials) * 100, 4),
    }


def main() -> None:
    """Print measurements with the Python package and native extension used."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--implementation", required=True, choices=("before", "after"))
    args = parser.parse_args()
    if hasattr(_core, "object_contains_key") != (args.implementation == "after"):
        msg = "the extension does not match the requested implementation"
        raise RuntimeError(msg)
    print(
        json.dumps(
            {
                "implementation": args.implementation,
                "python": platform.python_version(),
                "package": pyropdf.__file__,
                "extension": _core.__file__,
                "results": {size: measure(size) for size in (128, 1024, 4096)},
                "f1040_xfdf": form_export(),
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()

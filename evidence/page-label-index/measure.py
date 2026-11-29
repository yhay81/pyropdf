# ruff: noqa: INP001, T201 - standalone measurement driver
"""Time public page-label operations and separately trace Python allocations and object reads."""

from __future__ import annotations

import argparse
import cProfile
import hashlib
import json
import platform
import statistics
import sys
import timeit
import tracemalloc
from pathlib import Path
from typing import TYPE_CHECKING

import pyropdf
from pyropdf import _core

if TYPE_CHECKING:
    from collections.abc import Callable

ROOT = Path(__file__).resolve().parents[2]
REPEATS = 7
WARM_BATCH = 3
COLD_BATCH = 11
PAGES = 128


def synthetic() -> bytes:
    """Build a fixed number tree with one range per page and 32 pairs per leaf."""
    sys.path.insert(0, str(ROOT / "tests"))
    from test_pages import build_raw_pdf  # noqa: PLC0415 - use the repository's raw PDF writer

    kids = " ".join(f"{10 + i} 0 R" for i in range(PAGES))
    leaves = range(10 + PAGES, 10 + PAGES + PAGES // 32)
    objects = {
        1: "<< /Type /Catalog /Pages 2 0 R /PageLabels 3 0 R >>",
        2: f"<< /Type /Pages /Count {PAGES} /Kids [{kids}] >>",
        3: "<< /Kids [" + " ".join(f"{kid} 0 R" for kid in leaves) + "] >>",
    }
    for page in range(PAGES):
        objects[10 + page] = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 3 3] >>"
    for leaf, start in zip(leaves, range(0, PAGES, 32), strict=True):
        pairs = " ".join(f"{at} << /S /D /P (test{at}-) >>" for at in range(start, start + 32))
        objects[leaf] = f"<< /Limits [{start} {start + 31}] /Nums [{pairs}] >>"
    return build_raw_pdf(objects)


def measure(call: Callable[[], object]) -> dict[str, float | int]:
    """Warm the operation, then measure elapsed time and peak allocation in separate runs."""
    call()
    times = [elapsed / WARM_BATCH for elapsed in timeit.Timer(call).repeat(REPEATS, WARM_BATCH)]
    peaks = []
    for _ in range(REPEATS):
        tracemalloc.start()
        call()
        peaks.append(tracemalloc.get_traced_memory()[1])
        tracemalloc.stop()
    return {"ms": round(statistics.median(times) * 1000, 4), "peak_python_bytes": int(statistics.median(peaks))}


def first_ranges(source: bytes) -> dict[str, float | int]:
    """Measure the first range read on fresh documents, excluding open and close."""
    times = []
    peaks = []
    for _ in range(REPEATS):
        batch = 0.0
        for _ in range(COLD_BATCH):
            with pyropdf.open(source) as doc:
                batch += timeit.Timer(lambda: doc.page_labels).timeit(1)
        times.append(batch / COLD_BATCH)
    for _ in range(REPEATS):
        with pyropdf.open(source) as doc:
            tracemalloc.start()
            _ = doc.page_labels
            peaks.append(tracemalloc.get_traced_memory()[1])
            tracemalloc.stop()
    return {"ms": round(statistics.median(times) * 1000, 4), "peak_python_bytes": int(statistics.median(peaks))}


def fixture(source: bytes, expected: list[str]) -> dict[str, object]:
    """Check the oracle and measure one reopened PDF."""
    with pyropdf.open(source) as doc:
        profile = cProfile.Profile()
        profile.enable()
        actual = [page.label for page in doc.pages]
        profile.disable()
        if actual != expected:
            msg = "full enumeration disagrees with the expected labels"
            raise RuntimeError(msg)
        query = expected[-1]
        if doc.pages.labeled(query) != [i for i, label in enumerate(expected) if label == query]:
            msg = "reverse lookup disagrees with the expected page positions"
            raise RuntimeError(msg)
        reads = sum(
            entry.callcount
            for entry in profile.getstats()
            if getattr(entry.code, "co_name", "") == "__getitem__"
            and str(entry.code.co_filename).endswith("/_objects.py")
        )
        return {
            "pages": len(actual),
            "ranges": len(doc.page_labels),
            "pdf_sha256": hashlib.sha256(source).hexdigest(),
            "labels_sha256": hashlib.sha256(json.dumps(actual).encode()).hexdigest(),
            "python_object_reads_first_enumeration": reads,
            "native_tree_walks": (
                _core.page_label_walk_count(doc._core()) if hasattr(_core, "page_label_walk_count") else None  # noqa: SLF001
            ),
            "first_document_ranges": first_ranges(source),
            "all_page_labels": measure(lambda: [page.label for page in doc.pages]),
            "document_ranges": measure(lambda: doc.page_labels),
            "labeled_last": measure(lambda: doc.pages.labeled(query)),
        }


def main() -> None:
    """Print results together with the selected Python and native modules."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("implementation", choices=("before", "after"))
    args = parser.parse_args()
    if hasattr(_core, "page_label_ranges") != (args.implementation == "after"):
        msg = "native extension does not match the requested implementation"
        raise RuntimeError(msg)
    corpus = "bill-hr815.pdf"
    oracle = json.loads((ROOT / "evidence/pymupdf-comparison/results/page-labels.json").read_text())
    print(
        json.dumps(
            {
                "implementation": args.implementation,
                "python": platform.python_version(),
                "package": pyropdf.__file__,
                "extension": _core.__file__,
                "many_ranges": fixture(synthetic(), [f"test{i}-1" for i in range(PAGES)]),
                "one_range": fixture(
                    (ROOT / "tests/assets/real_world" / corpus).read_bytes(), oracle["labels"][corpus]
                ),
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()

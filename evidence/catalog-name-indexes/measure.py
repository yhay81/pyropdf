"""Measure full attachment and named-page enumerations through their public APIs."""

# ruff: noqa: INP001, T201 -- standalone evidence script.
from __future__ import annotations

import gc
import hashlib
import json
import platform
import statistics
import time
import tracemalloc

import pyropdf
from pyropdf import _core


def fixture(count: int) -> bytes:
    """Two page targets and two trees with 32-pair leaves and mixed file specification slots."""
    objects = {
        1: "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 5 0 R /Pages 6 0 R >> >>",
        2: "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 10 10] >>",
        3: "<< /Type /Page /Parent 2 0 R >>",
        4: "<< /Type /Page /Parent 2 0 R >>",
    }
    file_kids, page_kids = [], []
    for start in range(0, count, 32):
        leaf = 7 + (start // 32) * 2
        file_pairs, page_pairs = [], []
        for i in range(start, min(count, start + 32)):
            key, filespec = f"(k{i:04d})", f"<< /F (f{i:04d}) >>"
            if i % 2:
                number = 100 + i
                objects[number] = filespec
                filespec = f"{number} 0 R"
            file_pairs.append(f"{key} {filespec}")
            page_pairs.append(f"{key} {3 + i % 2} 0 R")
        objects[leaf] = f"<< /Names [{' '.join(file_pairs)}] >>"
        objects[leaf + 1] = f"<< /Names [{' '.join(page_pairs)}] >>"
        file_kids.append(f"{leaf} 0 R")
        page_kids.append(f"{leaf + 1} 0 R")
    objects[5] = f"<< /Kids [{' '.join(file_kids)}] >>"
    objects[6] = f"<< /Kids [{' '.join(page_kids)}] >>"
    data = bytearray(b"%PDF-1.7\n")
    offsets = {}
    for number, body in sorted(objects.items()):
        offsets[number] = len(data)
        data.extend(f"{number} 0 obj\n{body}\nendobj\n".encode("ascii"))
    xref = len(data)
    size = max(objects) + 1
    data.extend(f"xref\n0 {size}\n0000000000 65535 f \n".encode("ascii"))
    for number in range(1, size):
        data.extend(
            f"{offsets[number]:010d} 00000 n \n".encode("ascii") if number in offsets else b"0000000000 00000 f \n"
        )
    data.extend(f"trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode("ascii"))
    return bytes(data)


def _digest(value: object) -> str:
    return hashlib.sha256(json.dumps(value, ensure_ascii=True, separators=(",", ":")).encode()).hexdigest()


def _values(doc: pyropdf.Document, collection: str) -> list[tuple[str, int | str]]:
    if collection == "attachments":
        return [(key, attachment.filename) for key, attachment in doc.attachments.items()]
    return [(key, page.xref) for key, page in doc.named_pages.items()]


def measure(data: bytes, count: int, collection: str) -> dict[str, object]:
    """Each measurement starts with an independent, newly opened document outside the timer."""
    expected = [(f"k{i:04d}", f"f{i:04d}" if collection == "attachments" else 3 + i % 2) for i in range(count)]
    # Warm interpreter paths separately. Each measured document still has cold object and index caches.
    with pyropdf.open(data) as warm:
        if _values(warm, collection) != expected:
            msg = "unexpected warm-up result"
            raise ValueError(msg)
    times, peaks = [], []
    for traced in (False, False, False, True, True):
        gc.collect()
        with pyropdf.open(data) as doc:
            if traced:
                tracemalloc.start()
            start = time.perf_counter_ns()
            try:
                values = _values(doc, collection)
                elapsed = (time.perf_counter_ns() - start) / 1e6
                if traced:
                    peaks.append(tracemalloc.get_traced_memory()[1])
                else:
                    times.append(round(elapsed, 4))
            finally:
                if traced:
                    tracemalloc.stop()
        if values != expected:
            msg = f"public output differs for {collection} at {count} entries"
            raise ValueError(msg)
        del values
    # The store exposes charges retained at operation end. This is distinct from a process peak.
    with pyropdf.open(data) as doc:

        def charge(budget: _core._OperationBudget) -> int:
            if _values(doc, collection) != expected:
                msg = "unexpected result during store allocation measurement"
                raise ValueError(msg)
            return budget.used("memory_size")

        native_charge = _core.read_operation(doc._core(), charge)  # noqa: SLF001 - store allocation meter.
    return {
        "store_memory_charge_bytes": native_charge,
        "times_ms": times,
        "median_ms": statistics.median(times),
        "peaks_python_bytes": peaks,
        "median_peak_python_bytes": statistics.median(peaks),
        "output_sha256": _digest(expected),
    }


def main() -> None:
    """Measure both collections on identical, deterministic inputs."""
    results = {}
    for count in (1, 32, 128, 256):
        data = fixture(count)
        results[count] = {
            "input_sha256": hashlib.sha256(data).hexdigest(),
            **{kind: measure(data, count, kind) for kind in ("attachments", "named_pages")},
        }
    print(
        json.dumps({"python": platform.python_version(), "platform": platform.platform(), "results": results}, indent=2)
    )


if __name__ == "__main__":
    main()

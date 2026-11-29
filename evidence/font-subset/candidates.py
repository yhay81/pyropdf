# ruff: noqa: INP001, S101, T201 - standalone evidence driver
"""Measure public subsetting with separate timing, profiling and save/render checks."""

from __future__ import annotations

import argparse
import cProfile
import hashlib
import json
import platform
import statistics
import time
from dataclasses import asdict
from pathlib import Path

import pyropdf

ASSETS = Path(__file__).resolve().parents[2] / "tests" / "assets" / "real_world"
TRIALS = 5


def measure(name: str) -> dict[str, object]:
    """Open fresh documents for each trial and compare every saved page to its input."""
    raw = (ASSETS / name).read_bytes()
    times = []
    for _ in range(TRIALS):
        doc = pyropdf.open(raw)
        start = time.perf_counter()
        doc.subset_fonts()
        times.append((time.perf_counter() - start) * 1000)
    doc = pyropdf.open(raw)
    profile = cProfile.Profile()
    with profile:
        report = doc.subset_fonts()
    calls = sum(
        entry.callcount
        for entry in profile.getstats()
        if not isinstance(entry.code, str)
        and Path(entry.code.co_filename).name == "_objects.py"
        and entry.code.co_name == "__getitem__"
    )
    saved = doc.to_bytes()
    reopened = pyropdf.open(saved)
    original = pyropdf.open(raw)
    pixels = hashlib.sha256()
    for before, after in zip(original.pages, reopened.pages, strict=True):
        assert before.text(unmapped="glyph_id") == after.text(unmapped="glyph_id")
        image = bytes(after.pixmap(dpi=36))
        assert image == bytes(before.pixmap(dpi=36))
        pixels.update(image)
    return {
        "time_ms": round(statistics.median(times), 3),
        "python_object_getitem": calls,
        "report": [asdict(item) for item in report],
        "saved_bytes": len(saved),
        "saved_sha256": hashlib.sha256(saved).hexdigest(),
        "pages": len(reopened.pages),
        "render_sha256": pixels.hexdigest(),
    }


def main() -> None:
    """Print the run and check output against an optional baseline JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compare", type=Path)
    args = parser.parse_args()
    results = {name: measure(name) for name in ("f1040.pdf", "mhlw-doc.pdf")}
    if args.compare is not None:
        expected = json.loads(args.compare.read_text())["results"]
        for name, result in results.items():
            for key in ("report", "saved_bytes", "saved_sha256", "pages", "render_sha256"):
                assert result[key] == expected[name][key], (name, key)
    print(json.dumps({"python": platform.python_version(), "package": pyropdf.__file__, "results": results}, indent=2))


if __name__ == "__main__":
    main()

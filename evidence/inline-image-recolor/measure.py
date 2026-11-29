"""Measure the public document recoloring call on the same low- and high-cardinality images."""

# ruff: noqa: INP001, T201 -- standalone benchmark emits JSON.
from __future__ import annotations

import argparse
import hashlib
import json
import platform
import statistics
import time
import zlib

import pyropdf


def measure(samples: bytes, repeats: int) -> dict[str, object]:
    """Time recoloring, excluding fixture creation, opening, and output verification."""
    with pyropdf.Document() as original:
        page = original.pages.new((256, 256))
        page.operations = pyropdf.Operations(
            [
                pyropdf.InlineImage(
                    {"W": 256, "H": 256, "CS": pyropdf.Name("RGB"), "BPC": 8, "F": pyropdf.Name("Fl")},
                    zlib.compress(samples),
                )
            ]
        )
        raw = original.to_bytes()

    weights = (0.299, 0.587, 0.114)
    expected = bytes(
        round(255 * sum(w * (v / 255) for w, v in zip(weights, rgb, strict=True)))
        for rgb in zip(*[iter(samples)] * 3, strict=True)
    )
    timings = []
    for _ in range(repeats + 1):
        with pyropdf.open(raw) as doc:
            start = time.thread_time_ns()
            report = doc.recolor("gray")
            timings.append((time.thread_time_ns() - start) / 1_000_000)
            (image,) = doc.pages[0].operations
            if (
                not isinstance(image, pyropdf.InlineImage)
                or report.images != 1
                or zlib.decompress(image.data) != expected
            ):
                msg = "unexpected recoloring report or output samples"
                raise ValueError(msg)
    return {
        "thread_cpu_ms": timings[1:],
        "median_ms": statistics.median(timings[1:]),
        "gray_sha256": hashlib.sha256(expected).hexdigest(),
    }


def main() -> None:
    """Print reproducible measurements as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repeats", type=int, default=5)
    args = parser.parse_args()
    colors = bytes(v for i in range(65536) for v in (i >> 8, i & 255, (i >> 8) ^ (i & 255)))
    result = {
        "python": platform.python_version(),
        "platform": platform.platform(),
        "size": [256, 256],
        "two_colors": measure(bytes((255, 0, 0, 0, 255, 0)) * 32768, args.repeats),
        "65536_colors": measure(colors, args.repeats),
    }
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()

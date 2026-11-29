"""Measure public signing, document timestamp, signature listing, and verification calls for #1305."""

# ruff: noqa: INP001, S101 - standalone evidence with contract assertions.
from __future__ import annotations

import argparse
import gc
import platform
import sys
import tracemalloc
from pathlib import Path
from statistics import median
from time import perf_counter_ns
from typing import TYPE_CHECKING, TypeVar

import pyropdf

if TYPE_CHECKING:
    from collections.abc import Callable

    from pyropdf._signing import Timestamper

# The checkout being measured supplies both its installed package and its test CA/TSA.
sys.path.insert(0, str(Path.cwd() / "tests"))
from test_signing import DER, DOCUMENT, _pem_signer, _timestamper, make_pki

T = TypeVar("T")
MIB = 1 << 20


def input_pdf(padding: int) -> bytes:
    """Add an uncompressed stream to the catalog of a single-page PDF."""
    with pyropdf.open(DOCUMENT) as doc:
        number = doc.objects.add_stream(b"X" * padding, filter=None)
        doc.catalog["BenchmarkData"] = doc.objects[number]
        data = doc.to_bytes()
        assert len(data) >= padding
        return data


def sample(call: Callable[[], T], *, trace: bool) -> tuple[T, float]:
    """Return one result and either peak traced MiB or untraced elapsed milliseconds."""
    gc.collect()
    if trace:
        tracemalloc.start()
        try:
            result = call()
            return result, tracemalloc.get_traced_memory()[1] / MIB
        finally:
            tracemalloc.stop()
    start = perf_counter_ns()
    result = call()
    return result, (perf_counter_ns() - start) / 1e6


def workflow(
    unsigned: bytes, signer: pyropdf.Signer, tsa: Timestamper, trust: list[bytes], *, trace: bool
) -> dict[str, float]:
    """Measure five calls with fresh documents and verify every produced revision."""
    readings = {}
    with pyropdf.open(unsigned) as doc:
        signed, readings["sign"] = sample(lambda: doc.sign("Approval", signer), trace=trace)
    with pyropdf.open(signed) as approved:
        stamped, readings["timestamp"] = sample(lambda: approved.timestamp(tsa, field="Archive"), trace=trace)
    assert stamped.startswith(signed)
    with pyropdf.open(stamped) as reopened:
        signatures, readings["list both"] = sample(lambda: reopened.signatures, trace=trace)
        approval, archive = signatures
        assert (approval.field, archive.field) == ("Approval", "Archive")
        report, readings["verify approval"] = sample(lambda: approval.verify(trust), trace=trace)
        assert report, report.problems
        assert report.trusted is True
        assert report.modifications == "none"
        report, readings["verify timestamp"] = sample(lambda: archive.verify(trust), trace=trace)
        assert report, report.problems
        assert report.trusted is True
        assert report.timestamp_valid is True
    return readings


def main() -> None:
    """Print medians for timing and allocation from separate runs."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mib", type=int, nargs="+", default=[4, 32], help="uncompressed payload sizes in MiB")
    parser.add_argument("--rounds", type=int, default=5, help="samples per metric after warm-up")
    args = parser.parse_args()
    if args.rounds < 1 or min(args.mib) < 1:
        parser.error("payload sizes and sample counts must be positive")
    pki = make_pki()
    signer = _pem_signer(pki)
    tsa = _timestamper(pki)
    trust = [pki.root.public_bytes(DER)]
    sys.stdout.write(
        f"Python {platform.python_version()}, {platform.system()} {platform.machine()}, {args.rounds} samples\n"
    )
    sys.stdout.write("| Payload | Input bytes | Operation | Median ms | Median peak Python MiB |\n")
    sys.stdout.write("| ---: | ---: | --- | ---: | ---: |\n")
    for size in args.mib:
        unsigned = input_pdf(size * MIB)
        workflow(unsigned, signer, tsa, trust, trace=False)
        times = [workflow(unsigned, signer, tsa, trust, trace=False) for _ in range(args.rounds)]
        peaks = [workflow(unsigned, signer, tsa, trust, trace=True) for _ in range(args.rounds)]
        for name in times[0]:
            elapsed = median(row[name] for row in times)
            peak = median(row[name] for row in peaks)
            sys.stdout.write(f"| {size} MiB | {len(unsigned):,} | {name} | {elapsed:.2f} | {peak:.3f} |\n")


if __name__ == "__main__":
    main()

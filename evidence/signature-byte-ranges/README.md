# Signature byte ranges

Issue #1305 moves the document timestamp and signature verification paths onto byte ranges held by the Rust store. This benchmark measures the Python allocation cost of the public calls that write, list, and verify signatures. The existing native P-256 signing path provides a control.

## Workload

The script adds one uncompressed stream of 4 or 32 MiB to the catalog of the single-page `pdf20-simple.pdf` corpus file. It saves one unsigned document for each size. Each trial uses the following operations.

1. Open the unsigned bytes and sign an approval field with a local P-256 key and SHA-256.
2. Reopen the signed bytes and append a document timestamp. An in-process pyHanko test authority returns a real RFC 3161 token. Its work is included in this measurement.
3. Reopen the timestamped document, list its two signatures, and verify each using the local CA. Check the field names, trust, original approval validity after timestamping, and timestamp validity.

Each size gets one warm-up workflow, then five timing workflows without allocation tracing and five separate workflows with allocation tracing. The script records medians. Input creation, opening documents, creating the test certificates and checking assertions are outside the readings. The bytes returned by a signing call are included in that call's peak. Listing and verification on the reopened document have separate readings. The traced peak counts allocations visible to Python during a single public call. Native allocations and total process memory are outside that metric.

## Run

Run from the repository root with the locked development dependencies on a standard GIL-enabled Python. The same script can measure a baseline checkout that predates this directory. Keep a copy of the script outside both checkouts and run it from each checkout after installing its package with the same interpreter and build profile.

```sh
uv sync --locked --python 3.11
uv run --no-sync python evidence/signature-byte-ranges/measure.py
```

Use `--mib 32 --rounds 1` for a quick run. The script prints input lengths, median milliseconds, and median peak Python allocations in MiB. See [the paired measurements](results/macos-arm64.md) for the baseline and migration runs.

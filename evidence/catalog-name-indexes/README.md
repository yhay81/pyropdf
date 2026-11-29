# Catalog name-tree indexes

The driver opens deterministic PDFs with 1, 32, 128 and 256 keys per collection. Leaves hold up to 32 pairs. File specifications alternate between direct array slots and indirect objects. Named-page keys alternate between two page identities. For every entry it verifies the exact ordered pair of key and filename or key and page object number against the fixture. The JSON files include SHA-256 digests of the inputs and ordered outputs.

Each time covers one full public enumeration, including the first index build. Opening the PDF and checking the output are outside the timer. After a separate warm-up, three runs measure wall time and two separate runs measure peak bytes in Python’s allocation tracer. Every run opens a fresh document. A further enumeration reads the store’s memory charge at the end of the operation. This meter includes the retained index and other store charges. The Python peak and the store charge measure different allocations and use different lifetimes.

Measured back-to-back with release builds on CPython 3.11.18 (macOS-27.2-arm64-arm-64bit). Values are medians. Times are in milliseconds and memory is in bytes.

| Collection | Entries | Time before | Time after | Python peak before | Python peak after | Store charge before | Store charge after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Attachment filenames | 1 | 0.180 | 0.101 | 8,085 | 4,752 | 2,323 | 3,088 |
| Attachment filenames | 32 | 6.731 | 1.080 | 25,206 | 14,328 | 11,032 | 15,048 |
| Attachment filenames | 128 | 98.548 | 4.151 | 76,984 | 31,608 | 37,927 | 53,367 |
| Attachment filenames | 256 | 420.400 | 8.261 | 148,144 | 54,904 | 74,299 | 104,971 |
| Named-page items | 1 | 0.116 | 0.029 | 5,028 | 990 | 4,083 | 4,848 |
| Named-page items | 32 | 5.002 | 0.114 | 24,803 | 4,768 | 8,078 | 12,462 |
| Named-page items | 128 | 79.153 | 0.323 | 62,126 | 16,864 | 21,341 | 38,301 |
| Named-page items | 256 | 314.507 | 0.580 | 111,446 | 33,184 | 39,537 | 73,265 |

The increase in store charges reflects retaining an index for each collection. The public regression tests check a single native walk across iteration, repeated lookups and filename reads. They also verify that changing the embedded stream dictionary does not invalidate the attachment index.

To reproduce, build revision `b108aa2d` and this branch in separate checkouts using `uv sync --locked --python 3.11`. Point `SCRIPT` at this directory’s `measure.py` and run the same driver with each checkout’s release extension.

```sh
SCRIPT=/absolute/path/to/evidence/catalog-name-indexes/measure.py
/path/to/baseline/.venv/bin/python "$SCRIPT" > before.json
/path/to/candidate/.venv/bin/python "$SCRIPT" > after.json
```

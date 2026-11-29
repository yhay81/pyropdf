# PNG placement metadata allocation

`measure.py` constructs a valid 8192-wide, 8-bit grayscale PNG with one IDAT chunk, using uncompressed DEFLATE blocks. It tests heights of 128 and 4096, giving IDAT payloads of about 1 MiB and 32 MiB. A pHYs chunk supplies 72 × 96 DPI. Each of five calls starts Python allocation tracing after the complete input exists, stops it before validation, and checks the reader's result. This isolates metadata inspection from input creation, pixel decoding and PDF page insertion.

On CPython 3.11.18 on macOS arm64, the median peak Python allocation across five runs was as follows.

| IDAT bytes | Python reader at 708400b9 | Native reader |
| ---: | ---: | ---: |
| 1,048,795 | 1,049,122 B | 32 B |
| 33,561,099 | 33,561,430 B | 64 B |

Run the same script with an interpreter using each checkout's native extension.

```sh
# Base commit 708400b9
uv run --python 3.11 /path/to/evidence/image-placement-metadata/measure.py python
# Candidate checkout
uv run --python 3.11 evidence/image-placement-metadata/measure.py rust
```

The Python reader returns DPI and orientation. The native reader also returns dimensions. The measurement covers allocations visible to Python’s tracemalloc. The native reader borrows encoded bytes, skips each IDAT by length, and tracks the first directory's orientation and resolution in fixed-size fields.

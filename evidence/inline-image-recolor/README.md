# Inline image recoloring

This benchmark opens a one-page document containing one 256 × 256, eight-bit RGB inline image, then times `Document.recolor("gray")`. One fixture alternates red and green. In the other fixture every pixel has a different RGB value. Both input streams use Flate. Each run reopens the original document, checks that one image was converted and compares every output sample with the Python scalar calculation for the running interpreter.

Run the same script in isolated environments for the base and candidate. The base in this measurement was `fc7a9b5b`. Use the same release build, interpreter, and machine for each. The script prints the platform, Python version, sample hashes, individual caller-thread CPU times in milliseconds, and the median after discarding one warm-up run.

```sh
uv run --python 3.11 /path/to/evidence/inline-image-recolor/measure.py
```

`before.json` and `after.json` contain the results. The low-cardinality case measures the old Python color cache on repeated samples. The high-cardinality case measures a cache miss on each pixel.

Recorded on macOS arm64 with CPython 3.11.18, using five timed repetitions per fixture. The before and after hashes matched for both images.

| Distinct RGB colors | Base median (ms) | Rust median (ms) |
| --- | ---: | ---: |
| 2 | 10.83 | 0.92 |
| 65,536 | 167.94 | 2.91 |

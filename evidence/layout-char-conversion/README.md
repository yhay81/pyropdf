# Public character layout conversion

These measurements use the first pages of three checked-in PDFs, CPython 3.11.18 and native release extensions on an Apple M2 Pro running macOS 27.2. The baseline is commit `b108aa2d`. Each arrow shows baseline and candidate in that order.

| First page | chars | Span characters | Public call (ms) | Native binding (ms) | Python builder (ms) | Python peak (bytes) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `f1040.pdf` | False | 0 | 1.677 → 1.174 | 0.423 → 0.307 | 1.136 → 0.788 | 925,331 → 915,131 |
| `f1040.pdf` | True | 5,319 | 6.987 → 3.738 | 2.075 → 2.839 | 4.596 → 0.816 | 4,684,419 → 3,241,251 |
| `bill-hr815.pdf` | False | 0 | 0.603 → 0.483 | 0.175 → 0.120 | 0.386 → 0.337 | 368,888 → 364,640 |
| `bill-hr815.pdf` | True | 1,967 | 3.645 → 1.591 | 0.840 → 0.809 | 2.397 → 0.748 | 1,718,912 → 1,180,896 |
| `mhlw-doc.pdf` | False | 0 | 0.510 → 0.416 | 0.136 → 0.094 | 0.335 → 0.304 | 265,844 → 263,292 |
| `mhlw-doc.pdf` | True | 965 | 1.891 → 0.777 | 0.434 → 0.456 | 1.425 → 0.300 | 989,600 → 725,864 |

The tax form and bill use the default layout options. The Japanese document uses `styles=True`, `exact_bboxes=True` and `unmapped="glyph_id"`. The native binding phase includes Python object creation in the extension. The Python builder creates the layout hierarchy in both versions. With character records enabled, the candidate creates each public character directly in its span tuple at the binding boundary.

## Method

The script warms the native layout cache, then measures seven public calls per case. It takes the median separately for the outer call, the native binding and the Python layout builder. The outer call also includes Python argument validation and temporary cleanup. Three additional calls measure median peak Python heap using `tracemalloc`. Native allocations are outside that metric.

The driver compares every span character with its column-backed public record and fingerprints HTML, XML, dictionaries and all character columns. All six fingerprints agree across the two releases. The JSON files include the options, counts, fingerprints and measurements.

To repeat, set `MEASURE` to the absolute path of this directory's `measure.py`, then run the commands below in each checkout. The script uses its adjacent checked-in corpus for both versions.

```sh
uv sync --locked --python 3.11
uv run --no-sync python "$MEASURE"
```

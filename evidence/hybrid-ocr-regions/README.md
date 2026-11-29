# Hybrid OCR region collection

The measurement for #1307 calls `doc.pages[0].ocr(mode="hybrid")` on two text-only pages from the real-world corpus. Both return an empty word list and can run without OCR models. The baseline constructs public text and glyph records to decide that no raster region needs recognition. The Rust implementation reads the same interpreted page and can make that decision before collecting text boxes.

## Method

For each file, `measure.py` counts calls to the Python glyph-record constructor during one public OCR call. It times seven more calls with instrumentation disabled and a fresh document for each call. The median measures OCR alone. Opening the PDF and looking up its first page are outside the timer.

Run from each checkout with its own native extension. Set `MEASURE` to the absolute path of this script in the checkout that contains it. Both runs will use that checkout's corpus.

```sh
uv sync --locked --python 3.11
uv run --no-sync python "$MEASURE"
```

## Results

Measured on an Apple M2 Pro running macOS 27.2 with CPython 3.11.18 and release extensions. The baseline is commit `708400b9`. Each row returned zero OCR words before and after.

| First page | Python glyphs before | Python glyphs after | Median before (ms) | Median after (ms) |
| --- | ---: | ---: | ---: | ---: |
| `bill-hr815.pdf` | 1,945 | 0 | 5.39 | 2.56 |
| `usrguide.pdf` | 1,407 | 0 | 8.52 | 5.79 |

These timings cover the text-only fast path on this machine. Pages that require rendering and model inference have different costs.

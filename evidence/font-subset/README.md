# Font subsetting

The measurement for #364: `doc.subset_fonts()` shrinks documents whose
embedded programs hold more glyphs than the pages draw.

## Method

`measure.py` opens each corpus document, saves it in full, subsets its
fonts, and saves it in full again. The subset keeps every glyph ID and
empties the outlines that no page draws, so the saved sizes differ only by
the font programs and their new subset tags. Seconds time
`subset_fonts()` alone.

## Results

Apple M2 Pro, 2026-10-29:

| Document | Saved before | Saved after | Change | Programs subset | Glyphs kept | Seconds |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| bill-hr815.pdf | 360,080 | 360,080 | +0.0% | 0 | - | 0.03 |
| bunka-kokugo-series-019-p4.pdf | 131,036 | 131,036 | +0.0% | 0 | - | 0.00 |
| f1040.pdf | 433,759 | 433,759 | +0.0% | 0 | - | 0.05 |
| mhlw-doc.pdf | 348,922 | 126,024 | -63.9% | 1 | 233/23398 | 0.01 |
| nics-background-checks-2015-11.pdf | 90,461 | 90,461 | +0.0% | 0 | - | 0.00 |
| patent-us223898.pdf | 319,926 | 319,926 | +0.0% | 0 | - | 0.00 |
| pdf20-simple.pdf | 4,912 | 4,912 | +0.0% | 0 | - | 0.00 |
| pdfium-jpx-lzw.pdf | 1,224 | 1,224 | +0.0% | 0 | - | 0.00 |
| pdfium-links-highlights-annots.pdf | 2,099 | 2,099 | +0.0% | 0 | - | 0.00 |
| pdfium-ocg-invisible.pdf | 1,114 | 1,114 | +0.0% | 0 | - | 0.00 |
| pdfium-smask-blend.pdf | 1,448 | 1,448 | +0.0% | 0 | - | 0.00 |
| pdfium-type3.pdf | 1,191 | 1,191 | +0.0% | 0 | - | 0.00 |
| senate-expenditures.pdf | 53,486 | 36,868 | -31.1% | 3 | 24/42, 5/13, 43/77 | 0.00 |
| usrguide.pdf | 594,758 | 594,758 | +0.0% | 0 | - | 0.03 |
| wdl6812-manuscript.pdf | 377,721 | 377,721 | +0.0% | 0 | - | 0.00 |

mhlw-doc.pdf embeds the whole YuMincho program (23,398 glyphs) and keeps 233
of them with .notdef; senate-expenditures.pdf's programs carry subset tags but still
hold glyphs that no page draws. Every other program in the corpus is a
Type 1 program, already holds only the glyphs drawn (bill-hr815.pdf's
Type1C programs, where the rewritten CFF would grow by its 5-byte offsets,
so it stays as it is), or is reached from form default resources.

## Running

```bash
uv run python evidence/font-subset/measure.py
```

## Candidate discovery

For #1308, `candidates.py` compares the public operation on an unchanged form
and on a document whose shared YuMincho program shrinks. It times five calls
on freshly opened documents, with opening outside the timer. A separate
profile counts calls to the Python PDF object layer's `__getitem__` methods.
The script reopens each full save and checks extracted text and every 36 dpi
render sample against the input. With `--compare` it also checks the complete
public report, saved byte count and SHA-256, and rendered SHA-256 across builds.

Use separate checkouts and release installations of the two revisions.
From the candidate checkout, after running `uv sync --locked --python 3.11`
in each checkout, run the same driver with each environment:

```sh
../baseline/.venv/bin/python evidence/font-subset/candidates.py > /tmp/font-subset-before.json
.venv/bin/python evidence/font-subset/candidates.py --compare /tmp/font-subset-before.json
```

Apple M2 Pro, macOS 27.2, CPython 3.11.18, release builds, baseline
`708400b9`. The two drivers ran consecutively. Times are wall-clock
medians on a shared machine.

| Document | Before (ms) | After (ms) | Python object reads before | After | Full save, both builds | Programs changed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| f1040.pdf | 71.275 | 12.387 | 33,193 | 2 | 433,759 bytes | 0 |
| mhlw-doc.pdf | 13.495 | 10.003 | 1,955 | 15 | 126,024 bytes | 1 |

Both builds reported object 152, `BCDEEE+YuMincho-Regular`, with 233 of
23,398 glyphs and a 733,908 to 322,968 byte program. Both documents have two
pages. Saved output and concatenated rendered samples had the same SHA-256
in both builds:

| Document | Full save SHA-256 | Render SHA-256 |
| --- | --- | --- |
| f1040.pdf | `edc23f1c9859988965b2285c70779c6e6da3357d6d9f5b57476f035979e4300b` | `f3096c48d9913731dcb00053d475fe74268ea6c87c0e9c2c990b6db3367060cd` |
| mhlw-doc.pdf | `bd1e0913db2303c8e31e62ab67d004669ef7d123e00ffb4949d023d503f65fc3` | `b46285d9a6156aa1f3cdbfe8df7874d01e65dc819b2c1d89414b045dad11be64` |

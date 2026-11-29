# Page-label index

The driver reads labels through the public `Document.page_labels`,
`Page.label` and `Pages.labeled` APIs. It compares baseline `b108aa2d`
and the candidate on two fixed inputs.

- A generated 128-page PDF has one decimal range and a distinct prefix per
  page, split into four `/Kids` leaves. Expected labels are `test0-1` to
  `test127-1`.
- The repository's `bill-hr815.pdf` has 110 pages and a single range.
  Every page label is checked against the committed PyMuPDF corpus oracle.

Use release builds of both revisions with the same CPython version and the
repository's test dependencies. From the candidate checkout, run the same
script with each installation.

```sh
../baseline/.venv/bin/python evidence/page-label-index/measure.py before
.venv/bin/python evidence/page-label-index/measure.py after
```

The driver reports both module paths, verifies the expected native symbol
and hashes the PDF bytes and the sequence of labels. On a fresh document it
counts Python object-model `__getitem__` calls during the first full page
enumeration. The candidate also reports the memo's native tree walks after
enumeration, fetching all ranges and finding the last page by label.

Durations are per-call medians of seven untraced batches. Each first-read
batch times eleven individual reads, opening a fresh document outside each
timed interval. Each warm batch makes three calls on the same document.
Allocation figures are median peaks in bytes from seven separately traced
single calls and cover Python allocations only. Reverse lookup
searches for the last page's label and checks all matching positions.

## Results

Apple M2 Pro, macOS 27.2, CPython 3.11.18. Both release builds used the same
interpreter. The same driver ran on the baseline immediately before the
candidate.

| PDF | Operation | Before, ms | After, ms | Before, peak Python bytes | After, peak Python bytes |
| --- | --- | ---: | ---: | ---: | ---: |
| 128 ranges | First range read | 1.0699 | 0.2297 | 22,583 | 17,674 |
| 128 ranges | Enumerate every page label | 124.7660 | 0.2259 | 32,583 | 10,109 |
| 128 ranges | Read all ranges again | 0.9593 | 0.0882 | 22,583 | 17,674 |
| 128 ranges | Find the last label | 1.0897 | 0.0270 | 22,703 | 9,214 |
| bill-hr815 | First range read | 0.0213 | 0.0066 | 1,997 | 320 |
| bill-hr815 | Enumerate every page label | 1.6420 | 0.1874 | 11,045 | 9,020 |
| bill-hr815 | Read all ranges again | 0.0135 | 0.0015 | 1,997 | 320 |
| bill-hr815 | Find the last label | 0.0360 | 0.0143 | 2,117 | 988 |

The first full enumeration made 83,968 Python dictionary or array reads on the
128-range PDF and 990 on the corpus control before the change. Both inputs
made zero such calls and one native label-tree walk after the change. The
input and label digests matched between builds for both fixtures.

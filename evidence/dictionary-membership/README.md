# Dictionary key membership

`measure.py` uses the public `key in dictionary` operation on a reopened PDF
with one indirect dictionary containing 128, 1,024 or 4,096 integer entries.
It queries the first key, last key and an absent key. Each case is warmed
before timing and repeats seven batches of 100 queries with allocation
tracing disabled. Seven separate single-query trials measure the median
peak traced Python bytes. Those trials start tracing after the document and
the query string have been created. The peak excludes Rust allocations.

The same driver also exports the 199 fields of the repository's `f1040.pdf`
to XFDF through the public form API and records the output digest. It times
seven batches of ten exports and reports milliseconds per export.

## Reproduction

Use separately installed release builds of baseline `95157b29` and the
candidate with the same CPython version. From the candidate checkout:

```sh
../baseline/.venv/bin/python evidence/dictionary-membership/measure.py --implementation before
.venv/bin/python evidence/dictionary-membership/measure.py --implementation after
```

Each run prints the loaded Python package and extension paths and checks
whether the extension provides the native membership function.

## Results

Apple M2 Pro, macOS 27.2, CPython 3.11.18, release builds on the same machine.
The baseline driver ran immediately before the candidate. Both reported their
expected Python package and native extension paths.

| Keys | Query | Before, ms per 100 | After, ms per 100 | Before, peak bytes per query | After, peak bytes per query |
| ---: | --- | ---: | ---: | ---: | ---: |
| 128 | first | 0.2255 | 0.0575 | 6,111 | 143 |
| 128 | last | 0.2994 | 0.1259 | 6,111 | 143 |
| 128 | absent | 0.2906 | 0.0647 | 6,112 | 144 |
| 1,024 | first | 1.3852 | 0.0588 | 48,223 | 143 |
| 1,024 | last | 1.9100 | 0.4165 | 48,223 | 143 |
| 1,024 | absent | 1.8325 | 0.1045 | 48,224 | 144 |
| 4,096 | first | 5.2288 | 0.0583 | 192,607 | 143 |
| 4,096 | last | 7.2843 | 0.9808 | 192,607 | 143 |
| 4,096 | absent | 6.9487 | 0.3547 | 192,608 | 144 |

The store keeps keys in entry order and the last-key lookup still scans the
dictionary. Python now receives only the boolean. On the 199-field form, the
median export took 1.9643 ms before and 1.9460 ms after. Both produced the
same 10,559 UTF-8 bytes, SHA-256
`51913ef23d1a223f7eec9dea7af11b898fe4c2de6e4826735abc80341ab51b3b`.

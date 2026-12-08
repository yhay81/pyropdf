# What correctly rounded reals cost hayro-syntax

Evidence for #45. [src/main.rs](src/main.rs) times `Number::from_bytes` and
a content stream of the same numbers (`ns/op'd`: per operand, through
`UntypedIter`), and counts the reals that don't read back as the `f64` they
were written from. [results.txt](results.txt) records output from the original draft measurement
(`a553afcb` vs `a9560d8e` on `correct-real-rounding`) and the `hayro 0.10.0`
adoption rerun (`394e4a0d` on `hayro-syntax 0.9.0` vs `4bff1911` on
`hayro-syntax 0.10.0` with `LaurenzV/hayro#1652` released):

```bash
evidence/real-rounding/run.sh <hayro main checkout> <patched hayro checkout>
```

The crate is outside pyropdf's workspace; `run.sh` points its hayro-syntax
dependency at each checkout. Each figure is the median of 15 runs over
1,000,000 numbers.

## Findings

- Integers and the short decimals that PDF writers emit (`{:.3}`) keep the
  fast path and cost the same, within noise (`8.44 -> 8.54` ns/num and
  `7.31 -> 7.33` ns/num on `0.9.0 -> 0.10.0`).
- With `LaurenzV/hayro#1652` shipped in `hayro-syntax 0.10.0`, every shortest
  decimal reads back with identical bits: 0.00% misread, down from 10.33% of
  uniform values in ±1e6 and 44.09% of random finite bit patterns.
- Shortest decimals of 16–17+ digits take the exact parser (`15.46 -> 32.80`
  ns/num for uniform values in ±1e6, `408.85 -> 488.95` ns/num for random bit
  patterns).

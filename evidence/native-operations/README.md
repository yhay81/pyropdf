# Native content-operation snapshots

`measure.py` calls the public `Operations.parse()` interface on two prepared inputs. The drawing contains 6,000 operations (2,000 RGB fills and rectangles) and a trailing comment. The second stream contains a single 2048 × 2048, 8-bit grayscale inline image. The driver checks every result, including exact output bytes for both round trips.

Each workload runs once to warm up, five times with a wall clock and three separate times with Python allocation tracing. Input construction and result comparison are outside the measurement. Each time includes parsing and the requested access or serialization. The peak columns cover allocations visible to Python's tracemalloc. The engine also retains native parsed spans and operands.

Measured on CPython 3.11.18 on macOS arm64. Each column shows the median of its own runs.

| Workload | Before (ms) | After (ms) | Before peak (B) | After peak (B) |
| --- | ---: | ---: | ---: | ---: |
| Drawing, count | 15.566 | 1.098 | 3,323,916 | 528 |
| Drawing, first operator | 18.882 | 1.149 | 3,323,916 | 2,044 |
| Drawing, visit all operators | 16.421 | 14.747 | 3,324,068 | 2,106,766 |
| Drawing, round trip | 16.651 | 1.262 | 3,323,916 | 56,572 |
| Inline image, count | 0.643 | 0.146 | 8,390,737 | 440 |
| Inline image, first operator | 0.560 | 0.232 | 8,390,737 | 4,196,578 |
| Inline image, round trip | 0.881 | 0.386 | 12,584,923 | 4,194,817 |

Counting and selecting vector rows avoid building unrelated Python objects. Accessing the inline image itself materializes its four-MiB public payload once. Full iteration constructs and caches the public rows so later access and slices reuse the same values.

Run the same script with a CPython 3.11 release extension in each checkout. Set `SCRIPT` to the absolute path of this directory's `measure.py`.

```sh
# Baseline checkout at 95157b29
uv run --python 3.11 "$SCRIPT" > before.json
# Candidate checkout
uv run --python 3.11 "$SCRIPT" > after.json
```

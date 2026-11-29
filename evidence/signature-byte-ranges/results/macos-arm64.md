# Signature byte ranges on macOS arm64

Measured on 2026-11-29 on an Apple M2 Pro running macOS 27.2, CPython 3.11.18, pyHanko 0.38.2 and cryptography 50.0.2. Both checkouts used the locked dependencies and a release build of the native extension. The baseline (`fc7a9b5b`) ran immediately before the #1305 implementation on the same host. Each value is the median of five public calls after one warm-up workflow per input size. Times were collected separately with tracing disabled.

| Payload | Input bytes | Public operation | Before peak (MiB) | After peak (MiB) | Before (ms) | After (ms) |
| ---: | ---: | --- | ---: | ---: | ---: | ---: |
| 4 MiB | 4,199,302 | sign | 4.074 | 4.074 | 9.23 | 4.00 |
| 4 MiB | 4,199,302 | timestamp | 16.248 | 4.110 | 43.63 | 40.99 |
| 4 MiB | 4,199,302 | list both | 4.075 | 0.005 | 0.60 | 0.48 |
| 4 MiB | 4,199,302 | verify approval | 12.081 | 0.022 | 3.28 | 3.15 |
| 4 MiB | 4,199,302 | verify timestamp | 12.146 | 0.023 | 2.94 | 2.83 |
| 32 MiB | 33,559,432 | sign | 32.074 | 32.074 | 66.80 | 26.41 |
| 32 MiB | 33,559,432 | timestamp | 128.248 | 32.110 | 68.95 | 64.38 |
| 32 MiB | 33,559,432 | list both | 32.075 | 0.005 | 1.22 | 0.52 |
| 32 MiB | 33,559,432 | verify approval | 96.081 | 0.022 | 16.91 | 16.68 |
| 32 MiB | 33,559,432 | verify timestamp | 96.146 | 0.023 | 16.54 | 16.22 |

For the 32 MiB payload, timestamp creation saved 96.138 MiB of peak traced Python allocation and held the 32 MiB signed output. Listing and both verification calls stayed below 0.025 MiB at both sizes. Ordinary signing already returned a single output-sized Python buffer and its traced peak remained the same.

For the 32 MiB payload, signing took 26.41 ms after the change and 66.80 ms before it. Verification times were similar at this size. Timestamp creation includes a fresh, locally signed token on every call. The elapsed times describe these workloads on this machine.

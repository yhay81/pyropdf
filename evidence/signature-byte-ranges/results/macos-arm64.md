# Signature byte ranges on macOS arm64

Measured on 2026-11-29 on an Apple M2 Pro running macOS 27.2, CPython 3.11.18, pyHanko 0.38.2 and cryptography 50.0.2. Both checkouts used the locked dependencies and a release build of the native extension. The baseline (`fc7a9b5b`) ran immediately before the #1305 implementation on the same host. Each value is the median of five public calls after one warm-up workflow per input size. Times were collected separately with tracing disabled.

| Payload | Input bytes | Public operation | Before peak (MiB) | After peak (MiB) | Before (ms) | After (ms) |
| ---: | ---: | --- | ---: | ---: | ---: | ---: |
| 4 MiB | 4,199,302 | sign | 4.074 | 4.074 | 9.60 | 7.42 |
| 4 MiB | 4,199,302 | timestamp | 16.248 | 4.110 | 53.47 | 57.13 |
| 4 MiB | 4,199,302 | list both | 4.075 | 0.005 | 0.62 | 0.52 |
| 4 MiB | 4,199,302 | verify approval | 12.081 | 0.022 | 3.71 | 3.30 |
| 4 MiB | 4,199,302 | verify timestamp | 12.146 | 0.023 | 3.22 | 3.03 |
| 32 MiB | 33,559,432 | sign | 32.074 | 32.074 | 77.52 | 37.16 |
| 32 MiB | 33,559,432 | timestamp | 128.248 | 32.110 | 94.30 | 79.98 |
| 32 MiB | 33,559,432 | list both | 32.075 | 0.005 | 1.37 | 0.53 |
| 32 MiB | 33,559,432 | verify approval | 96.081 | 0.022 | 18.71 | 17.81 |
| 32 MiB | 33,559,432 | verify timestamp | 96.146 | 0.023 | 24.84 | 18.84 |

For the 32 MiB payload, timestamp creation saved 96.138 MiB of peak traced Python allocation and held the 32 MiB signed output. Listing and both verification calls stayed below 0.025 MiB at both sizes. Ordinary signing already returned a single output-sized Python buffer and its traced peak remained the same.

With the 32 MiB payload, all five public operations took less elapsed time in this run. With the 4 MiB payload, timestamp creation took 57.13 ms after the change and 53.47 ms before it. Timestamp creation includes a fresh, locally signed token on every call. The elapsed times describe these workloads on this machine.

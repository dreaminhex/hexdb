# Integrations performance gate: HexDB 3.1.7 vs 3.1.7+24a0468

Machine: 12th Gen Intel(R) Core(TM) i9-12900H (20 threads), windows x86_64. 3 rounds, rotating the order of the four variants; 1343 s in all.

- A (baseline): HexDB 3.1.7 (`C:\Users\usual\AppData\Local\Temp\hexdb-v317\hexdb-v3.1.7-x86_64-pc-windows-msvc\hexdb_api.exe`)
- B (disabled, idle, active): HexDB 3.1.7+24a0468 (`D:\Software Projects\hexdb\target\bench\hexdb_api-3.2-candidate.exe`)

Run with `cargo run --release -p hexdb_bench -- integrations <A> <B> 3 --limit 20`. Each variant writes 2000 documents one at a time, then 4000 from 8 clients, to a fresh single-hex server. `idle` has a Slack connection and an enabled rule on both tessellations that matches nothing; `active` has a rule that matches every write and a simulated Slack accepting 20 messages a second, answering the rest 429 with Retry-After: 1.

## Write latency (ms, all rounds pooled)

| Variant | Insert one document p50 / p95 / p99 | p95 per round, median (range) | p95 vs baseline | Insert, 8 clients p50 / p95 / p99 | p95 per round, median (range) | p95 vs baseline |
| --- | --- | --- | --- | --- | --- | --- |
| baseline | 2.73 / 3.29 / 4.24 | 3.26 (3.00-3.36) | - | 4.44 / 5.08 / 6.83 | 5.06 (4.80-5.15) | - |
| disabled | 2.49 / 3.16 / 4.62 | 3.16 (3.11-3.27) | -4.0% | 4.35 / 5.23 / 7.36 | 5.04 (4.83-5.52) | +3.0% |
| idle | 2.63 / 3.26 / 4.07 | 3.16 (3.13-3.29) | -0.9% | 4.43 / 5.04 / 6.84 | 5.06 (4.89-5.07) | -0.7% |
| active | 4.28 / 4.87 / 6.02 | 4.71 (4.58-4.97) | +48.0% | 4.44 / 6.69 / 7.69 | 6.30 (5.57-6.98) | +31.9% |

## Throughput and memory (median of rounds, with the range)

| Variant | Writes/s | RSS after writes (MB) | Peak RSS (MB) |
| --- | --- | --- | --- |
| baseline | 743 (679-815) | 88.5 (88.5-89.4) | 224.1 (223.6-225.0) |
| disabled | 798 (769-799) | 89.9 (89.4-90.2) | 223.8 (223.6-224.6) |
| idle | 808 (705-816) | 90.6 (90.3-90.6) | 226.0 (223.8-226.1) |
| active | 534 (500-552) | 135.0 (134.5-136.0) | 227.7 (226.4-231.1) |

## Active, throttled destination

| Measure | Median (range) |
| --- | --- |
| Backlog when the writes finished (captured, not yet sent) | 5870 (5865-5873) |
| Drain time after the writes (s) | 402.2 (399.3-421.4) |
| 429 answers from the simulated Slack | 299 (298-299) |

Every round posted exactly one message per write, with no dead letters and no outcome unknown.

## Gate

- disabled, Insert one document: p95 -4.0% vs baseline: met (under 5%)
- disabled, Insert, 8 clients: p95 +3.0% vs baseline: met (under 5%)
- idle, Insert one document: p95 -0.9% vs baseline: met (under 5%)
- idle, Insert, 8 clients: p95 -0.7% vs baseline: met (under 5%)

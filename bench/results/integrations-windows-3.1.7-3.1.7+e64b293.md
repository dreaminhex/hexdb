# Integrations performance gate: HexDB 3.1.7 vs 3.1.7+e64b293

Machine: 12th Gen Intel(R) Core(TM) i9-12900H (20 threads), windows x86_64. 3 rounds, rotating the order of the four variants; 1906 s in all.

- A (baseline): HexDB 3.1.7 (`C:\Users\usual\AppData\Local\Temp\hexdb-v317\hexdb-v3.1.7-x86_64-pc-windows-msvc\hexdb_api.exe`)
- B (disabled, idle, active): HexDB 3.1.7+e64b293 (`D:\Software Projects\hexdb\target\bench\hexdb_api-3.2-candidate.exe`)

Run with `cargo run --release -p hexdb_bench -- integrations <A> <B> 3 --limit 20`. Each variant writes 2000 documents one at a time, then 4000 from 8 clients, to a fresh single-hex server. `idle` has a Slack connection and an enabled rule on both tessellations that matches nothing; `active` has a rule that matches every write and a simulated Slack accepting 20 messages a second, answering the rest 429 with Retry-After: 1.

## Write latency (ms, all rounds pooled)

| Variant | Insert one document p50 / p95 / p99 | p95 per round, median (range) | p95 vs baseline | Insert, 8 clients p50 / p95 / p99 | p95 per round, median (range) | p95 vs baseline |
| --- | --- | --- | --- | --- | --- | --- |
| baseline | 2.51 / 3.23 / 4.03 | 3.05 (3.03-3.54) | - | 4.35 / 5.11 / 7.26 | 5.18 (4.83-5.31) | - |
| disabled | 2.66 / 3.33 / 4.14 | 3.27 (3.08-3.64) | +3.0% | 4.48 / 5.21 / 6.74 | 5.18 (5.00-5.26) | +1.8% |
| idle | 4.36 / 4.90 / 6.33 | 4.91 (4.83-4.95) | +51.9% | 4.51 / 5.24 / 6.94 | 5.30 (4.87-5.68) | +2.6% |
| active | 4.38 / 4.94 / 6.18 | 5.03 (4.68-5.03) | +53.0% | 4.43 / 6.55 / 7.74 | 6.36 (6.07-6.68) | +28.1% |

## Throughput and memory (median of rounds, with the range)

| Variant | Writes/s | RSS after writes (MB) | Peak RSS (MB) |
| --- | --- | --- | --- |
| baseline | 787 (773-814) | 90.2 (89.5-103.2) | 225.1 (224.9-237.6) |
| disabled | 719 (695-815) | 90.5 (90.3-103.0) | 224.4 (223.7-237.9) |
| idle | 508 (482-543) | 103.2 (102.1-103.5) | 226.1 (224.4-226.2) |
| active | 512 (502-538) | 138.0 (136.0-139.6) | 230.6 (227.4-231.8) |

## Active, throttled destination

| Measure | Median (range) |
| --- | --- |
| Backlog when the writes finished (captured, not yet sent) | 5782 (5778-5784) |
| Drain time after the writes (s) | 600.3 (541.8-630.0) |
| 429 answers from the simulated Slack | 580 (574-632) |

Every round posted exactly one message per write, with no dead letters and no outcome unknown.

## Gate

- disabled, Insert one document: p95 +3.0% vs baseline: met (under 5%)
- disabled, Insert, 8 clients: p95 +1.8% vs baseline: met (under 5%)
- idle, Insert one document: p95 +51.9% vs baseline: MISSED (5% or more)
- idle, Insert, 8 clients: p95 +2.6% vs baseline: met (under 5%)

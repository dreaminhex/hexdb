# HexDB 2.6.0 vs 3.3.0

Machine: 12th Gen Intel(R) Core(TM) i9-12900H (20 threads), windows x86_64. 3 rounds (single, lattice, queues), alternating which version runs first; 613 s in all.

- A: HexDB 2.6.0 (`hexdb_api-2.6.0.exe`)
- B: HexDB 3.3.0 (`hexdb_api-3.3.0.exe`)

Run with `cargo run --release -p hexdb_bench -- compare <A> <B> 3`. Both versions ran on this machine in one go; numbers from other machines aren't comparable. The lattice scenario runs three hexes on this one machine: it shows what synchronous acknowledgements and relayed downloads cost, not what three zones' network latency adds.

## Errors

| Operation | A | B |
| --- | --- | --- |
| Lattice: downloads (status or bytes wrong) | 0 | 0 |
| Lattice: writes | 0 | 0 |
| Lattice: writes during downloads | 0 | 0 |
| Queues | 0 | 0 |
| Queues: stale receipts | 0 | 0 |

No request failed: every operation counted returned its expected status (and every download its exact bytes).

## Latency (all rounds pooled; ms)

| Operation | A p50 / p95 / p99 | B p50 / p95 / p99 | p50 change | p99 change |
| --- | --- | --- | --- | --- |
| File download, first byte: from the Overseer | 10.58 / 20.51 / 27.06 | 11.96 / 17.34 / 18.62 | +13.0% | -31.2% |
| File download, first byte: through a sliced replica | 12.25 / 21.10 / 31.48 | 11.90 / 17.90 / 19.31 | -2.8% | -38.7% |
| Indexed query (customer = ?), 50 results | 0.53 / 0.84 / 1.11 | 0.52 / 0.72 / 0.95 | -1.9% | -14.9% |
| Insert one document | 2.53 / 3.66 / 4.40 | 2.55 / 3.52 / 4.34 | +0.6% | -1.5% |
| Insert, 8 clients | 4.38 / 5.30 / 7.69 | 4.44 / 5.39 / 8.04 | +1.2% | +4.6% |
| Lattice (min_acks = 2): insert, 8 clients | 11.36 / 14.15 / 16.41 | 11.38 / 14.82 / 16.88 | +0.1% | +2.8% |
| Lattice: insert while files download | 11.27 / 14.58 / 16.64 | 11.44 / 14.88 / 15.85 | +1.5% | -4.8% |
| Queue ack, counts polled 20/s | 87.68 / 94.26 / 98.56 | 10.03 / 11.83 / 13.39 | -88.6% | -86.4% |
| Queue ack, no one watching | 87.00 / 93.49 / 98.96 | 9.99 / 11.52 / 13.21 | -88.5% | -86.7% |
| Queue receive (up to 10), counts polled 20/s | 87.55 / 94.36 / 98.17 | 10.08 / 12.08 / 14.98 | -88.5% | -84.7% |
| Queue receive (up to 10), no one watching | 87.04 / 93.58 / 97.19 | 10.07 / 11.71 / 14.74 | -88.4% | -84.8% |
| Read by ID | 0.18 / 0.34 / 0.58 | 0.19 / 0.34 / 0.50 | +6.6% | -13.7% |
| Read by ID, 8 clients | 0.70 / 1.12 / 1.35 | 0.71 / 0.96 / 1.22 | +2.0% | -9.6% |
| SQL GROUP BY with SUM and AVG | 300.91 / 336.69 / 337.01 | 295.16 / 323.44 / 331.11 | -1.9% | -1.8% |
| SQL SELECT COUNT(*) | 0.30 / 1.15 / 13.15 | 0.39 / 0.95 / 0.97 | +29.0% | -92.6% |
| Sorted page with a range on the sort field | 9.31 / 11.78 / 13.85 | 9.39 / 12.53 / 16.58 | +0.8% | +19.7% |

## Throughput (median of rounds, with the range)

| Operation | A | B | Change |
| --- | --- | --- | --- |
| Bulk insert (1,000 per request), docs/s | 25551 (23758 to 25706) | 23981 (23575 to 24180) | -6.1% |
| File downloads, MB/s: from the Overseer (2 clients) | 472 (445 to 475) | 470 (465 to 477) | -0.4% |
| File downloads, MB/s: through a sliced replica (2 clients) | 454 (446 to 470) | 468 (464 to 479) | +3.1% |
| Inserts, 8 clients, writes/s | 1754 (1745 to 1779) | 1505 (1465 to 1755) | -14.2% |
| Lattice (min_acks = 2): writes/s, 8 clients | 684 (677 to 689) | 670 (667 to 676) | -2.1% |
| Lattice: writes/s while files download | 685 (659 to 697) | 672 (671 to 678) | -1.8% |
| Queue messages acknowledged/s, counts polled 20/s | 228 (226 to 229) | 1910 (1908 to 1922) | +738.3% |
| Queue messages acknowledged/s, no one watching | 229 (229 to 229) | 1970 (1898 to 1983) | +761.6% |
| Reads by ID, 8 clients, reads/s | 11147 (9597 to 11376) | 10946 (10693 to 11017) | -1.8% |

## Server memory (median of rounds)

| Measurement | A | B | Change |
| --- | --- | --- | --- |
| Resident set after the workload | 673 MB | 684 MB | +1.6% |
| Peak resident set | 684 MB | 695 MB | +1.6% |
| Replica's peak resident set while relaying downloads | 127 MB | 136 MB | +6.7% |

A change within the throughput ranges above is noise, not a difference between the versions.

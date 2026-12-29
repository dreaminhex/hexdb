# HexDB 3.2.6 vs 3.3.0

Machine: 12th Gen Intel(R) Core(TM) i9-12900H (20 threads), windows x86_64. 4 rounds (single, lattice, queues), alternating which version runs first; 343 s in all.

- A: HexDB 3.2.6 (`hexdb_api-3.2.6.exe`)
- B: HexDB 3.3.0 (`hexdb_api-3.3.0.exe`)

Run with `cargo run --release -p hexdb_bench -- compare <A> <B> 4`. Both versions ran on this machine in one go; numbers from other machines aren't comparable. The lattice scenario runs three hexes on this one machine: it shows what synchronous acknowledgements and relayed downloads cost, not what three zones' network latency adds.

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
| File download, first byte: from the Overseer | 11.23 / 17.74 / 19.17 | 10.62 / 15.86 / 17.05 | -5.5% | -11.0% |
| File download, first byte: through a sliced replica | 10.93 / 18.62 / 19.54 | 10.61 / 18.42 / 20.35 | -2.9% | +4.1% |
| Indexed query (customer = ?), 50 results | 0.52 / 0.74 / 0.99 | 0.53 / 0.78 / 1.04 | +1.8% | +4.4% |
| Insert one document | 2.54 / 3.60 / 4.46 | 2.56 / 3.56 / 4.35 | +0.5% | -2.5% |
| Insert, 8 clients | 4.41 / 5.32 / 7.17 | 4.37 / 5.34 / 7.31 | -0.9% | +1.9% |
| Lattice (min_acks = 2): insert, 8 clients | 11.42 / 14.82 / 18.34 | 11.30 / 14.59 / 18.33 | -1.0% | -0.0% |
| Lattice: insert while files download | 11.38 / 14.85 / 16.42 | 11.38 / 14.81 / 16.02 | +0.0% | -2.4% |
| Queue ack, counts polled 20/s | 9.93 / 11.89 / 13.44 | 10.01 / 11.99 / 14.22 | +0.8% | +5.8% |
| Queue ack, no one watching | 10.05 / 11.82 / 13.48 | 10.06 / 11.64 / 13.98 | +0.1% | +3.7% |
| Queue receive (up to 10), counts polled 20/s | 10.03 / 12.09 / 13.92 | 10.11 / 12.01 / 14.22 | +0.9% | +2.2% |
| Queue receive (up to 10), no one watching | 10.17 / 12.06 / 14.64 | 10.15 / 11.73 / 14.17 | -0.2% | -3.2% |
| Read by ID | 0.19 / 0.32 / 0.43 | 0.19 / 0.33 / 0.49 | -0.1% | +12.9% |
| Read by ID, 8 clients | 0.72 / 1.00 / 1.26 | 0.72 / 0.95 / 1.17 | -0.7% | -6.6% |
| SQL GROUP BY with SUM and AVG | 316.80 / 352.63 / 370.76 | 294.96 / 321.68 / 338.76 | -6.9% | -8.6% |
| SQL SELECT COUNT(*) | 0.34 / 0.66 / 0.93 | 0.34 / 0.74 / 1.06 | +0.9% | +14.0% |
| Sorted page with a range on the sort field | 9.01 / 12.60 / 14.88 | 9.85 / 14.45 / 16.38 | +9.2% | +10.1% |

## Throughput (median of rounds, with the range)

| Operation | A | B | Change |
| --- | --- | --- | --- |
| Bulk insert (1,000 per request), docs/s | 24304 (22879 to 24852) | 23629 (22929 to 23690) | -2.8% |
| File downloads, MB/s: from the Overseer (2 clients) | 470 (454 to 478) | 480 (476 to 484) | +2.1% |
| File downloads, MB/s: through a sliced replica (2 clients) | 469 (443 to 473) | 457 (441 to 484) | -2.5% |
| Inserts, 8 clients, writes/s | 1759 (1734 to 1780) | 1784 (1655 to 1797) | +1.4% |
| Lattice (min_acks = 2): writes/s, 8 clients | 671 (666 to 681) | 672 (658 to 684) | +0.1% |
| Lattice: writes/s while files download | 672 (659 to 673) | 672 (672 to 686) | +0.1% |
| Queue messages acknowledged/s, counts polled 20/s | 1939 (1894 to 1957) | 1924 (1865 to 1939) | -0.8% |
| Queue messages acknowledged/s, no one watching | 1942 (1876 to 1943) | 1951 (1864 to 1972) | +0.4% |
| Reads by ID, 8 clients, reads/s | 10646 (10425 to 10830) | 10829 (10718 to 10943) | +1.7% |

## Server memory (median of rounds)

| Measurement | A | B | Change |
| --- | --- | --- | --- |
| Resident set after the workload | 686 MB | 686 MB | -0.0% |
| Peak resident set | 697 MB | 696 MB | -0.1% |
| Replica's peak resident set while relaying downloads | 135 MB | 135 MB | +0.2% |

A change within the throughput ranges above is noise, not a difference between the versions.

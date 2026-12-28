# External MCP runtime verification

## Upgrade and storage workload, December 28, 2026

The baseline was built offline from tag `v3.2.6` at `69d35ed`. The candidate used the 3.3.0 runtime on top of the same main commit. Both were Windows x86-64 debug builds on an Intel Core i9-12900H with 20 logical processors. The local mock transport needs a debug build. These measurements are for regression screening. Use optimized builds and a controlled environment to size a deployment.

The harness wrote an order on 3.2.6, restarted the same data directory with the candidate, read the order and checked that discovery was blocked by default. Each performance round started a fresh single server for each variant. The order rotated. Each server ran 20 warm-up cycles, then 250 measured cycles of insert, get, patch and delete. Reported latency is per HTTP request across that mix. Idle memory is the server working set after warm-up and before timed traffic.

The slow variant first enabled a temporary connection, discovered the Learn search tool and approved its fingerprint. A second client continuously read the fixed Learn example through the same authenticated endpoint used by the website. The loopback server delayed each tool result by 750 ms. The timed workload began only after a read reached the mock.

| Median of five rounds | Requests/s (range) | p95 ms | p99 ms | Idle MiB | Mock tool calls |
| --- | ---: | ---: | ---: | ---: | ---: |
| 3.2.6 | 276.7 (251.8–290.5) | 5.313 | 6.066 | 176.57 | 0 |
| Candidate, disabled | 286.9 (275.4–290.0) | 5.047 | 6.114 | 179.36 | 0 |
| Candidate, slow mock | 283.2 (277.9–291.2) | 5.269 | 6.151 | 189.44 | 5 per round |

All 15,000 measured requests succeeded. Throughput and latency ranges overlapped. The disabled candidate used 2.79 MiB more memory at the median. With the provider session exercised before measurement, the difference from the baseline was 12.87 MiB. That variant includes configuration, discovery, HTTP client initialization and the state of the test workload. The benchmark does not isolate their individual contributions.

The disabled candidate received no requests at its configured mock, including during warm-up. The active mock observed 25 tool calls from the explicit read loop. The only runtime entry points for business reads are the authenticated read route and a Tess request with a selected connection. The storage path contains no MCP transport calls.

To repeat with two locally built debug servers, run `target/debug/hexdb_bench mcp <baseline-binary> <candidate-binary> 5` from the workspace root. The command prints per-round CSV.

## Runtime handoff

The [runtime contract](mcp-runtime-contract.md) covers connection scopes, sign-in, rotation, rollback, provider status and operator checks. The [release notes](../packaging/release-notes/v3.3.0.md) summarize the change. The version stays at the 3.2.6 baseline until release preparation.

- `hexdb_core/src/mcp_client/` holds the upstream policies, transport, sealed grants and execution checks. The engine clears token and sign-in state when leadership changes.
- `hexdb_api/src/` handles connection management, Tess, local-only A2A and signed Oracle coordination. `scripts/openapi.py` generates the REST API description.
- `hexdb_tests/tests/mcp_client.rs`, `mcp_connections.rs`, `agent.rs` and `oracle.rs` exercise the protocol, credentials, scope and combined answers. Native integration and upgrade tests are in `integrations.rs` and `integrations_rehearsal.rs`. The simulated provider is in `hexdb_tests/src/mcp_mock.rs`.
- `bench/src/mcp.rs` exercises the upgrade and the three storage workloads through the real server API.
- Admin UI, website activation, screenshots and browser verification belong to the companion changes. No customer credentials are required for the offline suites.

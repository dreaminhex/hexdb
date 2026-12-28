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

The [runtime contract](mcp-runtime-contract.md) covers connection scopes, sign-in, rotation, rollback, provider status and operator checks. The [release notes](../packaging/release-notes/v3.3.0.md) summarize the change. The pre-release measurements used the 3.2.6 version metadata before the 3.3.0 version bump.

- `hexdb_core/src/mcp_client/` holds the upstream policies, transport, sealed grants and execution checks. The engine clears token and sign-in state when leadership changes.
- `hexdb_api/src/` handles connection management, Tess, local-only A2A and signed Oracle coordination. `scripts/openapi.py` generates the REST API description.
- `hexdb_tests/tests/mcp_client.rs`, `mcp_connections.rs`, `agent.rs` and `oracle.rs` exercise the protocol, credentials, scope and combined answers. Native integration and upgrade tests are in `integrations.rs` and `integrations_rehearsal.rs`. The simulated provider is in `hexdb_tests/src/mcp_mock.rs`.
- `bench/src/mcp.rs` exercises the upgrade and the three storage workloads through the real server API.
- Admin UI, website activation, screenshots and browser verification belong to the companion changes. No customer credentials are required for the offline suites.

## Verification commands and outcomes

The Windows run used the stable workspace toolchain and a local server from `target/debug/hexdb_api.exe` via the existing `HEXDB_SERVER_BIN` test override.

| Command | Result |
| --- | --- |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | Passed |
| `cargo build --locked --workspace --all-targets` | Passed |
| `cargo test --locked --workspace --no-fail-fast` | 792 passed, 0 failed, 6 ignored |
| `cargo test --locked --workspace --no-fail-fast --test agent --test mcp_connections --test mcp_client --test oracle` | 31 passed on the rebuilt server at `41a19f2`. The anonymous smoke test runs separately. |
| `python .github/scripts/check_coverage.py target/mcp-workspace.log` | All 19 required tests reported success |
| `python scripts/openapi.py` | 211 operations, including 15 for external MCP. The generated JSON matched the generator and operation IDs were unique. |

The full suite ignores two release microbenchmarks, the optional external YARA rules test, two long partition soak scenarios and the anonymous Learn smoke test. The Learn test passed in a separate manual run. The two partition soaks passed on the 3.2.6 release commit. They were not repeated on the 3.3.0 branch. Credential-dependent tests of other services can return early when their credentials are absent.

Both Tess cases use a synthetic model. The local query enforces the caller's EU row restriction and hides the card field. The GitHub case uses a simulated token. The Learn case includes instructions in returned text and verifies that the next model turn has no tools. Both run directly and through an Oracle, deny a user who has chat permission without connection access and mark an outage incomplete. The independent Learn smoke check uses the real anonymous service without a model.

## Pre-push review on December 28, 2026

The combined review used runtime `5f1e0c9` and the Admin UI at `b660bde` (based on Claude’s `16c87d5`). Git produced a clean merge tree. Its server sources match the runtime branch and its Admin sources match the isolated UI build. The earlier full workspace counts above predate the callback fix. We repeated the affected suites on the rebuilt binary.

- Clippy passed for all targets with warnings denied. The all-targets build passed with `CARGO_BUILD_JOBS=3` after the first run failed to link two partition test binaries. Both binaries rebuilt. The long soaks remain separate release checks.
- `cargo test --locked --workspace --no-fail-fast --test security --test mcp_connections --test agent --test mcp_client --test oracle` passed 46 tests. The anonymous Learn test is manual. `cargo test --locked -p hexdb_core --lib mcp_client` passed 13 more. Regenerating OpenAPI left the tree clean.
- Both UI builds passed `npm run lint`, `npm test` (four tests) and `npm run build`. At `16c87d5`, the Tess picker omitted delegated GitHub, Atlassian and Custom sign-in. Commit `b660bde` uses each connection’s authentication mode.
- The callback issue recorded in the UI review is fixed in `5f1e0c9`. A real server returned a fresh script nonce on each callback. Ordinary API routes kept their restrictive policy. Chromium delivered the response directly with a same-origin opener and over the same-origin channel after a provider navigation detached the popup. The test checked address cleanup, wrong state, duplicated parameters, missing issuer and denial.
- The Chromium check used the built Admin UI and server callback with simulated connection status, issuer, start and finish responses. All eight OAuth-capable choices completed the popup flow. A PAT and a client-credentials connection showed no personal sign-in button. The separate Rust tests exercised the exchange against a loopback provider. No external account was used.

The separate website at `b59fa7f` passed lint, build and ten MCP tests. A proposed change for the website replaces three provider-specific ID settings with a single server-owned connection map. The isolated copy passed lint, build and eleven MCP tests including invalid mappings. Chromium ran all eight simulated scenarios at 1440 × 1024 and 390 × 844, checking request shape, mode, results, source links, keyboard operation and reset. Those runs made zero provider calls.

Only Microsoft Learn has a live smoke result. Keep GitHub and Atlassian simulated pending manual provisioning and live checks. The other five presets retain contract-test coverage only. The GitHub restriction to `dreaminhex/hexdb` and `get_latest_release` applies to the entire preset in this version.

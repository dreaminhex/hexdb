---
name: implement-spec
description: Implement a HexDB design note, a named stage or step, or a GitHub issue with acceptance criteria. Use for turning a spec into a tested change and preparing it for maintainer review.
---

# Implement a HexDB spec

## Find the requested step

1. Start at the repository root with [CLAUDE.md](../../../CLAUDE.md) and the spec or issue named in the request. For an issue, check its scheduling, dependencies, starting files, and acceptance criteria. For a staged design, read the order of work, dated decisions, and progress against the current code. For example, [partitioning stage 3](../../../design/partitioning-stage-3.md) records the final write-acknowledgment decision below the original alternatives.
2. Identify the observable result of each criterion and the closest existing test. Keep deferred stages outside the patch. If an unresolved decision changes what a client can observe, what survives a crash, or who can read data, bring that specific decision to the maintainer.

## Implement and test

- Trace the affected request from its public entry point to the code that owns the behavior. Reuse that path across affected interfaces. Update the relevant manual section, API description, or staged progress entry when the change makes it stale.
- Cover the criteria where the failure would be visible. Use crate tests for local logic and the `TestServer` harness in `hexdb_tests` for server behavior. For example, a recovery change can start the recovered hex and read back the expected documents. A retry or failover test can check that an acknowledged write appears exactly once.
- Run the nearest suite while iterating. For example, `cargo test --locked -p hexdb_tests --test recovery` runs the recovery integration tests. Set `HEXDB_TEST_KEEP=1` when diagnosing a failure to retain each server's directory and log.

## Verify the patch

For Rust changes, run the stable-toolchain sequence from the repository root. The build compiles the server and CLI along with the other workspace targets.

```sh
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked --workspace --all-targets
cargo test --locked --workspace --no-fail-fast
```

Match additional checks to the changed surface. Use [ci.yml](../../../.github/workflows/ci.yml) for tool versions, services, and commands if the workflow changes.

| Affected area | Verification |
| --- | --- |
| Admin UI | From `hexdb_admin/`, run `npm ci`, `npm run lint`, then `npm run build` with Node 22. For a local binary with the changed UI embedded, build the UI before the server as in the [source build](../../../README.md#2-get-the-code-and-build-it). |
| Drivers, plugins, VS Code | Use the matching steps in `drivers`, `odbc-windows`, or `vscode-extension` in CI. The extension bundles the Node driver and installs dependencies in both directories. |
| Dependencies | Follow the `audit` job for Cargo and the affected npm lockfiles. |
| Point-in-time restore or partition failover | The `pitr` job tests against RustFS. The AWS test needs configured credentials. The [partition soak](../../../.github/workflows/soak.yml) runs on demand. Record which scenarios actually ran. |

## Hand off for review

Summarize the behavior change, match each acceptance criterion to a test or observation, and list checks run with their outcomes. Identify any skipped checks and why. For a performance claim, include the workload, baseline, and measured result. Keep successful build logs out of the summary.

When SonarQube, Copilot, or the maintainer's independent security and performance review returns findings, check them against the diff and the spec. Fix confirmed problems, add regression coverage where appropriate, and rerun affected checks. Leave the merge decision to the maintainer.

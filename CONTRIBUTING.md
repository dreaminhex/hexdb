# Contributing to HexDB

A small reproduction for a failed restore, a clearer example in the manual, or a test that catches a regression is a useful contribution. You do not need a running lattice to fix a typo.

Please follow our [Code of Conduct](CODE_OF_CONDUCT.md).

## Before you post

**Suspect a vulnerability or unintended access to data?** Follow [SECURITY.md](SECURITY.md). Keep details and fixes out of public issues and pull requests.

Search [existing issues](https://github.com/dreaminhex/hexdb/issues) first. If you have a new report, [choose a form](https://github.com/dreaminhex/hexdb/issues/new/choose). Use made-up records and remove tokens, keys, connection strings, customer data, and private hostnames from examples, screenshots, and logs.

For a change to storage formats, replication guarantees, permissions, or public APIs, start a discussion in an issue so maintainers can weigh in on compatibility and recovery before you invest in implementation.

## Make a change

1. Fork the repository, clone your fork, and create a topic branch from the latest upstream `main`.
2. Keep the change focused. For a bug, try to add a test that fails before the fix and passes after it.
3. Run the relevant checks below. Update the [manual](MANUAL.md), examples, or driver docs when behavior changes.
4. Open a pull request against `dreaminhex/hexdb:main`. Link any related issue and describe what you verified, including anything you could not test.

Documentation-only changes can be made in GitHub's editor. Check the rendered Markdown and follow any new links.

## Build and test

The [quick start](README.md#quick-start) covers platform setup. Use stable Rust, a C toolchain, and Node.js 22 or later. From the repository root, build the admin UI before the server and CLI.

```sh
cd hexdb_admin
npm ci
npm run build
cd ..
cargo build --release -p hexdb_api -p hexdb_cli
```

Run focused tests as you work, for example `cargo test --locked -p hexdb_tests --test point_in_time` for recovery. The broader Rust checks in [CI](.github/workflows/ci.yml) are:

```sh
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked --workspace --all-targets
cargo test --locked --workspace --no-fail-fast
```

For admin UI changes, run `npm run lint`, `npm test`, and `npm run build` in `hexdb_admin` after `npm ci`. Check light and dark themes and keyboard navigation. For drivers or integrations, run the affected package's tests and use fixtures or a disposable test environment.

## What reviewers look for

- **Writes and recovery.** State the partition layout and `replication.min_acks`. For failover, record which writes the client saw acknowledged and what survived recovery. Check both individual records and totals.
- **Access control and Tess.** Test an allowed operation and a denied one. Check row filters, masked fields, and what happens when an approved external source is unavailable.
- **Performance.** Compare the same workload on the same hardware. Include versions, settings, request failures, and enough detail to repeat the measurement. See [benchmark reports](bench/results).
- **Compatibility.** Explain what happens to existing data, older clients, and mixed-version deployments. Include upgrade and rollback steps where relevant.

HexDB is distributed under the [Apache License 2.0](LICENSE). Only submit material you have the right to contribute.

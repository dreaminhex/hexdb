# HexDB 3.2.1 | A durable event has to be captured at the write

Source notes for the HexDB Podcast

## Why integration delivery needs more than the change feed

HexDB 3.2 integration delivery must not lose a committed document event merely because an integration worker was interrupted. The existing partitioned change feed is ordered and resumable, and streams and queues provide useful delivery machinery, but it is not enough to make capture itself atomic with the source write.

Issue #89 closes that decision before adapters are implemented. The existing stream source task runs in partition 0, stream messages and source-cursor advancement use separate commits, and a partition-local change feed cannot by itself prove that every source write was captured at its owner.

## The decision

HexDB uses a partition-owned transactional outbox. When a source write commits, its integration capture record commits in the same WAL operation. An aborted write or failed precondition produces no record. The capture is durable before the write succeeds.

An outbox record follows the source slice and includes:

- a stable event identity;
- source partition and history position;
- tessellation and document ID;
- operation;
- a sealed copy of the committed document; and
- the source slice.

The event identity is derived from the partition, history, commit sequence and source operation. Retries and worker handoff reuse that identity rather than inventing a new one.

## Failover and resynchronization

Each partition has an eligible worker on its Overseer. The worker reads outbox records in partition commit order, evaluates the current integration rules and permissions, creates a delivery intent, and advances only after that intent is durable.

A partition Overseer failover or slice move keeps the record with the owning partition and source slice. It does not make a committed event disappear or make a normal continuation start from the current end.

If history expires or is replaced without a safe continuation, the integration cursor enters `needs_resync`. An operator can continue from the end or request a snapshot. A snapshot can recover current documents, but it cannot reconstruct every missed transition or safely replay every provider message.

Restores and clones retain source and outbox state, but hold outbound dispatch until the delivery history is reconciled with provider state.

## What was checked

The split-partition and cursor suites cover:

- committed changes in two partitions;
- no document or change event from a failed cross-partition precondition;
- worker continuation after an Overseer history continuation; and
- an unrecoverable cursor gap entering `needs_resync`.

Existing tests cover the partition feed and plugin cursor behavior. The capture decision and crash boundaries are recorded in `design/integrations-event-trace.md`.

## Commands observed

- `cargo test --locked -p hexdb_tests --test partitions`
- `cargo test --locked -p hexdb_tests --test changes`
- `cargo test --locked -p hexdb_core --lib plugins::feeds`
- `cargo test --locked -p hexdb_core --lib changes`

# HexDB 3.2.3 | Durable integration delivery

Source notes for the HexDB Podcast

## Why delivery state is stored in HexDB

HexDB 3.2.3 adds the durable delivery boundary that provider adapters need.
Provider calls remain asynchronous, but every event/rule/destination intent
is recorded in HexDB before provider I/O.

The integration outbox is partition-owned and lives in the same WAL commit as
the source write. An outbox record is stable across retries and worker changes,
and identifies the event, source tessellation and document, partition, history,
commit sequence and slice.

## Delivery behavior

For each matching rule, HexDB creates one logical intent. The intent stores:

- event and rule identity;
- rule and connection revisions;
- destination reference;
- pending, retry, delivered, paused, unknown-outcome or dead-letter state;
- attempt count and next attempt time;
- last error code and last attempt time.

Retries are bounded. Provider retry timing is honored for retryable outcomes.
After repeated retryable or unknown outcomes, an intent becomes dead-lettered.
An outcome-unknown state is not reported as success and does not silently
resend a timeout that may have reached the provider.

An operator can pause or replay an intent. Replay resets it to pending and
creates a new audited replay path; attempt history remains available.

## Cursor and recovery guarantees

The partition delivery cursor advances only after delivery intents are durable.
Reprocessing the same event/rule/destination converges to one stable intent.
A restored lattice or clone sets a reconciliation hold and does not silently
resume outbound dispatch.

The adapter contract rechecks current permissions before dispatch or replay.
Attempt records and audit events contain outcomes and actor identity, not
provider payloads or credentials.

## Private connectivity

Hosted HexDB lattices on Fly.io continue to advertise machine-private API and
discovery addresses. The hosting control plane creates the lattice's isolated
private network, provisions up to five WireGuard peers, and maintains the
Stripe private-connectivity add-on. Unit coverage checks the private-address
advertisement and private-network configuration.

## Verification

- Core integration delivery, authorization and outbox tests.
- Integration management end-to-end restart/redaction test.
- Private discovery address unit coverage.
- Private-network and Stripe pricing unit coverage in the hosting app.
- Targeted Clippy and build checks on the Rust surfaces.

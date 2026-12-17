# Integration event trace

Date: 2026-12-14

Baseline: the 3.1.5 candidate at commit `dd44d4e20dfb79d610d2aec79ff53a220819a2cc`
(the release tag is not yet applied).

## Issue

An integration needs to know about committed document changes without losing one
between a successful write and provider delivery. This is stricter than a stream
source: the source record must be written as part of the source commit, and it
must survive partition failover and slice moves.

GitHub issue: [#89](https://github.com/dreaminhex/hexdb/issues/89).

## What 3.1.5 already provides

### Partitioned change feed

Each partition has an ordered change feed and sequence number. The lattice
`GET /changes` endpoint merges partition feeds and returns a cursor containing
one history position per partition. A change names its partition. Cross-partition
transactions publish their participant changes together.

The existing integration test in `hexdb_tests/tests/partitions.rs` proves:

- one matching write can be committed in partition 0 and one in partition 1;
- both changes appear in the merged feed;
- one cursor request does not return the same changes twice;
- a cross-partition transaction whose precondition fails in partition 1 changes
  neither document.

### Worker history and resync

Plugin cursors survive in `_plugin_cursors` and are stored with the change
history ID and sequence. When the cursor remains in a continued history, the
worker resumes from the continuation. When it cannot resume safely, it enters
`needs_resync` and waits for an administrator to choose `end` or `snapshot`.
The existing plugin unit tests cover continuation and a gap that is too old.

### Stream and queue limitations

The existing stream source is not a valid integration outbox:

- stream source tasks are reconciled on partition 0 only;
- stream message publication is a separate commit;
- source-cursor advancement is another separate commit;
- stream messages are lattice-wide and partition 0's system records;
- a process crash can occur after a source write committed but before its stream
  message and cursor commit.

The existing queue is useful after capture, but it does not capture the source
write atomically.

## Decision

Use a partition-owned transactional outbox for integration events. The durable
change feed and plugin cursor machinery remain useful for:

- live/catch-up reads;
- worker continuation;
- explicit resynchronization when history is lost;
- diagnostics and operator views.

They are not the commit-to-capture source of truth.

### Capture record

For each committed source write that can match a later integration rule, append
an outbox record to the same atomic commit:

```text
{
  event_id,
  partition,
  history_id,
  commit_seq,
  source_tessellation,
  source_id,
  operation,
  committed_document, // a sealed copy; masked fields stay sealed
  slice,
  created
}
```

The outbox record belongs to the partition that owns the source document or
slice. Its identity and placement follow that owner so a failover or slice move
keeps the record where the source commit is kept.

The source commit and outbox record use one WAL commit and one acknowledgement.
An aborted write and a rolled-back two-phase transaction commit neither. A
failed provider call is outside this boundary and does not change the source
record.

### Event identity

The event ID is computed once and stored in the record. It combines the
source partition, history identity, commit sequence and the source document
operation:

```text
event_id = BLAKE3(partition, history_id, commit_seq, source_tessellation, source_id, operation)
```

The history identity can change across some failovers. During a normal
continuation, it remains the source of the continued history; if a history is
replaced and no continuation exists, the event is a resync case rather than
silently invented as a new event. The event ID therefore identifies a committed
capture while the outbox remains present, and retries never replace it.

For a cross-partition transaction, every participant's outbox record is separate
and stable under its partition identity. It is not expanded into a lattice-wide
capture from a coordinator-only write.

### Worker ownership

Each partition has an eligible outbox worker on its Overseer. The worker:

1. reads pending records in partition commit order;
2. evaluates integration rules using current permissions;
3. creates delivery intents before provider I/O;
4. advances only after the intent is durable;
5. hands leases and retries to the queue/delivery path.

The worker and its cursor move with the partition Overseer's election. The cursor
is partition-local and replicated. A stale or missing cursor does not start at
"now": it is marked for resync and remains outbox-driven.

### Slice moves

An outbox record follows the slice of its source document. A copy that is not
yet flipped remains in the source partition. The flip publishes the owner change
with the record. No worker dispatches a record twice merely because the slice
owner changed. At-least-once delivery can still follow a provider timeout, and
provider-side reconciliation or an idempotency key decides whether that delivery
was applied once.

### Rollback and restore

- A write with a failed precondition, abort or rollback creates no outbox record.
- A restored lattice restores outbox records with the same cut as source data.
- Restored records remain held until operator reconciliation of delivery history,
  as delivery state is not assumed identical to provider state.
- A clone or backup recovery never silently resumes provider dispatch at the
  restored lattice's current end.

## Why this is required

The existing stream/source design has no commit atomicity between the source
write and the integration record. A crash in the gap can lose an event with no
visible recovery. Therefore the existing tagged feed plus streams or queues does
not close the commit-to-capture boundary.

The first 3.2 implementation step will add the smallest outbox around
source writes and partition failover. The adapter work must wait until this
capture boundary is present.

## Regression coverage

The existing partition fixture and feed tests cover the normal committed-change,
rollback and cursor surfaces. Issue #89 will add or retain assertions for:

1. an event-eligible write committed in partition 0;
2. an event-eligible write committed in partition 1;
3. a cross-partition transaction whose precondition fails in one partition,
   producing no document or change event;
4. worker/cursor continuation after a partition Overseer changes;
5. an outbox record following a slice move;
6. an expired or replaced history producing `needs_resync`, not a silent skip;
7. restore/clone holding dispatch until reconciliation.

The nearest existing tests are:

- `hexdb_tests/tests/partitions.rs`
  (`each_partition_leads_itself_and_partition_zero_serves_the_system_tessellations`);
- `hexdb_core/src/plugins/feeds.rs`
  (`review256_plugin_cursor_must_use_available_failover_continuation`);
- `hexdb_core/src/plugins/feeds.rs`
  (`a_plugin_past_the_history_waits_for_a_resync_then_gets_a_snapshot`);
- `hexdb_core/src/changes.rs`
  (`publishes_in_order_even_when_commits_finish_out_of_order`);

## Test command

The captured decision is checked by the existing partition, change-feed and
plugin-cursor suites:

```text
cargo test --locked -p hexdb_tests --test partitions
cargo test --locked -p hexdb_tests --test changes
cargo test --locked -p hexdb_core --lib plugins::feeds
cargo test --locked -p hexdb_core --lib changes
```

## Decision update, 2026-12-16: durable delivery (#91)

The first delivery build (an unconditional full-document outbox copy on every
write, a cursor, slice-move transfer of outbox records) was replaced. The
maintainer approved the redesign and the rollback of the unreleased 3.2.3 tag.
This section supersedes the capture record, worker and slice-move parts above.

- **Rule-gated capture.** Only creations in tessellations an enabled rule
  watches get an outbox record, in the same commit (Local and Prepared commits;
  replicated, moved and system-replicated commits never capture). The record keeps
  only the fields the rules need: rule filter paths, rule fields and the
  connection user's row-filter paths, or the whole document for a `$text` filter.
  It is sealed with the lattice key under the document's own identity.
- **Event identity** stays `BLAKE3(partition, history_id, commit_seq,
  tessellation, source_id, operation)`, computed once at capture.
- **No cursor.** The Overseer's capture loop turns outbox records into delivery
  intents and deletes the records in the same commit. Each intent's ID is derived
  from (event, rule, destination), so a capture repeated after a crash puts the
  same intent instead of a second one.
- **Sending.** An intent is marked `sending`, with a lease, before provider I/O.
  A timeout, crash or expired lease gives `outcome_unknown`, which only an
  operator replay sends again. Rule, connection, destination and the connection
  user's permissions, row filters and field masks are checked again before every
  send. Outside partition 0, partition 0's system records are confirmed current
  over a signed `/lattice/changes?scope=system` request first.
- **History.** Finished intents move to a history tessellation without their
  payload, and history and attempts are deleted after `retention_days`.
- **Backlog.** `max_backlog` unfinished intents stop capture visibly; missed
  events are counted until an administrator resumes capture.
- **Restore and clone.** A restored data directory carries a catalog flag; at
  server start the hex turns it into a replicated hold in the partition's delivery
  control record. An administrator releases it with `resume` or `mark_unknown`.
- **Slice moves.** Outbox records and intents are partition-local and do not move
  with slices: the partition that captured an event delivers it. A drained
  partition is not removed while it has delivery work left.

Regression coverage: the `integrations` unit tests in
`hexdb_core/src/integrations.rs` (including a process-kill test at the capture
and send boundaries), `hexdb_tests/tests/integrations.rs`, the two-partition
delivery check in `hexdb_tests/tests/partitions.rs`, and the restore hold in
`hexdb_tests/tests/point_in_time.rs`.

## Decision update, 2026-12-17: HubSpot imports run in the server (#93)

The plan named the source-plugin interface for the HubSpot importer. It runs in
`hexdb_core` instead, like the Slack adapter, because:

- the connection's token stays sealed in the server; a plugin process would
  receive it;
- writes go through the transaction path as the integration user, so its row
  filters and field masks apply and each contact lands in the partition that owns
  it;
- the checkpoint is a system document on partition 0, replicated in its group,
  so another Overseer resumes from the last page.

Imported documents carry a signed `import` field (provider, account, object,
source ID, source modification time, value hash, run, origin, state). The
signature uses the lattice keys and is checked against every key set, so it
survives rotation; an unsigned claim is neither trusted for version checks nor
able to hide a creation from notification rules. Only `live` creations are
captured for rules. Archived and merged contacts are marked, not deleted; an
absent contact keeps its last known record. OAuth for multi-account remains for
a later step.


### Decision update, 2026-12-17: rehearsal findings (#95)

The performance gate found that a rule watching a tessellation cost every
creation an outbox record and a worker commit even when its filter matched
nothing: +52% p95 for single inserts. Capture now evaluates each enabled rule's
filter in the source commit and records only creations some rule matches. This
changes no outcome: event is `document.created`, so a creation that doesn't
match at commit can never be delivered. Row filters and permissions are still
decided at send time. After the change the idle variant is within 1% of 3.1.7.

The failover rehearsal found that a provider's `Retry-After` held only the
deliveries in the same dispatch pass: a creation captured during the wait was
sent at once, and a new Overseer forgot the wait. A retry answer now holds the
whole connection until its time, the worker rebuilds that from stored `retry`
deliveries when it rescans, and an operator's replay ends it. Waits that aren't
the provider's (a paused rule, a hold, configuration freshness) still delay
only their own deliveries.

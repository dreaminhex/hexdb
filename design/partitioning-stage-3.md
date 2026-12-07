# Design: partitioned writes, stage 3 (two-phase commit)

Status: accepted 2026-12-04 (decisions below), before any code. It builds on design/partitioning.md (decisions 2026-11-19) and design/partitioning-stage-2.md (accepted 2026-11-23, built and released as a preview in 2.7).

Stage 3: writes that span partitions commit atomically. That covers transactions, bulk writes with an `Idempotency-Key`, upserts by key fields, unique indexes, enforced parent links, cascading deletes and dead-lettering to a queue in another partition. Everything stays behind `partitioning.enabled`, and a one-partition lattice behaves exactly as today: every cross-partition path starts with "is the map single?" and takes today's code if it is.

## What the code does today

A survey of the 2.8.2 code found the following. Each point shapes a rule below.

1. **Transactions are optimistic, with no locks.** `run_transaction` (transactions.rs:301) plans the transaction, then commits with `commit_checked`/`commit_with`. These validate every touched document's version under the commit lock and plan again if one changed (up to `MAX_WRITE_RETRIES`). Nothing holds a document between the plan and the commit. Two-phase commit needs a hold that survives across two round trips and a failover, so stage 3 adds one: the prepared set below.
2. **The WAL has three operations:** `Put`, `Delete` and `Batch` (wal.rs:64). Replication, snapshots, backups and point-in-time restore all understand exactly these.
3. **Inserts never cross partitions.** `new_document_id` draws a new ID until it falls in the receiving hex's partition (partitioning.rs:297). A transaction's inserts all land in the partition that coordinates it.
4. **Refusals in place:**
   - Transactions naming a document in another partition, and `delete_where` inside a transaction (transactions.rs:267).
   - Upserts by key fields (writes.rs:596).
   - Creating a unique index on a split lattice (indexing.rs:39).
   - Aggregations, SQL, GraphQL, `near` and live change streams across partitions (forward.rs:709). These are reads, so they aren't stage 3's work; see the decisions.
5. **A gap in stage 2: cascades and parent links aren't refused across partitions.** The stage 2 note says they are, but neither path checks partitions:
   - `plan_cascade` (deletes.rs:253) finds children with `matching_documents`, which reads only this partition. On a split lattice, children in another partition are left in place, pointing at a deleted parent. A `restrict` child in another partition doesn't block the delete.
   - `parent_checks` (deletes.rs:836) reads the parent locally. A child whose parent is in another partition is refused as "parent missing". That's safe, but wrong.

   Partitioning is a preview, and multi-partition maps are only allowed on empty lattices, so this affects test data at most. It still breaks a stated guarantee. See decision 1.

## The approach: records as documents, not new WAL operations

Every record two-phase commit needs is an ordinary system document, written with `Put` in an ordinary commit. That gives three things for free:
- Replication with `min_acks`.
- Failover: a new Overseer has every record its predecessor acknowledged.
- Backups and point-in-time restore. There's no new WAL operation, so every tool that reads the WAL, and every older replica, keeps working.

Two new partition-local system tessellations, added to `PARTITION_LOCAL_TESSELLATIONS`:

- **`_tx`, in the coordinator's partition: the decision.**
  - `{id, participants: [partition...], state: preparing | committed | aborted, created, idempotency, result}`.
  - Writing `state: committed` with `min_acks` is the commit point.
- **`_tx_prepared`, in each participant's partition: what it promised.**
  - `{tx, coordinator, items: [the batch it will commit: puts and deletes with their expected versions], created}`.
  - Writing it with `min_acks` is the yes vote.

## The protocol

The hex that receives a cross-partition write forwards it to its own partition's Overseer, which **coordinates** (a request with an `Idempotency-Key` may go elsewhere: decision 3). Inserts land in the receiving hex's partition (3).

1. **Plan.** The coordinator plans the transaction as today.
   - Operations on documents in other partitions are read from those partitions' Overseers: a strong read with the version.
   - The plan splits into one batch per partition, each with its version checks.
   - A plan that touches one partition commits there as today. That's the fast path, and nothing below happens.
2. **Begin.** The coordinator writes `_tx {state: preparing}` with `min_acks`.
3. **Prepare.** Each participant (the coordinator included) checks its batch under its commit lock:
   - versions;
   - `if_match`;
   - schemas, write permissions and row security, for the calling user, whose identity travels signed on the internal request as forwarding does now;
   - that none of its keys is already prepared.

   If every check passes, it commits `_tx_prepared` with `min_acks`, adds the batch's keys to its **prepared set**, and votes yes. Otherwise it votes no and writes nothing.
4. **Decide.**
   - All yes: the coordinator commits `_tx {state: committed}` with `min_acks`.
   - Any no, or no answer within `partitioning.prepare_timeout_ms` (default 10 s): it commits `aborted`.
5. **Apply.** Each participant commits, in one batch:
   - its prepared items;
   - the deletion of its `_tx_prepared` record;
   - its idempotency record, if the request had a key.

   It then removes the keys from its prepared set. On abort, it deletes the record and releases the keys. These commits go on each partition's change feed as ordinary changes, tagged with the transaction's ID.
6. **Answer.** The coordinator answers once every participant has applied (decision 2), then deletes its `_tx` record. The decision stays in the WAL and in backups.

### The prepared set

- It's an in-memory set of keys on each partition Overseer, rebuilt from `_tx_prepared` when a hex becomes Overseer, before it takes writes.
- `commit_inner` checks every item against it under the commit lock. That's the one place every write passes through: single-document writes, bulk writes, transactions, cascades, `update_where` and TTL expiry.
- A write to a prepared key waits for the transaction to finish (up to the request's deadline, as writes are held during a handover), then goes ahead or gets 409.
- Reads aren't blocked. They see the last committed version, never a prepared one.

### Failures

Each step is safe to crash at, because each durable record is written before anything acts on it:

- **The coordinator's Overseer fails.** Its successor reads `_tx` on taking over:
  - `preparing`: it decides `aborted`. No participant has applied anything, because none applies without a decision.
  - `committed`: it tells every participant to apply. Applying is idempotent: a participant with no `_tx_prepared` record for the transaction has already applied it.
- **A participant's Overseer fails after voting yes.** Its successor rebuilds the prepared set from `_tx_prepared` and asks the coordinator for the decision. It never decides on its own.
- **A participant fails before voting.** The coordinator times out and aborts.
- **A partition loses quorum while it holds prepared keys.** Writes to those keys wait, as all its writes do. The other partitions' writes don't.
- **Orphans.** A `_tx_prepared` record older than 2 x `prepare_timeout` makes its partition ask the coordinator. A coordinator that has no `_tx` record for it answers `aborted`: a transaction is begun before anything is prepared, so a missing record means it never committed.

## What uses it

- **Transactions.** The refusals at transactions.rs:267 go. `delete_where` in a transaction:
  - fans out to find its documents;
  - adds each as an operation with its version;
  - runs as above.

  This gives the same isolation as a one-partition `delete_where` today: documents that match after planning aren't included.
- **Bulk writes with `Idempotency-Key`** run as a transaction. The idempotency record goes in the coordinator's partition with the decision, where a retry looks for it. Which partition coordinates a request with a key is decision 3.
- **Unique indexes, with reservation documents.**
  - A new system tessellation `_unique` holds one document per (tessellation, index, value), naming the document that holds the value.
  - It's placed by the hash of (tessellation, index, value), a new `Placement::ByKey`, not by who wrote it.
  - A write that sets, changes or clears a unique value is a transaction over the document's partition and the reservations' partitions. A delete releases its reservations.
  - Creating a unique index on a split lattice builds the reservations partition by partition, and refuses if two documents share a value.
  - Single-partition lattices keep today's index check. No reservations, no cost.
- **Upserts by key fields** look the key up in `_unique`. The key fields must be a unique index on a split lattice, and the refusal says so if they aren't. The upsert then runs as a transaction on that document, or as an insert plus a reservation.
- **Enforced parent links.** `parent_checks` reads the parent from its partition and adds it to the transaction as a `check` operation with its version. The parent can't be deleted while the child is being written, and vice versa.
- **Cascading deletes and restrict links.** `plan_cascade` finds children through the fan-out query instead of `matching_documents`. `restrict` children anywhere block the delete. The whole cascade (deletes, detaches and the `_deletes` batch record) is one transaction. A large cascade becomes a transaction with many participants, so it's bounded by `transactions.max_partitions` and `MAX_TRANSACTION_OPS`: a cascade over either is refused before anything is written.
- **Dead-lettering to a queue in another partition** is a two-operation transaction: remove from the source, add to the dead-letter queue.

## Limits and costs

- A cross-partition write costs two round trips between Overseers and three replicated commits more than a one-partition write. Single-partition writes cost nothing extra: they check the prepared set, an in-memory lookup.
- At most `transactions.max_partitions` (default 16) participants. Over `MAX_TRANSACTION_OPS` is refused, as now.
- Mixed versions: cross-partition writes are refused (409 `cross_partition`, as in stage 2) until every hex reports a version that understands them. That's the same rule as the epoch.
- Backups: a backup of each partition can still land between one partition's apply and another's. A consistent cut across partitions is stage 5. Until then, restoring a split lattice can show half of a cross-partition transaction, and the preview's warning stays.

## Order of work

Each step is testable alone. Steps 1 and 2 change nothing outside a split lattice.

1. Close the cascade gap (5) as decision 1 says.
2. `_tx`, `_tx_prepared`, the prepared set in `commit_inner`, and rebuilding it on becoming Overseer.
   - Tests: a prepared key blocks a single-document write, and survives a failover of the participant's Overseer.
3. The coordinator: plan across partitions, begin, prepare, decide, apply, recovery on takeover.
   - Tests: fault injection before and after each durable record, in both the coordinator and a participant, with `min_acks`. Every run ends with the transaction entirely applied or entirely absent, and no key left prepared.
4. Transactions and idempotent bulk writes across partitions; `delete_where` in transactions.
5. Parent links, cascades and restrict across partitions.
6. `_unique` reservations, unique indexes on split lattices, upserts by key.
7. Cross-partition dead-lettering.
8. A randomized workload in CI on a schedule, on a 2x3 lattice:
   - transfers between accounts in different partitions, with failovers in each group;
   - check: the total balance never changes, and no transfer is applied twice or half.

   Then the manual, release notes, and the preview's list of limits updated.

## Decisions needed

1. **The cascade gap in the stage 2 preview.**
   - (Recommended) Refuse, now in a 2.8.x patch, deletes whose tessellation has child links and enforced-link writes whose parent is in another partition, as the stage 2 note promised.
   - Or leave it until stage 3 fixes it properly.
2. **When a cross-partition write is acknowledged.**
   - (Recommended) Once every participant has applied it. A read right after the answer sees the whole write, at the cost of waiting out a participant's failover (up to the 30 s handover hold) before answering.
   - Or once the decision is durable. That's faster, but a read in another partition can briefly miss it.
3. **Where an idempotent request's record lives.**
   - (Recommended) In the coordinator's partition, with the coordinator chosen by the key's hash rather than by the receiving hex, so a retry that arrives at a different hex still finds it.
   - Or the receiving hex's partition. That's simpler, but a retry through another hex could apply the write twice.
4. **Merged reads**: aggregations, SQL, GraphQL, `near`, `after` cursors and live change streams.
   - (Recommended) A separate stage after 3, since they're read paths with no effect on safety.
   - Or folded into stage 3.

## Decisions (2026-12-04)

1. **The cascade gap** is closed now, in 2.8.3: on a split lattice, deletes whose tessellation has child links, and enforced-link writes whose parent is in another partition, are refused before anything is written. Stage 3 replaces the refusal with cross-partition cascades.
2. **Acknowledged after every participant applied it.**
3. **The coordinator of a request with an `Idempotency-Key` is chosen by the key's hash**, and its record lives there.
4. **Merged reads are a separate stage after 3.**

## Progress

- **Step 1** (done, 2.8.3): deletes with linked children, and enforced links to another partition, are refused on a split lattice.
- **Step 2** (done): `hexdb_core::engine::prepared`.
  - `_tx` and `_tx_prepared` are partition-local system tessellations.
  - A `_tx_prepared` record stores its batch as JSON text in one field, so it reads back exactly.
  - The prepared set is updated inside the commit that writes or deletes a record, on replicas too, and read from storage before a hex's first write as the Overseer (at startup and after a promotion).
  - `commit_inner` checks it under the commit lock. A write to a held document waits outside the lock (10 s, then 409 `prepared`). A prepare that overlaps another transaction is refused at once.
  - `prepare_local` and `finish_prepared` are what the coordinator calls.
  - Tests: holds block and release writes, an overlapping prepare is refused, a stale version votes no, and holds survive a restart.
- **Step 3a** (done): a participant runs the write pipeline (trash, file guards, schemas, tokenization, parent checks, sealing) when it prepares, and stores the processed batch; it's applied as stored.
- **Step 3b** (done): `hexdb_core::engine::coordinator`.
  - `coordinate` begins, prepares in parallel within `prepare_timeout`, decides (a decision already recorded by recovery stands), finishes everywhere, then deletes `_tx`.
  - `recover_transactions` (coordinator's partition) aborts a record still preparing after the timeout and sends a decided one again, once the decision is replicated.
  - `resolve_prepared` (each participant) asks the coordinator about records older than 2 x the timeout; `tx_decision` answers, with no record meaning aborted.
  - Participants are reached through a trait. Tests run two engines in-process: failures before and after begin, prepare, decide and finish, in the coordinator and a participant, all end entirely applied or entirely absent with nothing left prepared; a late prepare is dropped.
- **Step 3c** (done): the calls between partitions.
  - `POST /lattice/tx/prepare`, `/lattice/tx/finish` and `/lattice/tx/decision`, signed with the lattice key, answered only by an Overseer of the named partition. A refusal (a schema violation, a held document) comes back in the answer with its kind, so the client sees it as the participant gave it.
  - `LatticeParticipants` sends them to each partition's Overseer, and calls this hex directly for its own partition.
  - A background task on every Overseer runs both kinds of recovery every `partitioning.prepare_timeout_ms` (default 10 s; the setting is under `[partitioning]` rather than a new `[transactions]` section).
  - Not yet: the calling user's identity on a prepare (permissions and row security are checked where the write is planned, in step 4), and nothing calls `coordinate` until step 4 wires transactions to it, which also brings the end-to-end test over HTTP.
- **Step 4a** (done): transactions across partitions.
  - The planner reads a document of another partition from its Overseer (`POST /lattice/tx/read`). Row security, field masks and preconditions are checked where the transaction is planned; each participant checks that the versions are unchanged, so those checks still hold when it commits.
  - A plan touching another partition is split per partition (writes and reads) and committed by `coordinate`. A participant holds what it only read as well as what it writes (`reads` in the prepared record), so the transaction stays serializable.
  - `finish` returns the version each document got, so results carry versions as on one partition.
  - Tested in-process (reads, writes, a failed precondition in the other partition, a held read) and over HTTP between two partitions in `hexdb_tests/tests/partitions.rs`.
- **Step 4b** (done): keyed transactions across partitions.
  - The API sends a `POST /transactions` with an `Idempotency-Key` to the Overseer of the partition the key (scoped to its user) hashes to, so retries reach the same coordinator. The engine refuses a keyed transaction whose home is another partition.
  - The `_tx` record carries the key and the result. Closing a committed transaction deletes the record and writes the idempotency record in one commit, so it's never both or neither. Recovery closes the same way, filling in the versions it learns.
  - A retry while a `_tx` record with its key exists gets 409 ("still being finished"): the first attempt may have committed, so it's never run twice.
  - Tested in-process (replay; a crash after the decision, refused retry, recovery, then replay; applied once) and over HTTP (the same keyed request sent to each partition is replayed).
- **Step 4c** (done): `delete_where` in transactions on a split lattice.
  - Filters don't serialize, so each other partition gets the filter as the request sent it (`POST /lattice/tx/match`), parses it, and answers its matches with their versions. The coordinator narrows them by the caller's row filters as it does its own, so a partition returning more than the caller may see can't widen the delete.
  - The 100,000 limit applies per partition to the filter before row filters narrow it, so a broad filter under a narrow role may be refused (413) where a single partition would allow it.
  - Tested in-process and over HTTP.
- **Left from step 4:** bulk writes with an `Idempotency-Key` still commit only in the receiving hex's partition (unchanged from 2.7). Step 4 covered transactions; keyed bulk writes across partitions follow with upserts (step 6), which need the same routing.
- **Step 5 plan** (accepted 2026-12-06: every partition takes part in a linked delete; enforced links across partitions as two-phase writes; one batch ID everywhere): parent links across partitions. Today (2.8.3) both cases are refused.
  - **What makes it hard.** On one partition, a cascade finds children through each link's index, and `children_appeared` re-plans the delete under the commit lock if a child was written after it was planned. Across partitions, a child can be written in partition B while its parent is deleted in A, and neither lock sees the other.
  - **Deleting a document with linked children** runs as a transaction across every partition, not only those with children:
    - The cascade is planned by asking every partition for the children of each deleted document (by the link field, as `/lattice/tx/match` does), recursively, so cascade, detach and restrict work as on one partition.
    - Each partition's prepared record also carries the deleted parents and the children it was shown. Under its commit lock, the prepare checks that its link indexes list no other children (as `children_appeared` does), and votes no otherwise, so the delete is planned again with them.
    - Each partition holds the deleted parents' keys until the decision. A write there that links to a held parent waits, then is planned again (so an enforced link finds the parent gone).
    - So a child written before a partition prepares is found by its check; one written after waits for the decision. A partition that wasn't asked couldn't hold anything, which is why every partition takes part. Cost: such a delete makes a round of calls to every partition.
  - **Writing an enforced link to a parent in another partition** runs as a two-phase transaction: the child's partition writes it, and the parent's partition holds the parent (a read) until it commits. Without the hold, the parent could be deleted between the check and the write. Cost: such writes make a round of calls to the parent's partition. Unenforced links aren't checked, as on one partition.
  - **Delete history and restore.** A delete's history entry and trash records are written per partition (they're partition-local). All partitions use the same batch ID, passed with the prepare, so `GET /deletes` merged across partitions shows one batch and restoring it restores in every partition, as one transaction.
- **Step 5a** (done): linked deletes across partitions.
  - `commit_inner` sends a delete of documents with linked children on a split lattice to `deletes::commit_linked_delete`. It plans the cascade with every partition's children (`plan_cascade` with `/lattice/tx/match`), and commits through the coordinator with every partition as a participant.
  - Each prepare carries the deleted parents and the children that partition showed. Under its commit lock, `prepared_children_appeared` votes no if its indexes list another child. Its record holds the parents, and `prepared_conflict` makes a write linking to a held parent wait.
  - The delete context (batch ID, kind, filter, who) travels with every prepare, so all partitions record one batch. A transaction's deletes across partitions (4c) now share its batch ID too.
  - Not yet: an `Idempotency-Key` on a linked delete, a linked delete inside a transaction (both refused), a merged `GET /deletes` and restoring across partitions (5c). A participant's history entry lists no detached documents (the coordinator planned them).
  - Tested: a partition's prepare votes no on an unseen child and holds the parent (unit), and a cascade over HTTP deletes children in both partitions.
- **Step 5b** (done): enforced links to a parent in another partition.
  - `deletes::foreign_parents` finds new or changed enforced links whose parent is in another partition than the document naming it, and reads those parents there (422 if one is missing).
  - A plain write with any goes to `commit_with_foreign_parents`: a two-phase transaction where its partition writes and each parent's partition holds the parent as a read. A transaction adds them to its parts the same way.
  - Participants run with `parents_held`, so `parent_checks` skips the parents the coordinator holds instead of refusing them.
  - Tested over HTTP: a link from partition 1 to a parent in partition 0, a missing parent (422), and a restrict link across partitions refusing the parent's delete.
- **Step 5c** (done): delete history and restore across partitions.
  - A new lattice call, `/lattice/tx/history`, asks a partition about its history (`deletes::HistoryCall`): the IDs and times of batches matching a query, the records of some batches, a batch's documents in the trash, or its plan to restore or purge a batch.
  - `GET /deletes` on a split lattice merges every partition's matching IDs, orders and pages them, then merges the page's records (counts and restored counts summed, files and detached links together, the earliest time). `GET /deletes/{batch}` and its `in_trash` merge the same way.
  - Restore and purge ask every partition for its plan (`plan_restore`, `plan_purge`): the items, the documents the caller's role must be allowed, and its part of the summary. The coordinator checks the role, refuses documents that exist again unless `skip_existing`, and commits every plan as one two-phase commit. Prepares run as a restore (`restoring`, `internal` travel with the call). Enforced parents in partitions the batch doesn't restore in are read and held, as in 5b; a document changed since planning makes the commit plan again.
  - Tested over HTTP: a cascade across both partitions lists as one batch with merged counts, shows its trash from both, restores in both, and a second restore gets 409.
- **Step 6 plan** (accepted 2026-12-06: unique indexes build online on a split lattice; upserts there need a unique index on their key fields): unique indexes, upserts and keyed inserts on a split lattice. Today unique indexes and upserts are refused there, and a keyed insert runs in whichever partition receives it, so a retry reaching another partition inserts again.
  - **6a, keyed inserts.** `POST /{tess}` and `POST /{tess}/_bulk` with an `Idempotency-Key` run in the partition the key hashes to, like keyed transactions (4b). New IDs are drawn there, so the insert stays one local commit and a retry through any hex finds its record.
  - **6b, reservations.** A system tessellation `_unique` holds one document per (tessellation, index, value), naming the document that holds the value. Its ID is a hash of those, and it's placed by its ID's slice like a user document (kept in its partition's group, not partition 0's system stream).
    - A write that sets a unique value (new, or changed) on a split lattice reserves it: the coordinator reads the reservation from its partition and runs a two-phase write with the document's partition writing the document and the reservation's partition writing the reservation. When both are in one partition it stays one commit.
    - A reservation naming another document is taken over only if that document no longer holds the value (deleted, changed, or past its TTL); the coordinator reads it and holds it as a read, so it can't change back meanwhile. Otherwise the write is refused with 409, as on one partition.
    - Releasing is lazy: deletes and value changes don't touch reservations, so they stay one-partition writes. A stale reservation is harmless (the next writer of the value takes it over); a best-effort cleanup removes it after the commit.
    - Transactions, restores and upserts add reservations the same way. Each partition's own unique index check stays, as a second guard.
  - **6c, creating a unique index online.** On a split lattice partition 0 asks every partition's Overseer to add the index (writes there start reserving), then each partition reserves its documents' existing values, in batches, as two-phase writes that hold the documents as reads. A duplicate drops the index everywhere with 409, as on one partition. A lattice with unique indexes may then be split (still only while empty).
  - **6d, upserts.** On a split lattice the key fields must be a unique index's fields (409 otherwise, saying so). Each document's key is looked up through its reservation: an existing document is replaced in its partition; a new one is inserted here with a new reservation. All of a request's documents commit together, as one two-phase write.
  - Done: 6a (keyed inserts; tested over HTTP: a retry through the other partition's hex is replayed, one document stored).
  - Done: 6b (`engine::unique`: reservations for plain writes, transactions and restores; `_unique` placed by slice and kept out of partition 0's system stream; a write with an `Idempotency-Key` that needs a reservation in another partition is refused with 409 `cross_partition` for now; the best-effort cleanup of stale reservations isn't built yet). Unique indexes are still refused on a split lattice until 6c. Tested (unit): values from both partitions conflict from the other, and a deleted holder's reservation is taken over.
  - Done: 6c (`IndexCall` over `/lattice/tx/index`: add, reserve, drop; each partition waits for the definition from partition 0's catalog before adding it itself, so an older catalog can't drop it; reserving runs in batches of 200 as two-phase writes holding the documents; splitting no longer refuses unique indexes). Tested over HTTP: an index built over both partitions' documents, values then refused from either partition, and an index whose values repeat across partitions refused and dropped everywhere.
  - Done: 6d (`unique::upsert_across`: key fields must match a unique index's; each key's reservation leads to its document, replaced at the version read or inserted, all through `run_transaction`; a 409 is planned again a few times; a keyed upsert routes by the key like inserts). Tested over HTTP: an upsert through partition 0 replaces a document in partition 1 and inserts another, a second upsert through partition 1 replaces that one, and a key without a unique index is refused.
  - Not in step 6: `_update` (update by filter) and bulk deletes by filter across partitions with a key; a files tessellation's path index stays unique per partition, as documented.
- **Step 7** (done, no new commit path): stage 2 kept every queue in partition 0 (`_queue_<name>` is a system tessellation there, and `/queues` routes there), so a move to a dead-letter queue is already one commit in one partition. Tested over HTTP: a message used through partition 1's hex reaches its dead-letter queue. If queues are ever spread over partitions by name, dead-lettering becomes a two-operation transaction, as planned above.
- **Step 8** (in progress): `hexdb_tests/tests/partition_soak.rs`, run on demand by the `Soak` workflow: two partitions of three hexes, `min_acks = 1`, workers moving money between accounts in different partitions (keyed transactions, retried on uncertain answers through any hex), and a partition's Overseer killed and brought back every 20 seconds. At the end: each transfer at most once, each balance its start plus its transfers, the total unchanged, every transfer answered 200 present.
  - Fixed, found by it: a new Overseer of partition 1 couldn't collect its slices right after the split (the only holder was partition 0's Overseer, which refused); an Overseer now serves slices of other partitions (unchanged in its history since the split). Partition 0's catalog carried the trash's and other partition-kept tessellations' indexes, so another partition dropped an index it was building (the "indexing the trash" failure in CI run 47714945162); those definitions no longer travel. A finish that lost a race with another one answered before that commit had its replica acks.
  - Fixed: under load (six debug servers on one machine) the Overseer role flapped after kills and a transfer was left half applied. The logs showed a replica whose probes timed out (a starved CPU) losing sight of every peer at once and, alone in its view, electing itself while the real Overseer went on; when the two met, the loser's writes were dropped. On a split lattice, taking over with no sitting Overseer now needs the votes of a majority of the partition's hexes (`discovery::win_votes`, `/lattice/vote`): one candidate per voter at a time, refused by a hex that leads, sees a leader, or is further along. Soak after the fix: no flapping, books balance.
  - Fixed, found by the soak afterwards: a restarted hex claimed its old role back without a vote (now the same majority vote at startup); a voter's 3-second promise expired before it saw the winner lead, so it elected a second one (a vote now binds until the winner is seen leading or lost, at most 20 s, and a losing candidate releases its votes); a replaced Overseer that didn't know yet still got acknowledgements (a hex whose vote binds to another candidate stops polling, and so acknowledging, the old one); and a committed transaction couldn't apply its part on a new Overseer, because replicas number what they copy in their own sequence and the versions checked at prepare never matched there (the part is now applied checking only its record; its documents were held since prepare).
  - Open: on a Windows machine running six debug servers the hexes keep losing contact (connections between them fail), so the soak there doesn't finish cleanly; it runs on Linux CI (`Soak` workflow).
- **For step 3**, found while building step 2:
  - A prepared batch is stored before the write pipeline runs (schemas, tokenization, sealing of masked fields), which happens when it's applied. So a masked field is in the record in plain text, encrypted at rest but not sealed. Step 3 runs the pipeline at prepare and stores the result, applied as is.
  - A record holds a whole partition's batch in one document, so it's bounded by the document size limit. Large transactions need the record split, or that limit raised for `_tx_prepared`.

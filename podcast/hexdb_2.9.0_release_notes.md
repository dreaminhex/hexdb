# What's New in HexDB 2.9.0: Writes That Cross Partitions, Together

Source notes for the HexDB Podcast episode after 2.8.3 and 2.8.4. Those releases refused anything that would write to two partitions at once, because nothing could make two partitions commit together. 2.9.0 is the release that can: a distributed commit protocol, and everything built on it.

The thread: a promise HexDB makes on one server (all or nothing, nothing twice, links and unique values hold) now holds on a split lattice too, and a week-long effort to break it found what it found.

---

## Background: where partitioning stood

- A HexDB lattice is a group of hexes (servers). Partitioning, a preview since 2.7, splits a lattice into groups. Each partition owns part of the data (by slice: a hash of the document ID) and has its own Overseer, so writes spread across more machines.
- Until now, each partition committed its own writes on its own. So a write touching two partitions couldn't be all or nothing, and 2.8.3 refused those writes with 409 `cross_partition` rather than let them half-happen.
- 2.9.0 removes almost all of those refusals.

## The core: two-phase commit between partitions

- One partition coordinates. It asks every partition involved to **prepare**: check the write (schemas, permissions, unique values, links), run it through the full write pipeline, store the result, and hold the documents it touches so nothing else can change them. Each partition votes yes or no.
- If every vote is yes, the coordinator records the decision **commit**, replicates that decision, and tells every partition to apply what it stored. Any no, or a timeout, and everyone discards.
- What makes it safe is what happens when something dies halfway:
  - The coordinator records each transaction before it starts. If it crashes, whichever hex takes over finds the record and finishes the job: aborts one that never got its votes, re-sends a decided one.
  - A partition holding a prepared write that hears nothing asks the coordinator what was decided. No record means aborted.
  - Prepared writes survive restarts and failovers: they're stored and replicated like data.
- Tested by crashing at every step, coordinator and participant, before and after each message: every case ends with the write entirely applied or entirely absent, and nothing left held.

## What it unlocks

- **Transactions across partitions.** `POST /transactions` can now read and write documents anywhere. Documents it only reads are held too, so the result is serializable: as if it ran alone. Preconditions, row-level security and field masks are checked where the transaction is planned.
- **Retries that never run twice.** A transaction with an `Idempotency-Key` always goes to the partition its key hashes to, so a retry through any hex reaches the same coordinator and gets the first answer back. Keyed inserts and bulk writes route the same way.
- **Deletes by filter** (`delete_where`) inside transactions: each partition finds its own matches.
- **Linked deletes.** Cascade and restrict links work across partitions again: deleting a parent removes its children everywhere, or is refused everywhere, in one commit. The 2.8.3 refusal is gone.
- **Links to a parent in another partition.** A document can point at a parent anywhere. The parent is checked, and held, so it can't be deleted while the child is being written.
- **Delete history, restore and purge.** The trash and delete history merge every partition's part, so one cascade shows as one batch, and restoring it restores everywhere together.
- **Unique indexes.** Uniqueness is the hard one: two partitions could each accept the same email address. Each unique value now has a reservation, a small record placed by its own hash, so the two writers meet in one place and one of them loses. A new unique index builds online on a split lattice, and if existing data already has a duplicate, the index is dropped everywhere with a clear error.
- **Upserts.** Insert-or-replace by key works on a split lattice, as long as the key fields have a unique index (the reservation is how it finds the existing document). Without one, it's refused, saying so.
- **Queues** live in partition 0, so moving a message to its dead-letter queue was already a single commit. Now tested.

## Trying to break it: the soak test

- A new test builds a lattice of two partitions with three hexes each, starts workers moving money between accounts in different partitions, and kills a partition's Overseer every 20 seconds.
- At the end, the books have to balance: no money appears or vanishes, no transfer is applied twice or in half, and every transfer that was answered 200 is there.
- It found four real problems, all fixed in 2.9.0:
  - **A new Overseer couldn't start right after a split.** The only hex holding its data was the other partition's Overseer, which refused to share it. It shares now: that data hasn't changed since the split.
  - **A partition dropped an index it was building.** Partition 0 sent every partition index definitions for things each partition keeps for itself (its trash, its transaction records). Those no longer travel. This was also a test failure in CI that had looked like a flake.
  - **A race in finishing a commit.** When two attempts to finish the same transaction raced, the loser could answer "done" before the winner's write was on a replica. Now it waits.
  - **Two Overseers in one partition.** The big one. On a busy machine, a replica whose network checks timed out saw every other hex vanish at once, and elected itself while the real Overseer was still running. When the two found each other, one stepped down and its recent writes were dropped: a transfer applied in one partition but not the other.
    - The fix: on a split lattice, a hex can only take over its partition with votes from a majority of that partition's hexes, itself included. Each hex votes for one candidate at a time, and refuses if it can still see a sitting Overseer or holds newer data than the candidate. A cut-off hex can't win alone, and two can't win at once.
    - The trade-off, stated plainly: a partition needs three hexes to fail over by itself. With two, the survivor can't win a majority, and waits.
    - After the fix, the soak runs clean: no flapping, books balance.

## Why it's still called a preview

- With 2.9.0, writes on a split lattice keep the same guarantees as on one server: all or nothing, never twice, links and unique values enforced. That's tested by crashing every step of the protocol and by the soak test above.
- "Preview" is about two operational features that aren't built yet, not about whether writes are correct:
  - **Growing a live lattice.** Today you split a lattice when it's new and empty. Moving existing data between partitions, so a running lattice can be split, is the next stage.
  - **Point-in-time backups across partitions.** Each partition backs itself up, at nearly the same moment. A restore can show one partition a moment ahead of another. Backups taken as one consistent point across all partitions come after that.
- Those two matter for running a production database: you need to be able to grow it, and restore it exactly. Until both are in, partitioning stays opt-in (off unless you turn it on), and we say plainly what it doesn't do yet.
- Unsplit lattices, which is every lattice unless you turn partitioning on, are unaffected.
- Smaller limits in 2.9.0:
  - Update-by-filter and bulk delete-by-filter with an `Idempotency-Key` don't yet span partitions.
  - A keyed plain write that needs a unique-value reservation in another partition is refused (409 `cross_partition`); a transaction does it.
  - A file's path is unique within its partition, not across the lattice.
  - Lattices that aren't split are unaffected by all of this, including the new election rule.

## For listeners who run HexDB

- Nothing to change on an unsplit lattice.
- If you're trying the preview: give each partition three hexes, so it can fail over on its own.
- The `Soak` workflow in the repository runs the failover test on demand.

# Design: partitioning stages 4 and 5 (out of preview)

Status: proposal, 2026-12-07. Builds on `partitioning.md` (sections "Backups and restore" and "Adding and removing partitions"), `partitioning-stage-2.md` and `partitioning-stage-3.md`.

Partitioning leaves preview when both are done:
- **Stage 5 first: consistent backups and point-in-time restore of a split lattice.** Today each partition backs up and ships its own history, and a restore can show one partition a moment ahead of another. This is the more important stage (user, 2026-12-07).
- **Stage 4 second: growing a live lattice.** New hexes discover the lattice with its key, form a partition, and slices move to it while the lattice keeps serving.

## Stage 5: one consistent point across partitions

### The problem

A transaction across partitions commits at different moments in each partition (stage 3: prepare, decide in the coordinator's partition, then finish in each). Restoring every partition to the same wall-clock time T can't make them agree. Two things go wrong:
- **Clock skew.** Each partition's history is stamped by its own hexes' clocks.
- **The same T falls at different points of one transaction.** At T, one partition may have applied its part and another not yet.

### Cuts

A **cut** is one consistent point: for each partition, a position in its history.
- Partition 0's Overseer takes a cut every `partitioning.cut_interval_ms` (default 1000).
- Taking one: pause new commit **decisions** for transactions across partitions (not prepares, not single-partition writes), read every partition's published position, record the cut, resume. The pause is one round trip to each partition's Overseer, a few milliseconds.
- The cut record (`_cuts`, in partition 0's system stream, so it's shipped and replicated like the map) holds its time (partition 0's clock), the map epoch, and each partition's position.
- A partition that doesn't answer within the timeout: the cut is skipped (logged; the dashboard shows the last cut's age). Restore precision degrades; correctness doesn't.

### Why a cut is consistent

- **Decided before the pause:** the decision is in the coordinator's history at or before its position in the cut. Each participant has either applied its part (before its position) or still holds the prepared record at its position. Prepares come before decisions.
- **Decided after the pause:** no participant applied its part before its position, since finishing comes after deciding.
- So restoring each partition to its position and then running stage 3 recovery gives every transaction entirely or not at all:
  - A prepared record whose coordinator has a commit decision at the cut is applied.
  - Any other prepared record is dropped: no `_tx` record means aborted, as today. Begin always precedes prepare, so a missing record means the decision came after the cut.
- Single-partition writes need nothing: each partition's position is a prefix of its own history.

### Point-in-time restore

- `hexdb restore --to <time>` on a split lattice picks the latest cut at or before `<time>`. Precision is the cut interval, said in the output and the docs.
- Each partition restores from its own shipped history to its position in that cut. Shipping gains a "restore to position" target next to "restore to time".
- Then the map at the cut's epoch is restored, and recovery runs before the lattice takes writes.
- The restore checks first that every partition's shipped history covers its position, and refuses otherwise. This is the same proof rule as today's PITR.

### Backups (`POST /backup`, scheduled backups, drills)

- A lattice backup takes a fresh cut and has each partition back up at exactly its position. Each partition's snapshot point is taken under the same decision pause.
  - To check in code: that a hex can fix a snapshot point (memtable freeze plus SST list) quickly enough to hold the pause. If it can't, the backup copies to a position at or past the cut and records the cut, and restore rolls forward from the snapshot through shipped history to the cut.
- `contents.hxe` lists the cut. `verify-backup` and the drills check that every partition's part is present and at its position.

### Tests

- A soak variant: transfers across partitions, failovers, cuts every 200 ms, then restore to several cuts. Each restored lattice must balance its books.
- Unit tests:
  - a cut taken mid-transaction, at every step of the protocol;
  - a skipped cut;
  - a restore refused for missing coverage.

## Stage 4: growing a live lattice

### Discovery: new hexes find the lattice by its key

- Hexes started with the lattice's key already discover it (lattice-wide discovery, `network.peers`, multicast). A hex the map doesn't place is "unplaced": it's never elected and holds no data (stage 2).
- New: unplaced hexes are listed on the Partitions page and in `GET /status/partitions`, grouped by `partitioning.join_as`. That is an optional label, so hexes started together ("p2") show as one group.
- **Forming a partition:** an administrator picks a group of unplaced hexes and presses **Form partition**. Partition 0 commits a new map: a new partition with those hexes and no slices yet. The new group elects its Overseer (majority vote, as in 2.9).
  - Three hexes are needed so the partition can fail over on its own. With fewer, the page warns but allows it.

### Moving slices (rebalancing)

After a partition forms, the Overseer of partition 0 plans moves toward an even spread and runs them one slice at a time, each move a sequence of steps whose state is stored in `_moves`. For each slice s, from partition A to partition B (per `partitioning.md`):

1. **Copy:** B's Overseer copies s from A: a snapshot, then A's change feed for s. This includes `_unique` reservations, which are placed by slice.
2. **Catch up** until B is within a few changes of A.
3. **Fence:** A stops taking writes and prepares for s: 421 "moving", which routers hold for up to 10 s as during a handover. A waits until no prepared transaction holds a document of s, records its last position for s, and B applies up to it.
4. **Flip:** partition 0 commits the map with s on B and the epoch plus one. Routers resend held writes, which now go to B.
5. **Release:** A keeps s read-only for a grace period, then deletes it.

A crash at any step leaves s owned by exactly one partition. Before the flip it's A, and B's copy is discarded. After the flip it's B, which has everything up to the fence. Moves can be paused, and undone by moving the slice back.

### Interactions

- **Cuts (stage 5):** a cut records the map epoch. B ignores slices it doesn't own at that epoch, so a restore to a cut taken mid-copy discards B's partial copy.
- **Delete history and the trash** stay in the partition that recorded them; history is already merged across partitions (stage 3). A restore from the trash writes into the slice's current owner.
  - To check in code: restore plans use the current map, not the recording partition.
- **Removing a partition** is the same steps in reverse: its slices move out, then its hexes become unplaced and can be retired.
- **The empty-only rule** (stage 2) is lifted once moves pass the soak.

### Tests

- A soak variant: the transfer workload while a third partition forms and slices move, with failovers of A, B and partition 0 during each step.
- Then the books balance, and a restore to cuts taken mid-move balances too.

## Order of work

1. Stage 5:
   1. cuts (record, pause, interval, dashboard age);
   2. shipping restore to a position;
   3. restore of a split lattice to a cut, with recovery;
   4. backups and drills at a cut;
   5. soak with restores.
2. Stage 4:
   1. unplaced hexes listed and grouped (`join_as`);
   2. Form partition;
   3. one slice move with all five steps and crash tests;
   4. the planner, pause and undo;
   5. removing a partition;
   6. soak with moves; lift the empty-only rule.
3. Drop "preview" from the docs and the admin UI; release as 3.0 (user, 2026-12-07: a major release).

## Progress

- **Stage 5, step 1 (done):** `engine::cuts`.
  - Every commit decision passes a gate (`Cuts::deciding`).
  - `POST /lattice/tx/cut` holds the gate and answers the partition's history and position (`CutCall::Hold`). A second call releases it (`CutCall::Release`), answering whether the hold was still in place. A hold ends by itself after 2 s.
  - Partition 0's Overseer holds every partition, then releases them all, and records `_cuts` only if every hold was still in place at its release. The record holds the time, the epoch and the positions, with a 30-day TTL and no replica acknowledgements.
  - Configured by `partitioning.cut_interval_ms`; `last_cut_ms` is in `GET /status/partitions`.
  - Unit test: a hold stops decisions until it's released or expires.
  - Left for step 4: the cut age on the dashboard, and the TTL following the point-in-time retention.

- **Stage 5, step 2 (done):** restore to a position.
  - `wal::cut_after` cuts a segment at a time or at a sequence number (`RestoreLimit`). A sequence number inside a commit is an error, since cuts record positions between commits.
  - `restore::restore_to_position(store, prefix, history, seq, to, keys)` takes the newest checked base at or before `seq` in that history, then the chained segments, cut exactly at `seq`. It refuses unless the history holds every commit up to exactly `seq` ("shipped through N, not M").
  - The catalog journal entry used is the newest one at or before the last kept commit's time, as a time restore picks it.
  - Time restores share the same staging and rename code (`into_place`).
  - Unit test: a batch is kept whole, a position inside a commit is refused, and a position past the end reports where the history ends.
  - The end-to-end test against S3 comes with step 3.

- **Stage 5, step 3 (done):** restore of a split lattice to a cut.
  - `hexdb restore` finds `<prefix>/partition-0/history/` (`restore::shipped_split`) and calls `restore::restore_to_cut`.
  - It restores partition 0 to `--until` in a scratch folder, opens it offline, and takes the latest whole cut at or before that moment from `_cuts`. It looks back 1 minute, then 1 hour, then everything kept.
  - Every partition is then restored to its position in the cut (`restore_to_position`), into `<to>/partition-N`. If one fails, the folders already restored are removed.
  - The map comes back with partition 0 (`_partitions`). Commits prepared but undecided at the cut are settled by the usual recovery when the hexes start.
  - Test: `point_in_time.rs` `a_split_lattice_restores_to_one_cut`. Transactions set one counter on an account in each partition. Each partition, restored and started by itself, shows the counter from before the moment.

- **Stage 5, step 4 (done):** backups and drills at a cut.
  - Answered: a hex fixes a backup's position in milliseconds (a WAL rotation under the state lock), so each part is fixed inside the cut's hold. The parts' positions needn't equal the hold's positions: any positions read while every partition holds its decisions are a cut.
  - User decision (2026-12-08): each part stays a local backup folder on its partition's Overseer (no upload to the object store).
  - `POST /backup` (scope lattice) on a split lattice goes to partition 0's Overseer: `cuts::backup_at_cut` holds every partition, has each fix its part (`CutCall::Backup`, which answers once the position is fixed and copies on), releases, and waits for every part (`CutCall::BackupState`). A lost hold or a failed part removes every part (`CutCall::Discard`, deferred while a part still copies); a lost hold is tried three times.
  - Each part's `backup.json` has `cut` (id, partition, partitions, epoch); `verify-backup` names it. The drill on partition 0's Overseer also asks each partition's Overseer for its part.
  - Test: `partitions.rs` (the backup at a cut, forwarded from partition 1, and the drill with and without partition 1's part).
  - Still open from step 1: the cut age on the dashboard, and the cut TTL following the point-in-time retention.

- **Stage 5, step 3b (done):** a restored split lattice starts as one hex per partition.
  - Found while writing the soak: a split lattice elects by a majority of the hexes the map lists, so a lone restored hex of a three-hex partition could never lead, and nothing could change the map. User decision (2026-12-08): rewrite the map.
  - `restore_to_cut` rewrites partition 0's restored map (epoch + 1) to list only the hex each folder restores as (its catalog's ID); the other partitions take it from partition 0's system stream. For a backup at a cut, partition 0's part lists every part's hex, and `hexdb restore-map <part>` does the same rewrite.
  - Found by the soak: a partition's Overseer killed before shipping its last seconds leaves the latest cuts uncovered (its successor ships a history of its own). The restore now tries the newest cuts that look covered, newest first (up to 10), passing over any whose position a history didn't ship, and reports them.
- **Stage 5, step 5 (in progress):** the soak (`partition_soak.rs`) ships to S3 with cuts every 200 ms when `HEXDB_TEST_S3_ENDPOINT` is set, restores to the cuts at three moments, starts each restored lattice (one hex per partition) and checks its books and every transfer answered 200 at least 3 s before its cut. The Soak workflow has the RustFS service.

## Decisions (user, 2026-12-07)

1. Cuts every 1 s by default (`partitioning.cut_interval_ms = 1000`): restore precision 1 s.
2. Forming a partition is administrator-confirmed, with notifications. When unplaced hexes appear, administrators are notified:
   - in the admin UI: a dashboard alert and a badge on the Partitions page;
   - by email: once per group, through the existing alert and email channels.
   Form partition stays a manual action.
3. Rebalancing runs on its own after a partition forms, one slice at a time, and can be paused or undone from the Partitions page.
4. Stages 4 and 5 ship as 3.0, a major release.
- **Stage 4, steps 1-2 (done):** `partitioning.join_as`, `partition_candidates`, `form_partition`, `POST /status/partitions/form`.
  - On a one-partition lattice a hex with `join_as` waits (`waits_to_form`): it's in no group, owns no slices and is never elected. Discovery records labelled peers (`note_waiting_hexes`) so the other hexes leave it out of elections, quorum and replication too.
  - A map change that keeps every slice's owner (`same_owners`) is accepted whatever the lattice holds; a non-zero partition with hexes may own no slices.
  - Forming lists partition 0's hexes explicitly the first time and refuses hexes with a replication history (they'd hold stale documents).
  - Inserts on a hex whose partition owns no slices are routed to partition 0 (`forward::routed_partition`).
- **Stage 4, step 3 (done):** `engine::moves`.
  - 3a: on a split lattice every read of user documents (get, list, query, sorted index walk, vector search, counts) shows only the partition's own slices (`readable_slices`); replica snapshots and storage checks see everything. Counts are dropped when a map change moves slices.
  - 3b: `_moves` on partition 0 holds each move (copying, fenced, flipped, done; aborting, aborted). Partition 0's Overseer drives it every 500 ms (`drive_move`) through `/lattice/tx/move` calls (`MoveCall`).
  - Copy (B): A's position, snapshot pages of the slice (user tessellations and `_unique`) with versions, then A's changes to the slice; vault entries the copied documents name come from A. B commits them with `CommitMode::Moved` (no pipeline, placement or fence checks; acknowledged; origin `slice-move`, so triggers, plugins and client feeds skip them). A copy that fails starts again from scratch (B first deletes what it had).
  - Fence (A): a `_fences` record per slice (partition-local; the mask is kept under the commit lock, loaded with the prepared set). Local writes and new prepares touching the slice are refused; prepared commits still go through. A answers once holds on the slice are gone, every commit is published and its replicas have the fence.
  - Flip: when B has applied up to the fence, from the same history, and its replicas have the copy, `flip_slice` commits the map with only that slice changing owner. A record that missed the flip (partition 0 failed over) is moved on when the map already has it.
  - Release: after 10 s, A deletes its copy a page at a time and drops the fence. Abort: A drops the fence, B deletes its copy.
  - Tests: `a_slice_moves_to_a_new_partition_while_it_takes_writes` (a client patches a document of the slice through the move; its last acknowledged value survives), `a_slice_move_can_be_undone_and_survives_its_destination_restarting`.
  - Left for later steps: routers holding writes during the fence instead of 503; a sweep of documents a partition holds outside its slices after a restore to a cut mid-move; idempotency records stay in A (a retry after the move runs again in B); release and discard rescan the tessellation per page.
  - Idempotency records (2026-12-09, done): each record names its slice (`slice`): the document's for a write to one document by ID (`IdempotencyKey::for_document`, as those run where the document is), otherwise the key's own (where keyed transactions and inserts run). A move copies records by that slice, and the fence refuses a record of the fenced slice, so B has every record by the flip. Records before 3.0 have no `slice` and count as the key's. Release and discard leave records behind until their TTL (24 h): a retry goes to the new owner, and a later copy back overwrites them with the source's. Test: `partitions.rs` (a keyed PATCH sent again after its document's slice moved is replayed).
  - Routers hold writes during the fence (2026-12-09, done): a fenced commit refuses with `EngineError::SliceMoving` (503 `slice_moving`, untouched). `forward::forward_writes` on a split lattice keeps the body of a write that is safe to send again (one document's write, which is one commit, or any write with an Idempotency-Key) and routes it again every 200 ms for up to 20 s while the answer is `slice_moving`, so after the flip it goes to the new owner. Test: the writer in `a_slice_moves_to_a_new_partition_while_it_takes_writes` gets no refusal.
  - Leftovers after a restore to a cut mid-move (2026-12-09, no change needed): cuts hold every move step, so documents outside a partition's slices at a cut always belong to a move record still active at that cut. A restored lattice starts with rebalancing halted; resuming finishes or undoes those moves (a copy deletes what an earlier try left first, release and discard delete the rest), so no separate sweep is needed.
- **Stage 4, steps 4-5 (done):** `moves::plan_next` and the settings record in `_moves` (`Rebalancing`: paused, draining).
  - Every round, partition 0's Overseer drives every active move (one before its flip; any number releasing), then, with none before its flip, plans the next: a draining partition's highest slice to the partition with the fewest, else from the most to the fewest while they differ by more than one. Only partitions with hexes take part; a slice still releasing isn't picked. A destination needs an Overseer first.
  - Pause stops planning (draining goes on). Undo of a finished move pauses and moves the slice back. Remove marks a partition draining; once it has no slices and nothing is releasing, the map drops it (to the implicit map when one partition is left).
  - Test: `rebalancing_spreads_the_slices_and_removes_a_partition` (64 slices to 32/32, undo, remove back to one partition; documents counted once).
- **Cuts hold every crossing step (2026-12-09, user decision).** The Linux soaks found three restores that weren't consistent: a cut held only commit decisions, but partitions answer a hold up to 2 s apart, and other steps that depend on another partition's state could land in between (a coordinator closing a transaction after its participant's position, a flip after the destination's position but before its copy caught up, a forgotten record after a re-sent decision). Patching each with timing (keeping closed records, waiting before a flip) was replaced by one rule: every crossing step passes through the cut gate, on both sides of the dependency. That covers preparing a part (found by the next run: a cut could have a decision while a part's position lacked its prepare, and recovery then closed it with one half), deciding, applying or discarding a prepared part, closing a transaction, and in a move the copy's writes and deletions, the fence, the flip and the move record. If a step depends on a step at another partition, either that step is in the other's position, or it waited for the release and so did the dependent one. Unit test: `a_hold_stops_a_prepared_part_from_being_applied`.
- **An Overseer records every slice as held (2026-12-09).** Found by the move soak: a hex promoted to Overseer recorded the slices its partition owned then; slices moved in later weren't added, so a restart, or a restore of its history, waited forever to collect them. A hex leading its history now records all slices (moves copy whatever comes in). Also, a cut's hold is refused by a hex that isn't its partition's Overseer.
- **Restored lattices start quiet (2026-12-09, user decision).** A lattice restored to a cut (or from a backup at a cut, `restore-map`) starts with rebalancing halted (`Rebalancing.halted`: no move goes on, not even one under way at the cut, until an administrator resumes rebalancing) and shipping for point-in-time restore off (it would ship into the original's folder). Found by the soak: a restored partition 0 went on flipping and releasing the moves under way at the cut.
- **Stage 4, step 6 (in progress):** `partition_soak.rs` `transfers_survive_slice_moves_and_failovers`: hexes 3-5 start waiting, partition 1 forms while transfers run, rebalancing moves 32 slices under failovers, then the books and (with S3) restores to cuts taken mid-move. The Soak workflow runs both soaks one after the other. Found by it: a one-document GET with `x-hexdb-partition-local` was still passed to the partition owning the document; it now stays local. Local Windows run (120 s, 3 failovers, 2,519 transfers) passes.
- **Move generations in versions (done).** Found while planning the soak: sequence numbers are per partition, so after a move a document's version could equal one read before it, and `if_version` would match a stale read. User decision (2026-12-09): the map counts each slice's moves (`generations`); a document's version is `DocVersion { generation, seq }`, a plain number while its slice has never moved and `"g.seq"` after. `if_version`, transaction results, the ETag and GraphQL (a JSON value) carry it. Test: the slice-move test checks a pre-move version gets 409 and the `"1.seq"` one succeeds.
- **Layouts on lattices with data (2026-12-09).** The empty-only rule for `PUT /status/partitions` is lifted. An empty, unsplit lattice still takes a layout at once. Otherwise `apply_partition_layout` commits the wanted hexes with the current owners (partitions left out stay, draining) and sets `Rebalancing.target` to the layout's owner of each slice; the planner moves slices that aren't where the target puts them, lowest first, and only between partitions that have an Overseer. Once the target is reached and no move is busy, the target clears and rebalancing pauses, so it holds. A partition given slices must have hexes (400). Test: `partitions.rs` (the split refused without hexes, a single layout draining partition 1, a one-slice layout move).
- **Release and discard from one scan (2026-12-09).** `delete_slice_page` scans the tessellations once per call and deletes a page per commit for up to 3 s (`RELEASE_BUDGET`), instead of rescanning for every page. The rest goes on the next call.

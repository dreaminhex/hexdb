# What's New in HexDB 2.8.3 and 2.8.4: Saying No Until We Can Say Yes

Source notes for the HexDB Podcast episode after 2.8.1 and 2.8.2. Two more small releases: one closes a correctness gap in partitioning, the other updates a dependency the day its security advisories came out. Behind them, the biggest piece of engineering since partitioning began: writes that commit across partitions together, coming in 2.9.

The thread: when a database can't do something correctly yet, the right answer is to refuse it clearly, not to do it partly.

---

## Background: what partitioning is

- A HexDB lattice is a group of hexes (servers). Normally every document has one home: the Overseer, which takes the writes, while replicas keep copies.
- Partitioning, a preview since 2.7, splits a lattice into groups. Each partition owns some of the data and has its own Overseer, so writes spread across more machines.
- It's off by default, and a lattice can only be split while it's empty.
- The catch: a hex only sees its own partition's documents, and each partition's Overseer commits its own writes independently. Nothing yet makes two partitions commit together, so a write that touches both can't be all or nothing: one half could succeed while the other fails, or a crash could land in between. Until that exists (2.9), such writes have to be refused.

## 2.8.3: deletes and links across partitions

### The gap

- HexDB lets you link documents: an order's line items point at the order, and the link can say what happens when the parent is deleted. Cascade deletes the children; restrict refuses the delete while children exist.
- On a split lattice, a delete only saw children in its own partition.
- Children in another partition were left pointing at a deleted parent, and a restrict link in another partition didn't stop the delete.
- That broke a promise HexDB makes about linked data. It only affected lattices running the preview, split into partitions, so at most test data. It was still wrong.

### The fix

- Deleting a document whose tessellation (collection) has linked children is now refused on a split lattice: 409 `cross_partition`, with nothing written.
- A document whose enforced parent link points at another partition is refused the same way. It used to say "parent missing", which wasn't true: the parent existed, just somewhere this hex couldn't check.
- Lattices that aren't split are unaffected.

### Why refuse instead of fix

- Doing it properly means a delete in one partition and deletes in another commit together, all or nothing. That's a distributed transaction, and it's what's being built for 2.9 (below).
- Until then, a clear refusal is better than a delete that half-happens. You can retry a refused request; you can't easily repair a half-finished one.

## 2.8.4: a security update, the same day

- On December 5, 2026, several security advisories were published for wasmtime, a WebAssembly runtime (RUSTSEC-2026-0636, -0640, -0642, -0646, -0647 and others). They describe panics, a stack overflow and a segfault that WebAssembly code could cause.
- HexDB's dependency audit, which runs on every push, caught them the same day.
- Where wasmtime is in HexDB: the malware scanner, YARA-X, compiles its rules to WebAssembly and runs them with wasmtime. That's its only use.
- The only WebAssembly it runs is the code YARA-X generates from the scanner's rules. Uploaded files are scanned as data, never run. We know of no way to reach these bugs through HexDB.
- We released anyway. "We don't think it's reachable" is a reason not to panic. It isn't a reason to keep running a runtime with known advisories.
- 2.8.4 is 2.8.3 plus the wasmtime update and nothing else. It was cut from the 2.8.3 release rather than from the main branch, so the unfinished 2.9 work didn't ship with it. No configuration or data changes.

## Coming in 2.9: writes that commit across partitions

This is the work 2.8.3's refusal is waiting for. It isn't released yet; the core is built and tested.

### The problem

- Take a transfer: subtract 30 from an account in partition 0, add 30 to an account in partition 1.
- Each partition can commit its half on its own. If one succeeds and the other fails, or a server crashes in between, money appears or disappears.

### Two-phase commit, the HexDB way

- One Overseer coordinates. First it writes down that the transaction has begun.
- Then it asks every partition to prepare. Each partition checks its part: that the documents haven't changed since the plan, and that the write fits its schemas. (Checking the calling user's permissions there too comes with the next step.) It runs the full write pipeline, including sealing masked fields, and saves the result as a promise. Until a decision arrives, the documents in that promise are held, and other writes to them wait.
- If every partition says yes, the coordinator writes down "committed"; otherwise "aborted".
- Then every partition applies its promise, or drops it.

### Why it survives crashes

- Every one of those records is an ordinary document in a system collection. That means it's replicated, survives a failover, and is in every backup, like any other data.
- Every record is written before anything acts on it. So a crash at any point leaves enough behind to finish the job:
  - A coordinator that crashes before deciding: its successor aborts the transaction. Nothing was applied, because nothing applies without a decision.
  - A coordinator that crashes after deciding: its successor sends the decision again. Applying twice is harmless; a partition that has already applied it has nothing left to do.
  - A partition that loses contact: after a while, it asks the coordinator. If the coordinator has no record, the answer is "aborted", because a transaction is always written down before anyone is asked to prepare.
- A decision is only acted on once enough replicas have it. Otherwise a new Overseer that never saw it could decide the opposite.

### How it's tested

- Two database engines in one test, acting as two partitions.
- Failures injected before and after every saved record, in both the coordinator and a partition: a crash at each step, a request that never arrives, a reply that gets lost.
- Every case must end with the transfer entirely applied or entirely absent, and nothing left held.
- One of those tests failed on a slow Windows build machine. The transaction aborted cleanly instead of reaching the step the test meant to break. The guarantee held; the test's expectation was the bug, and it's fixed.

### What's next

- Wiring the transactions API to the coordinator, with the calling user's permissions checked in every partition.
- An end-to-end test over the network.
- Then cascading deletes across partitions, which turns 2.8.3's refusal into a real answer.

## Talking points

- 2.8.3 refuses something rather than doing it partly. Refusing clearly is a feature.
- 2.8.4: a security update the day the advisories came out, even though the code path isn't reachable as far as we know. Patch releases are cut from the last release, so unfinished work doesn't ship.
- 2.9's cross-partition commits: every step is written down before it's acted on, and every crash point is tested.

# HexDB 3.2.6 | The second failover

Source notes for the HexDB Podcast. Released December 28, 2026.

## Cold open

“The database says your transfer went through. A second server has a copy. You can unplug either one and the money is still there. Now plug the old server back in. Who gets to decide what happened?”

## The short version

HexDB 3.2.6 fixes a way a split lattice could lose a write it had already acknowledged. The rare part was the order in which the servers came back. To understand it, follow one transfer through two changes of leadership.

## Three servers and a receipt

Picture one partition of a HexDB lattice. It has three servers, A, B and C. HexDB calls the one accepting writes the Overseer. A has that job today.

1. **A goes offline.** B and C can still form a majority. They elect B.
2. **A transfer arrives.** B records it. C applies it. With `replication.min_acks = 1`, B can now tell the client the transfer succeeded. Keep that receipt in mind.
3. **B goes offline.** A comes back before it has caught up. Now A and C are the two available voters. C has the transfer. A has never seen it.

Pause here and ask the co-host which server should win.

Before 3.2.6, A could win. C could then follow A’s older history, giving up the only available copy of a transfer that two servers had already recorded. The receipt was perfectly genuine.

## Why the bigger number can lose

Every server tracks how far it has read through the record of changes. It’s tempting to elect whichever one has the biggest number. That works only if both servers are counting along the same history.

Imagine two editions of a book. “I’m on page 200” tells you very little if the other reader has an edition with a new ending.

In 3.2.6, a partition records a generation when a new Overseer takes over from another history. A replica saves the generation alongside its data and its position. A restarting server tells its peers which history it has before they vote.

Go back to A and C. C has applied the newer generation. It refuses to vote for A’s older one, so A can’t get a majority. C can lead and A can catch up. That one vote protects the receipt.

## What the release test put on the line

The release workflow ran two ten-minute transfer workloads. One moved money between accounts on different partitions while leaders failed. The second also moved slices of data between partitions.

| Workload | Transfers answered successfully | Failovers | Restore checks |
| --- | ---: | ---: | ---: |
| Transfers across partitions | 7,734 | 15 | 3 |
| Transfers while slices moved | 10,692 | 14 | 3 |

For the audio, use **18,426 successful responses, 29 failovers and six restores**. The useful question is what the test checked after the servers came back. Did the total balance stay the same? Was every transfer that got a success response still there? Did any transfer happen twice?

A balance check alone could miss two mistakes that cancel each other out. The test also followed the individual transfers. Both workloads passed, and the books balanced at all six restore points.

## The backup that stops a little early

Say you request a restore to 2 p.m. and the last record shipped by partition zero proves what happened only through 1:58. On a split lattice, HexDB can now search backward from 1:58 for a moment all partitions can reconstruct. The command tells you both the earlier bound and the point it chose. You might get 1:57.

That minute matters. Operators need to know which transactions to check against their receipts. Each partition still has to supply its exact position for that point. A single-partition restore still refuses a time beyond its proven history.

## Two more fixes worth a sentence each

- A background recovery task could finish a transaction while the live coordinator was still collecting document versions for the reply. Recovery now gives the coordinator time to finish and takes over if it exits.
- Hexes reuse HTTP connections for replication reports, votes and other peer requests. That takes pressure off outgoing TCP ports, especially when several hexes share one machine.

## For listeners upgrading

Upgrade replicas one at a time, wait for each to catch up, then upgrade the Overseer. Every voter in the partition needs the new generation check. Older replication records start at generation zero.

The default remains asynchronous. With `replication.min_acks = 0`, a server can acknowledge a write before another server has a copy. Losing that server can still lose the write. An upgrade can’t recover data lost in a previous failover.

## Closing question

“When you last tested failover, did you bring the old leader back and then switch off the new one?”

## Producer’s fact check

- A, B, C and the clock times are illustrations. The test counts come from the tagged release run. Keep them separate from the longer local rehearsals.
- The count is successful client responses. A transfer can also commit when its response never reaches the caller.
- [3.2.6 release and upgrade guidance](https://github.com/dreaminhex/hexdb/releases/tag/v3.2.6)
- [Release recovery run and evidence](https://github.com/dreaminhex/hexdb/actions/runs/52391289511)
- [Transfer and restore assertions at the release tag](https://github.com/dreaminhex/hexdb/blob/v3.2.6/hexdb_tests/tests/partition_soak.rs)

# What's New in HexDB 3.0: Partitioning, Finished

Source notes for a HexDB Podcast episode on 3.0. This is a major release with one theme: partitioning (splitting a lattice into groups of servers that each own part of the data) is complete and is no longer a preview.

The thread: 2.6 through 2.9 built partitioning a piece at a time, but two things kept it a preview. You could only split a lattice while it was empty, and a backup of a split lattice wasn't one consistent moment. 3.0 fixes both.

---

## The short version

- A lattice that's already full of data can grow: add servers, confirm a new partition, and data moves to it while the lattice keeps answering.
- Backups and point-in-time restores of a split lattice are exact across every partition.
- Partitioning is still off unless you turn it on. If you don't use it, 3.0 changes nothing for you and needs no configuration changes.

## Growing a live lattice

- **New servers wait to be invited.** Start a server with a label (`join_as`). It joins the lattice but holds no data and never becomes a leader. The dashboard and an email tell administrators that servers are waiting.
- **An administrator confirms.** Clicking Form partition turns the waiting servers into a new partition. It never happens on its own: adding capacity is a decision a person makes.
- **Data moves one slice at a time.** A lattice's data is divided into 64 slices. Moving one:
  - the new partition copies the slice, then follows every change to it;
  - when it's nearly caught up, the old partition pauses writes to that slice for a few seconds (the fence);
  - the copy catches up exactly, the partition map switches the slice's owner, and the old copy is deleted.
- **Writes during the fence wait instead of failing.** The server holds the write and sends it again once the slice has moved, so an app sees a slightly slower answer, not an error.
- **Rebalancing runs on its own.** After a partition forms, slices spread evenly. Administrators can pause it, undo a move, or remove a partition (its slices drain away first). They can also set an exact layout, and the lattice moves toward it and then holds it.
- **Retries stay safe.** A write sent with an idempotency key (a client's "I may send this twice" marker) still gets its first answer back if it's retried after its data moved.

## Backups you can trust on a split lattice

- **Cuts.** Every second, the lattice records a consistent point across all partitions: a write that spans partitions is either in all of them or in none.
- **Point-in-time restore** rebuilds every partition at one cut.
- **Backups** are taken at a cut, one part per partition, and the weekly restore drill checks every part.
- **A restored lattice starts quiet.** Data moves and backup shipping stay off until an administrator turns them back on, so a restored copy never interferes with the original.

## The hard part: the soak tests

- Two stress tests run for ten minutes each. Thousands of money transfers move between accounts in different partitions, and a leader server is killed every 20 seconds. One test also moves slices the whole time.
- Each test ends by restoring the lattice to several moments from the run. Every restored copy has to balance its books to the cent.
- They failed, repeatedly, and every failure was a real bug: restores that landed in the middle of a cross-partition write, a restored partition that couldn't finish starting, and a read that went to the wrong partition.
- The turning point was a rule instead of more timing fixes: a cut holds every step that depends on another partition's state. With that rule in place, both soaks passed, live and after every restore.

## Things to know when upgrading

- Lattices without partitioning: nothing to do.
- On split lattices that move slices, a document's version can look like "1.42" (move generation, then sequence) instead of 42, so an old version can never match by accident.
- One new error, `slice_moving`, for the rare write that's still fenced after 20 seconds. Nothing was written, so it's safe to send again.

## Still on the list from earlier releases

- Moving the playground and Atmosfall to the plain server image with per-machine settings on Fly.
- Private connectivity on Fly: a test with a real peer network, and its entry in the Enterprise catalog.
- Regular security re-checks of the container images at each release (next reviews: end of January and end of March 2027).
- ODBC: testing with Excel and Power BI on Windows, and a setup dialog for data sources.
- TypeScript 7 in the admin UI, once its lint tooling supports it.
- The Windows Package Manager (Winget) listing, after earlier submissions stalled in review.

## Coming in 3.1

- **3.1 is the integrations release.** A Slack notification rule and a HubSpot contacts importer ship together. A team connects their CRM, picks a few fields, previews the documents, and tells HexDB to post to a Slack channel when a new contact matches a condition.
- **File approvals.** An optional review step for uploaded files, like a pull request:
  - administrators pick reviewers by email and set how many approvals a file needs;
  - reviewers get an email or an in-app notice;
  - a file goes live, indexed and linkable, once it has enough approvals. With six reviewers invited and two approvals required, the second approval publishes it.
- Further out: 3.2 lets HexDB's assistant look things up in Jira and Confluence alongside your own data, under each user's own access. Asana, Zoom, Outlook and Gmail follow.

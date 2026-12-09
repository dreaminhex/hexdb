# What's New in HexDB 2.9.1: Two Races, Found and Fixed

Source notes for a short HexDB Podcast episode after 2.9.0. 2.9.1 is a patch release: two bug fixes, nothing else. It was cut from 2.9.0 itself, not from the main line, so none of the unfinished 3.0 work went out with it.

The thread: both bugs were timing races, rare and hard to reproduce, and both had been showing up as occasional test failures for a while before their causes were found.

---

## Fix 1: a lattice's first write or first delete could fail with a 500

- **What users saw.** Rarely, the very first write to a new tessellation, or the first delete in a lattice, answered 500 Internal Server Error. Trying again worked. Nothing was half-written; the request simply failed.
- **Why it happened.** Two things ran at the same moment:
  - Saving the catalog (HexDB's record of tessellations, which a first write or first delete updates) also writes an entry to a small journal used by point-in-time restore.
  - On a hex with no backup destination, or on a replica, the first point-in-time pass decides there's nothing to ship, stops journaling, and deletes the journal folder.
  - If the folder disappeared while an entry was being written into it, the save failed with "No such file or directory", and the write answered 500.
- **The fix.** One lock now covers both: writing a journal entry and stopping journaling can no longer overlap.
- **How it was found.** It had shown up in the test suite as a rare failure (TODO item 7a) for weeks. 2.8.0 shipped extra diagnostics that named which step of a commit failed, and the next failure said: none of them. The error came from outside the commit itself, which pointed to the catalog journal. A new test reproduces the race on Linux within two seconds without the lock and passes with it.
- **A note on an earlier workaround.** An interim patch had retried requests that answered 500. It was removed: retrying hid the error instead of fixing it.

## Fix 2: automatic AI tagging could pick up a file it shouldn't

- **What could happen.** With automatic AI tagging, files uploaded after you turn it on are tagged; earlier files are tagged only when you ask (catch-up). If tagging was switched on while an earlier file was still being processed, that file could be tagged automatically anyway.
- **Why.** File extraction finished its work first, then read the current tagging setting to decide what to queue. If the setting changed in between, the older file saw the new setting.
- **The fix.** Extraction now reads the automatic tagging and thumbnail settings when it starts, and goes by those.
- Small in impact (an extra tag, and an AI call the owner pays for), but it was another occasional test failure (TODO item 16), now explained and gone.

## Rolled out

- 2.9.1 is on the playground, on Atmosfall (the game that runs on HexDB in production) and on hxl-control (the control lattice behind HexDB Enterprise), and it's the version the website and installers point to.
- No configuration or data changes are needed to upgrade.

## Meanwhile, on the way to 3.0

- 3.0 is the release where partitioning (splitting a lattice into groups of servers that each own part of the data) stops being a preview. Two things were missing: exact backups across partitions, and growing a lattice that already holds data.
- The first is done on the main line, not released yet:
  - **Cuts:** every second, the lattice records a consistent point across all its partitions, where any write that spans partitions is either in every partition or in none.
  - **Point-in-time restore** rebuilds every partition at one cut.
  - **Lattice backups** of a split lattice are taken at a cut, one part per partition, and the weekly restore drill checks that every part is there.
- A ten-minute stress test (thousands of money transfers between partitions, with an Overseer killed every 20 seconds) now ends by restoring the lattice to three points in the run. Every restored copy balanced its books.
- Writing that test found two real problems, both fixed before release:
  - A restored partition with one server couldn't elect itself leader when the original had three, because elections need a majority of the servers the partition map lists. A restore now rewrites the map to list the servers being restored.
  - A server killed just before uploading its last few seconds of history left the latest consistent points impossible to restore exactly. A restore now falls back to the newest point every partition did upload, and says which ones it skipped.
- Next: growing a live lattice. New servers join, an administrator confirms a new partition, and data moves to it one slice at a time while the lattice keeps running. Then "preview" comes off, and that's 3.0.

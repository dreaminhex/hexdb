# Verified recovery (2.8, step 8)

Status: design, 2026-12-03. A backup nobody has restored is a hope, not a backup. HexDB checks what it ships and what it copies, but nothing today proves that a backup folder or a point-in-time history actually comes back as a working lattice with the data in it. This adds a verify command and a scheduled restore drill that does exactly that, and alerts when one doesn't restore.

## What exists

- **Backups** (`engine::backup`): a consistent copy of the data folder at one sequence number, SSTables hard-linked, WAL segments and metadata copied, packs linked or copied, `backup.json` describing it. Restoring is starting a hex on the folder.
- **Point-in-time restore** (`restore.rs`, `hexdb restore`): rebuilds a folder from a shipped history, checking every file against the sealed base index, the segment chain and the proven moment, in a staging folder renamed into place only when everything checked out.
- Startup recovery verifies every SSTable index chunk and refuses records it can't decrypt.

What's missing is the last step: opening the result and reading it.

## The check

One function, `verify_restored(folder, keys, expect) -> VerifyReport`, used by the command and the drill:

1. **Work on a copy, never the original.** Recovery writes (it replays the WAL, flushes, may compact, gives the catalog a new history ID). For a backup, the check builds a scratch folder beside it: SSTables and sealed packs hard-linked (immutable, so a link costs nothing and compaction in the copy only removes the link), everything else copied. A point-in-time restore already produces a fresh folder, which is the scratch folder.
2. **Open it as an engine, offline.** `HexDBEngine::open` with a config whose storage path is the scratch folder, no network, no shipping, no schedules, triggers, plugins or email, the lattice's own keys. This runs the real recovery path, the same code a restore runs in anger.
3. **Read everything.** For every tessellation: every document read through the normal read path (decrypt, fragment hashes, parse), counted; every index rebuilt from the documents and compared to the loaded one; for files tessellations, every chunk a file references is present and its hash matches.
4. **Compare with what it should hold.**
   - Backups: each backup gets `contents.hxe`, sealed with the lattice's key (the paths carry tessellation names, and `backup.json` stays free of names): every file it wrote and its length. Every listed file must be there at that length, nothing the backup didn't write may sit among its data files, and recovery must reach exactly the backup's `sequence`. Corruption inside a file is caught by reading: SSTable chunks carry checksums and every record is authenticated encryption. Backups made before 2.8 have no list: the report says that comparison was skipped.
   - Point-in-time histories: `restore` already checks every file against the sealed base index (length and SHA-256) and the segment chain; the check adds that recovery reaches the chain's last sequence (or the cut point) and that everything reads.
   - Why not document counts: counting takes the state lock the backup holds while it fixes its sequence (blocking every write for a scan of all keys), and documents with a TTL expire between the backup and the check, so counts drift for good reasons. The report still lists counts per tessellation, for the reader.
5. **Clean up.** The scratch folder is deleted whatever the outcome. The report keeps timings, counts per tessellation, and the first errors (at most 20, with tessellation and document ID, never document contents).

## The command

`hexdb verify-backup <folder>` for a backup folder, and `hexdb restore ... --verify` (restore, then check the result in place, keeping it) or `hexdb restore ... --check` (into a temporary folder, check, delete) for a history. Exit code 0 only when everything matched. The keys come from the config, as for `hexdb restore`.

## The drill

- **What and when.** `backup.drill.every_days` (default 7; 0 turns it off). Each drill checks the newest backup in `storage.backup_path`, if there is one, and the point-in-time history at its latest proven moment, if shipping is configured.
- **Where.** Backups live in each hex's own `storage.backup_path`, so each hex that holds backups drills its newest one itself (built 2026-12-03; the first idea, a hex the Overseer picks, can't reach another hex's backup folder). The check runs as a child process of the hex's own binary (`--hexdb-verify-backup`), at low priority, with the hex's configuration on a pipe: an engine keeps process-wide state, so a second engine must not share the serving hex's process, and a crash in the check can't stop the hex. The point-in-time history drill, which downloads from the store, still needs one chosen hex: a Replicant first, then a Harvester, the Overseer only alone.
- **Disk.** Before starting, the hex checks free space: a backup drill needs the size of the non-SSTable files (SSTables are linked); a history drill needs the history's size. Below that plus 10% headroom it doesn't start, records `backup.drill_skipped` with the reason, and the dashboard says so. A skipped drill is not a failed one, but three skipped in a row alert like a failure, because an unverifiable backup is the thing this is here to catch.
- **Cost.** A history drill downloads the whole history from the store each time. The user decided (2026-12-03): off by default, opt-in with `backup.drill.history`, and a warning in the UI (the Configuration page and the dashboard card) while it's on.
- **Outcome.** Audited as `backup.verified` or `backup.verify_failed` with the report. A failure alerts through the alert channels and emails administrators (as the security review does), naming what failed. The dashboard's Backups card shows the last drill: when, what, and the result.
- **API.** `GET /backups/drill` (last report, next run) and `POST /backups/drill` (run now), for administrators and the `maintenance` permission.

## Not in this step

- Restoring onto a separate machine (a drill runs on a hex of the lattice). Customers who want that run `hexdb verify-backup` there.
- Comparing the point-in-time WAL tail document by document: it would need the live hex's counts at an arbitrary past sequence.

## Order of work

1. `contents.hxe` in every backup.
2. `verify_restored` and `hexdb verify-backup`, `hexdb restore --verify/--check`, with tests that corrupt a backup (a flipped byte in an SSTable, a missing pack, a removed WAL segment, a missing document) and see each caught.
3. The drill: scheduling on the Overseer, running on the chosen hex, disk check, audit, alerts, email.
4. The dashboard card and the Configuration entry; MANUAL.md.

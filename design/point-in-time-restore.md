# Design: point-in-time restore

Status: accepted for 2.7 (the user's decisions 2026-11-23: any S3-compatible store, encrypted before upload, 7-day default retention).

## Why

`POST /backup` writes a consistent copy to a folder, at the moment it runs. A lattice that loses its data between backups loses everything since the last one, and a backup on the same machines doesn't survive losing them. Point-in-time restore keeps a continuous copy off the lattice, in an S3-compatible store, from which the lattice can be rebuilt as it was at any moment within the retention window.

## What is shipped

Everything shipped is already encrypted with the lattice's storage key (WAL records, SSTables, metadata), or sealed before upload (file chunks). The store never sees a document, a name or a key.

1. **Base backups.** A lattice backup (`engine.backup`, scope `lattice`, so on a hex that holds everything) every `backup.continuous.base_hours` (24), uploaded file by file under `<prefix>/history/<history id>/base/<sequence>/`, with its `backup.json` manifest last, without its file content (shipped as packs, below). A base is usable once its manifest is there.
2. **WAL segments.** Every closed segment, under `<prefix>/history/<history id>/wal/<first sequence>.wal`, as soon as it's closed. The Overseer rotates the WAL when the open segment has records older than `backup.continuous.max_lag_seconds` (60), so at most about a minute of acknowledged writes isn't off the lattice yet. Segments are immutable once closed, so an upload is never repeated with other contents.
3. **File content, as pack files.** File chunks live in append-only pack files, one series per vertex; a pack is sealed at 256 MB and never changes again. Each pass uploads every sealed pack once (`<prefix>/history/<history id>/packs/vertex-<n>/<pack>`) and, of the open pack, the bytes appended since the last pass (`.../<pack>.<offset>`), after syncing the store. Packs go up before the WAL segments of the same pass, and a chunk is durable before the commit that refers to it, so every shipped segment's chunks are already shipped. The bytes are the pack's own: fragments encrypted with the content key, Reed-Solomon coded. (Chunks can't be tracked one by one across restarts: the store's generation counter lives in memory.)

A small `<prefix>/history/<history id>/state.hxe` (sealed with the storage key) records the newest uploaded segment and base, so a new Overseer continues where the last one stopped; it's also rebuilt from a listing if missing.

## Who ships

The Overseer, in a background task at low priority (like flushing). After a failover the new Overseer reads the state and uploads what's missing: segments it holds that aren't in the store (a new Overseer starts its own history, with its own segment numbers under `<prefix>/history/<history id>/`, so two Overseers never write the same names), and a base backup at once, since its history is new.

Uploads use any S3-compatible API (AWS S3, Cloudflare R2, Backblaze B2, MinIO, Tigris, Google Cloud Storage's interoperability API): PUT, GET, ListObjectsV2 and DELETE, signed with AWS Signature Version 4. HexDB implements SigV4 itself on the hashing and HTTP libraries it already has (the common Rust object-store crates bring back chrono, which 2.6 removed).

## Configuration

Lattice configuration (encrypted, versioned, audited; secrets write-only):

| Key | Default | Meaning |
| --- | --- | --- |
| `backup.continuous.enabled` | false | Ship to the store |
| `backup.continuous.endpoint` | empty | e.g. `https://s3.us-east-1.amazonaws.com`, `https://<account>.r2.cloudflarestorage.com` |
| `backup.continuous.bucket`, `prefix`, `region` | empty, the lattice's name, `us-east-1` | Where |
| `backup.continuous.access_key_id`, `secret_access_key` | empty | Credentials (secret) |
| `backup.continuous.retention_days` | 7 | How far back a restore can go |
| `backup.continuous.base_hours` | 24 | How often a base backup is taken |
| `backup.continuous.max_lag_seconds` | 60 | Most acknowledged writes may wait before they're shipped |

`GET /backups/continuous` (the `maintenance` permission) reports the newest shipped segment and its time, the oldest moment a restore can reach, the last base, the lag, and the last error. The dashboard shows the lag; it raises an alert when shipping has failed for 10 minutes.

## Restore

`hexdb restore --from <endpoint/bucket/prefix> --until <RFC 3339 time> --to <empty folder>` (credentials from the environment, the storage key from the configuration as for any restore):

1. Lists the bases and picks the newest whose sequence's time is at or before `--until`.
2. Downloads it, then every segment after it, in order, up to the first record later than `--until`. That segment is cut after the last record at or before it: a record is one commit, so a transaction is never cut in half.
3. Downloads every pack shipped in that history: a sealed one whole, an open one by joining its pieces in offset order (a gap is an error). Chunks written after `--until` come along unused; garbage collection removes them.
4. Writes a fresh catalog history ID (as any restore does), so replicas and plugins treat it as a new history.

The folder then starts as a hex, as a restored backup does today. `--until` defaults to the newest moment available.

## Retention

The Overseer deletes bases older than the retention window, except the newest one older than it (a restore at the window's start needs it), and the segments only deleted bases needed. A pack's objects are deleted once the pack itself was deleted on the lattice (garbage collection) before the oldest kept base: no restore point can need it then, since its live chunks had moved to packs shipped since. Histories of earlier Overseers are deleted whole once nothing in them is newer than the window. Deleting is the last step of a pass, after uploads.

While shipping is on, the Overseer keeps every WAL segment it hasn't shipped: retired segments go to the archive even with `storage.change_history_hours = 0`, and the archive's age and size limits never remove one that isn't in the store yet.

## 2.7.1: what the 2.7.0 review changed

The 2.7.0 engineering review (2026-12-01) showed that a restore could succeed and still be wrong: catalog changes after the base were lost, a changed destination advertised a base it didn't hold, a new base could skip segments an older base needed, a file's bytes could ship after its metadata, and the restore trusted whatever the store listed. 2.7.1 makes every shipped range provable and every restore check it.

**One boundary per pass.** A pass now runs in this order: (1) rotate the WAL if records wait (or note that the open segment is empty), which fixes the pass's boundary `B`, the time up to which every commit is in a closed segment; (2) snapshot the packs and ship them, so every chunk a closed segment refers to is off the host (a chunk is durable before its commit); (3) ship the catalog journal; (4) ship the closed segments; (5) take a base if one is due; (6) prune, every 15 minutes or after a base, not every pass. Only after (1)-(4) succeed does the state's `proven_until` become `B`. A base no longer moves the segment cursor past segments that aren't shipped yet: an older base still needs them (only the first base of a destination may skip what came before it). Packs aren't swept on the shipping hex until they're shipped.

**The catalog journal.** Index definitions, schemas, quotas, kinds and drops live in the catalog, not the WAL. While a hex ships, every catalog save also writes a sealed copy to `catalog-journal/<time>-<n>.hxe` in the data folder; a pass ships those to `.../catalog/` and deletes the local copies. A base records when it captured its catalog (`catalog_at`). A restore to `T` replaces the base's catalog with the newest journal entry at or after `catalog_at` and at or before `T`, so a drop removes the tessellation (its SSTables are purged and its earlier WAL records skipped as after a crash), and an index or files tessellation created after the base is there. (Catalog changes stay out of the WAL: a record takes a sequence number, which replication and the change feed count on.)

**Chained segments.** A segment is shipped as `wal/<first seq>.<previous first seq>.<bytes>.wal`. The state names the newest (`wal_head`). A restore walks the chain from the head back to the base: a missing segment, one of the wrong length or one that doesn't parse to its end is an error, not a shorter restore. (Sequence numbers can't prove contiguity: a drop takes one without a record.)

**Proven coverage.** `proven_until` is the time through which the history is complete, idle periods included (an empty open segment proves "nothing more up to now"). `GET /backups/continuous` reports it. `hexdb restore` without `--until` restores to it; an explicit `--until` later than the chosen history's `proven_until` is refused, naming the latest moment that can be restored.

**The destination owns its state.** The state is cached per (endpoint, bucket, prefix, history). A pass to a destination it has no state for loads that destination's state and checks it against a listing (bases without their index, packs without their objects are dropped and shipped again); with none, it starts fresh: a full base and every pack. The status shows a destination's range only after a pass to it succeeded.

**Sealed base index.** Base files go up as `base/<seq>/<n>` (opaque), then `base/<seq>/index.hxe`, sealed, listing each file's relative path, object, length and SHA-256 (the backup manifest is one of them). The store no longer sees tessellation names or the manifest's hex ID and role.

**Restore.** Builds in `<to>.restoring-<id>` beside the target: every name is checked (relative, no `..`, no root or drive, only the expected shapes: index paths, `vertex-<n>/<pack>`), every file is created new, every length and hash checked against the index or the state; the folder is renamed to `<to>` only when everything checked out. Histories shipped by 2.7.0 (no index, no chain, no journal) still restore, with the old checks and a warning that catalog changes after their base aren't recoverable.

**Split lattices.** Each partition's Overseer ships its partition under `<prefix>/partition-<n>`, with `scope=hex` bases (refused while file chunks are missing). The status says why shipping waits (a replica, rebuilding, chunks missing).

**Replicas.** Only the shipping hex keeps unshipped segments in its archive; replicas prune by their own limits.

## Testing

- SigV4 against AWS's published test vectors.
- Against MinIO in Docker (CI): ship, write, fail over mid-shipping, restore to several moments, and compare documents and file contents with what the lattice held at each moment.
- Cutting: a restore at a time inside a transaction's record includes it or not, never half.

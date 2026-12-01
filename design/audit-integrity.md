# Audit integrity, access log and daily digest (2.7.2)

Status: design, 2026-12-01. Decisions by the user: 2.7.2; a 30-day minimum audit retention; the AI security review alerts on tampering; a daily activity email; where clients come from (IP to location) and what they use (browser data), kept 30 days.

## The problem

The audit trail (`_audit`, see `hexdb_core/src/audit.rs`) is a system tessellation: the API refuses to write or delete it, even for administrators. But nothing shows when entries are missing or changed:

- Someone with root on the Overseer and the storage key can delete or edit entries at the storage level; the change replicates and leaves no trace.
- An administrator can lower `security.audit_retention_days` so what they do next expires quickly (the change is audited, and expires the same way).
- A restore (a backup, or point-in-time) rewinds the audit trail with the data.
- Every copy is inside the lattice, so whoever controls the lattice controls every copy.

No design stops someone with full control of every hex from turning auditing off from now on. The goal is that they can't do it quietly, and can't remove or change what was already recorded without it being detected.

Why not a blockchain: its value is consensus among parties who don't trust each other. A lattice's hexes all belong to one operator, so a private chain adds cost without adding a witness. A hash chain gives the tamper evidence, and a write-once copy outside the lattice gives the witness.

## 1. Hash chain

Every stored event gets three fields, set by the hex that stores it (the Overseer, or on a split lattice each hex for its own events, since `_audit` is in `HEX_WRITTEN_TESSELLATIONS`):

- `chain`: the chain ID (a ULID, new each time a hex starts storing events: at start, and after every role change, so after a failover, a restore or a split too);
- `seq`: 1, 2, 3... within the chain;
- `prev`: SHA-256 of the previous event's canonical bytes (sorted keys, no whitespace; the event without `hash`), and `hash` of its own.

Events are appended under one lock, in order. The chain head (chain, seq, hash) is kept in memory and in the catalog.

A new Overseer starts a new chain whose first event, `audit.chain_started`, names the previous chain and the last event of it this hex has (its seq and hash). Events the old Overseer stored but didn't replicate before it failed show up as the old chain's head not being where the new one says it continued: a gap that's reported, not hidden. The same for a restore (`audit.chain_started` with `restored_from`) and a split.

Expiry removes events from the start of a chain. Verification starts at the oldest event still there; a checkpoint (section 2) records each chain's oldest kept seq, so expiry is told apart from deletion.

**Verify.** `hexdb audit verify` (CLI, on a data folder or against a hex) and `GET /audit/verify` (administrators): walks every chain, recomputes each hash, and reports chains, events, the first break (a changed event, a missing seq, a link that doesn't match) and gaps between chains. The hex that stores events verifies the whole trail every hour (built in 2.7.2 step 1; a check of only the newest events in between can come later if trails get large).

## 2. A write-once copy outside the lattice

`security.audit_archive.*` in the lattice configuration: an S3-compatible endpoint, bucket, prefix and credentials (the same client as point-in-time restore, `hexdb_core/src/objstore.rs`). Every 5 minutes the hex that stores events ships:

- `audit/<chain>/<first seq>-<last seq>.hxe`: the new events, sealed with the storage key (the store sees sizes and timing, not contents);
- `audit/<chain>/checkpoints/<seq>.json`: plaintext and signed with the lattice key: chain, seq, hash, time, oldest kept seq. Plaintext so the copy can be checked without the storage key.

The bucket must have Object Lock in compliance mode with a default retention of at least the audit retention: once written, an object can't be deleted or overwritten by anyone, the bucket owner included, until its retention ends (AWS S3, Backblaze B2, Wasabi and MinIO support it; R2 has bucket locks). The archive checks this at start (`GetObjectLockConfiguration`) and refuses a bucket without it. Shipping that fails for 10 minutes alerts administrators on every channel and is audited, as for point-in-time restore.

`hexdb audit verify --archive` checks the lattice's trail against the archive: every archived event must be in the lattice unchanged, or expired by retention. One that isn't was deleted or changed after it was shipped.

Decided 2026-12-01: optional on self-hosted lattices, with a warning on the dashboard while it's off; on by default for HexDB Enterprise lattices. The customer always brings the bucket: HexDB and the hosting service never create or manage one.

**Choosing it.** The same picker in two places: the Enterprise setup on hexdb.app (a step of creating a lattice, before it's provisioned), and the admin UI's Configuration page (self-hosted, and to change it later). It offers:

- **AWS S3** (the default, and recommended: Object Lock in compliance mode is its reference implementation, assessed for SEC 17a-4, in every region);
- **Backblaze B2** (compliance-mode Object Lock, assessed the same way, cheaper);
- **Wasabi** (compliance mode, no egress fees);
- **Another S3-compatible store** (MinIO and others), for those who run their own;
- **None.** Chosen only after a warning that says what it means: the audit trail still shows that entries were removed or changed (the hash chain), but someone who controls the lattice can delete the whole trail, chain included, and nothing outside the lattice keeps a copy. Enterprise setup asks for a second confirmation, and the dashboard keeps the warning while it's off.

For the selected provider the picker shows a link to that provider's own guide to creating a bucket with Object Lock in compliance mode (the URLs are checked when this is built), and the minimal credentials to make: put objects and set their retention under the prefix, read the bucket's Object Lock configuration; no list, read or delete, so the lattice's own administrators can't reach the archive. The fields: bucket URL (or endpoint and bucket), region, access key ID and secret (write-only, like every secret in the configuration). Saving checks the bucket (Object Lock on, compliance mode, a default retention of at least the audit retention, a test object written) and says what's wrong if anything is.

`hexdb audit verify --archive` reads the archive with read credentials the customer supplies at the time; the lattice never holds those.

## 3. Retention floor

`security.audit_retention_days`: at least 30 (0 still keeps events forever). A lower value in a configuration is raised to 30 with a warning at start; setting it lower through the API is refused. Lowering it at all is audited and alerts administrators on every channel (raising it isn't).

## 4. Tampering is noticed at once, and by the AI review

Deterministic, not left to the AI: a broken chain, a gap, an archive mismatch, archive shipping failing for 10 minutes, auditing failing to store an event, or the retention being lowered sends a critical alert at once (email and every alert channel) and is audited (`audit.tampered`, `audit.gap`, `audit.archive_failing`, ...).

The security review (`hexdb_core/src/review.rs`) gets the integrity status in its summary: chains in the window, verification results, gaps, archive state, retention changes, and any window with no events at all where there should be some (an Overseer that stored nothing for hours while serving requests). Its instructions tell it that any of these is at least high severity.

## 5. Access log: where clients come from and what they use

A new system tessellation, `_access`, kept 30 days (`security.access_log_days`, 30, at most 90), replicated like `_audit` and written the same way (on a split lattice, per hex). One entry per sign-in (success or failure), per API key's first use from a new address each day, and per session's first request from a new address:

- `ip`, and its location: `country`, `region`, `city`, `latitude`, `longitude` (rounded to 0.1 degree), `asn` and `org` (the network: an ISP, a cloud provider, a VPN);
- the browser: the raw `User-Agent`, and parsed `browser`, `browser_version`, `os`, `os_version`, `device` (desktop, mobile, tablet, bot); `Sec-CH-UA`, `Sec-CH-UA-Platform`, `Sec-CH-UA-Mobile` and their full-version forms (the admin UI's responses ask for them with `Accept-CH`); `Accept-Language`; `Origin` and `Referer`;
- from the admin UI at sign-in: time zone, screen size and pixel ratio, language list, and whether cookies and storage are available. No canvas, font or audio fingerprinting: that identifies people across sites, which isn't what a database's access log is for;
- `login`, `auth` (password, MFA, OAuth, API key, session), the outcome and the audit event's ID.

Audit events keep `client` (the address) and gain `country`, so the trail itself shows where without the access log.

**IP to location** runs on the hex, against a local database, so no third party sees the addresses: DB-IP's free "IP to City Lite" and "IP to ASN Lite" databases (CC BY 4.0, MaxMind's `.mmdb` format, read with the `maxminddb` crate). A hex downloads them monthly from db-ip.com (`geoip.update = true`), or reads files given in `geoip.city_database` and `geoip.asn_database` (for hexes without internet access; MaxMind GeoLite2 files work too). Private and loopback addresses are marked `local`. The manual credits DB-IP as the licence asks.

The admin UI gets an Access page: sign-ins on a world map and in a table, filterable by user, country, network and browser, with new countries, networks and devices for each user marked.

Privacy: addresses, locations and browser details are personal data. The manual says what's collected and for how long, and `security.access_log_days` can be shortened to 7.

## 6. Daily activity email

`security.digest.enabled`, `security.digest.hour` (UTC, default 7) and `security.digest.recipients` (empty: every administrator with an email address), sent with the lattice's outbound email (`email.smtp_url`, `email.from`). It covers the last 24 hours, from the audit trail, the access log and the query statistics:

- sign-ins: each user's successes and failures, with addresses, locations, networks and browsers, new ones marked;
- failed sign-ins by address, lockouts, MFA and password changes;
- administrative changes: users, roles, API keys, configuration, tessellations, indexes, schemas, plugins;
- deletes: documents and files deleted by user and tessellation, cascades, restores from the trash;
- reads: queries and counts per tessellation, from the query statistics (counts and the slowest shapes, not the queries' values);
- audit integrity: chain verification, the archive's state, retention;
- the latest security review's severity, with a link.

Short and plain text with an HTML version, one email per lattice. It's audited as `security.digest`. The security review stays separate: it runs on its own interval and emails only at its notification severity.

## Order of work

1. Hash chain: fields, canonical form, append under one lock, chain per history, `audit.chain_started`, verify (CLI and API), periodic verification, alerts.
2. Retention floor and the alert on lowering it.
3. Archive: configuration, Object Lock check, shipping, checkpoints, `verify --archive`, alerts.
4. IP to location: DB-IP databases, monthly download, lookups, `country` on audit events.
5. Access log: `_access`, headers and client hints, the admin UI's sign-in details, retention, the Access page.
6. Integrity and access in the security review's summary and instructions.
7. Daily digest.
8. Manual, release 2.7.2, roll out; set up email (Resend over SMTP) and the digest on the playground.

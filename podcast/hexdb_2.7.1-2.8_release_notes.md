# What's New in HexDB 2.7.1 to 2.8: Backups You Can Prove, an Audit Trail No One Can Rewrite, and Updates From the Admin UI

Source notes for episode 19 of The HexDB Podcast. The previous release episode (18) covered 2.5 through 2.7.0, ending with whole-lattice point-in-time restore. This one picks up from there. Three releases have shipped since then: 2.7.1, 2.7.2 and 2.7.3. The work on 2.8 is well along and not yet released.

The thread running through all of it: a database is only as good as your ability to get your data back, and to trust what it tells you about who did what.

---

## 2.7.1: point-in-time restore, reviewed and hardened

After 2.7.0 shipped, the release got a full engineering review. 2.7.1 fixes every finding, and most of them are about one question: when you restore, do you get back exactly what you had?

- **Catalog changes now come back too.** In 2.7.0, documents were restored to the chosen moment, but changes to definitions after the last base backup could be missed. Those are new tessellations, new indexes and schema changes. Now every catalog change is journaled and shipped, and a restore applies the right one for its moment.
- **Proven coverage.** The shipper now records the latest moment it can actually prove is complete in the store. If you ask for a moment past that, the restore refuses, instead of quietly bringing back less than you asked for.
- **A chain you can't break silently.** Each shipped piece of the write-ahead log is named after the one before it and its own length. A missing piece is detected, not skipped.
- **Every restore is checked on the way back.** Each base backup has a sealed index with every file's length and SHA-256. A restore checks it, walks the whole chain, and writes into a staging folder. It only moves the result into place when everything checks out.
- **Other fixes from the review:**
  - The partitioning preview got safer rules: a split lattice can change membership but not slice ownership, and unique indexes and splits exclude each other.
  - Queue batches over 100 receipts are refused instead of half-applied.
  - A hex whose customer-managed key is revoked stops serving immediately.
  - New hexes joining a lattice get the managed key rather than a plain one.

## 2.7.2: an audit trail no one can quietly change

The goal for 2.7.2 was simple to say and hard to do. Nobody should be able to edit history without it showing. That includes an administrator, and it includes someone with root on every machine.

- **A hash chain.** Every audit event carries the hash of the one before it. Delete, edit or reorder an event, even directly in storage with the key, and the chain breaks at that exact spot. HexDB checks the whole trail every hour and alerts every channel at once if it finds a break.
- **A write-once archive you own.** Every five minutes, new events go to your own bucket with Object Lock in compliance mode. That can be AWS S3 (recommended), Backblaze B2, Wasabi, or another S3-compatible store. Once written, no one can delete or change them, not even the bucket's owner. HexDB's credentials can only add, so the lattice can't touch its own archive either. HexDB never creates the bucket; you bring it.
- **A 30-day floor on audit retention**, and an alert to administrators whenever anyone lowers it.
- **Where people sign in from.** A new access log records each sign-in and each new address. It includes country, city, network (ISP, cloud or VPN), and browser and device. The Access page shows it on a world map. The location lookups run on the hex itself, against databases downloaded monthly, so no third party sees your users' addresses.
- **A daily digest email** for administrators. It opens with the audit trail's integrity in a green, amber or red banner, then the day's sign-ins, failures, admin changes, deletes and reads.
- **Branded emails.** Every email HexDB sends is now proper HTML in HexDB's colors, built to render well in Gmail and Outlook.
- **Docker images with no known vulnerabilities.** Both images moved from Debian to Wolfi. The full image went from 577 known vulnerabilities to zero, and the slim image from 224 to zero. None of the old ones had fixes available on Debian.

## 2.7.3: every setting in one place, and signed releases

- **The Configuration page shows every setting**, in named groups, with a search box and jump links. Before this, some settings existed but had nowhere to be changed in the UI.
- **Releases are signed.** Each release's checksums and a new release.json are signed with HexDB's Ed25519 release key, using minisign. SECURITY.md has the public key and the steps to verify a download.

## Coming in 2.8: updates from the admin UI

Keeping a database up to date shouldn't mean a runbook. In 2.8, administrators get an email when a new release is out, once per version. It has the release notes and a button to a new Updates page.

- **The Updates page** shows the release, every hex's version, and how each hex will be moved. One Update button runs a rolling update, one hex at a time, and shows its progress.
- **Hexes that can update themselves do.** That covers systemd, the Windows service, and HexDB's own supervisor. Each one keeps the previous binaries and rolls itself back if it isn't healthy within five minutes. It verifies the release signature before replacing anything.
- **Docker and Kubernetes** hexes get the exact command to run, and the rollout pauses until they're moved.
- **Emergency releases.** If a release is signed and marked as an emergency, administrators get an email, and after 30 minutes the lattice patches itself. It's on by default, and you can turn it off. Ordinary releases never install on their own.

## Coming in 2.8: backups you can prove

A backup you've never restored is a hope, not a backup. 2.8 makes the proof routine.

- **Every backup carries a sealed list of its files** and their exact sizes.
- **`hexdb verify-backup`** checks a backup without touching the lattice. It checks every file against that list, opens a scratch copy the way a restore would, and reads every document and every chunk of file content back. **`hexdb restore --check`** does the same for a restore you just ran.
- **The restore drill.** Each hex proves its newest backup on a schedule, every seven days by default. It runs in a separate, low-priority process. A failure alerts administrators as critical. The dashboard shows when the last drill ran, what it found, and a Run now button.
- **The history drill**, for point-in-time restore. It rebuilds the lattice's latest moment from the object store and reads it all back. It's off by default, because reading a whole lattice back from a cloud bucket costs real money in transfer fees. The admin UI says so plainly before you turn it on.
- **Found by testing:** while building this, the test suite caught a case where the newest-moment restore failed. It happened right after a restored lattice started shipping again under the same prefix: a new history's first pass recorded its proven moment just before its own first base. The restore refused rather than bring back the wrong data, and the fix is in.

## Still to come in 2.8

- Cloud workload identity: AWS IAM roles and Azure managed identity instead of long-lived keys.
- Query execution diagnostics in the admin UI.
- The next stages of partitioning, toward taking it out of preview.

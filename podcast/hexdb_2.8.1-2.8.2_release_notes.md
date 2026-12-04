# What's New in HexDB 2.8.1 and 2.8.2: What a Real AWS Bucket Taught Us

Source notes for the HexDB Podcast episode after the 2.8.0 release episode. 2.8.0 shipped verified recovery, cloud workload identity and EXPLAIN ANALYZE. Within a day, two small releases followed. Neither adds a big feature; both came from turning on point-in-time restore and the audit archive on the public playground, with a real AWS S3 bucket, for the first time.

The thread: a backup feature isn't done until it has worked against the storage your users actually use, not just the one in your test suite.

---

## The story: the playground meets AWS

The HexDB playground is the public demo lattice, five hexes on Fly.io in five regions. On 2.8.0 we pointed it at a new AWS S3 bucket in US East (Ohio) to test point-in-time restore for real, and then at a second bucket, with Object Lock, for the tamper-proof audit archive.

Both failed, for two different reasons, and both were invisible in testing.

## 2.8.1: two fixes for shipping to S3

### AWS refused every upload

- HexDB sends a `Content-MD5` header with each upload. Buckets with Object Lock, which the audit archive requires, insist on it.
- AWS signs requests with Signature Version 4, and HexDB signed every header except that one.
- AWS S3 checks that every header it relies on is signed, and refused each upload with "There were headers present in the request which were not signed".
- HexDB's tests used an S3-compatible store (RustFS) that doesn't make that check, so every test passed.
- The effect: point-in-time shipping and the audit archive couldn't write to AWS S3 at all. The audit archive had been affected since 2.7.2. Other providers that check signatures strictly would refuse them too; Backblaze B2 and Wasabi haven't been tested against directly.
- Nothing was lost. Every upload was refused, and the status showed the error.
- The fix: the header is now signed.

### The Docker image couldn't create its backup folder

- Point-in-time restore builds each base backup in a local folder first, then uploads it.
- That folder defaults to `/var/lib/backups`, next to the data volume at `/var/lib/hexdb`.
- HexDB runs as the unprivileged `hexdb` user in the Docker image, and that user couldn't create the folder. Shipping failed with "Permission denied" on every Docker hex that hadn't set `storage.backup_path`.
- The fix: the image now creates the folder, owned by `hexdb`. On 2.8.0, setting `storage.backup_path` to a writable folder outside the data folder works around it.

### The result

With 2.8.1 on the playground, the first base backup, 1.95 GB, reached the bucket in about two minutes, and the first full pass finished shortly after. The audit archive started writing to its Object Lock bucket a minute later, in compliance mode with 90-day retention.

## 2.8.2: being able to see what's going on

Both problems were harder to diagnose than they should have been, and 2.8.2 fixes that.

### The first pass shows its progress

- A lattice's first pass ships a whole base backup, which takes minutes for a few gigabytes.
- Until that pass finished, the status showed nothing at all: no base, no error, no progress. It looked broken while it was working.
- The dashboard now says the first pass is running, since when, and which step it's on: base backup, file content, changes, or retention.
- `GET /backups/continuous` has the same in a new `in_progress` field.

### Error messages stay until you close them

- An error message in the admin UI used to disappear after a few seconds, often before anyone could read it.
- It happened while setting up the audit archive: the bucket check failed and the reason was gone before it could be read. That's exactly the moment you need it.
- Errors now stay up until you close them. Other messages still go away on their own.

### Tested against AWS S3 itself

- The fix for the real problem: HexDB's test suite now includes a test against a real AWS S3 bucket, not just an S3-compatible store.
- It uploads, downloads, lists and deletes an object. The upload is 200 KB of binary data under a key with spaces in it, which needs encoding.
- It runs in CI on every change. Its first run against AWS took just over a second and passed.
- The lesson: an S3-compatible store is good for fast, free tests, but "compatible" doesn't mean "checks the same things".

## Practical notes for listeners setting this up

- **Point-in-time restore needs one bucket.** No Object Lock and no versioning; HexDB deletes what's past retention itself. Give its keys put, get, list and delete on that bucket.
- **The audit archive needs a different bucket, with Object Lock.** Object Lock can only be turned on when a bucket is created. Set a default retention in compliance mode at least as long as the lattice's audit retention; HexDB checks this and refuses a shorter one. Its keys should only put objects and read the Object Lock configuration, so the lattice can't touch its own archive.
- **Keep the two sets of keys separate.** The backup keys need to read and delete. The archive keys must not.
- **What it costs.** For a small lattice like the playground, a rough estimate is a few dollars a month. The things that can cost more:
  - Downloads, at about $0.09 per GB out of AWS. A restore pays it once.
  - The opt-in history drill, which downloads everything on a schedule. That's why it's off by default.
  - Versioning left on for the backup bucket, which keeps every deleted object forever.
- **Two cheap safeguards:** a lifecycle rule that cleans up incomplete multipart uploads, and an AWS budget alert.

## Upgrading

- 2.8.1 and 2.8.2 have no configuration changes and no data format changes.
- A lattice on 2.8.0 updates from the admin UI's Updates page, one hex at a time, like any release.
- If you ship backups or the audit archive to AWS S3, update: on 2.8.0, those uploads are refused. The same goes for any other provider that checks every signed header.

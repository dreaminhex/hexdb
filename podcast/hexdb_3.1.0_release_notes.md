# What's New in HexDB 3.1: File Approvals

Source notes for a HexDB Podcast episode on 3.1. One theme: files can be reviewed before they go live, the way code is reviewed in a pull request.

The thread: HexDB has stored files since 1.5, with versions, a trash, malware scanning and sharing links. What it didn't have was a way to say "nobody sees this until someone checks it". Teams handling contracts, brand assets or anything regulated asked for exactly that. 3.1 adds it, built on the same guarantees as everything else: nothing pending leaks, and nothing approved is lost.

---

## The short version

- Turn approvals on for a files tessellation, name the reviewers by email, and say how many approvals an upload needs.
- Every upload then waits as a submission. It's stored and scanned, but invisible in the tessellation.
- Reviewers approve or decline, and everyone can discuss it in comment threads. It goes live with enough approvals and no open thread.
- One decline stops it. An approved upload can be rolled back at once.
- Email tells people what's waiting, and the admin UI has a Reviews page with a count.

---

## How it works

**Off by default.** Nothing changes until an administrator turns approvals on for a tessellation. Files already there stay live.

**No bypass.** With approvals on, every upload is reviewed: administrators', reviewers', everyone's. An uploader can't approve their own file. That was a deliberate decision: a review process with a back door isn't one.

**Pending means invisible.** A pending file isn't in its tessellation at all. It's held in a separate system tessellation, so it can't turn up in a query, a SQL statement, GraphQL, the AI chat, the change feed, a sharing link or a thumbnail. Only the uploader, the reviewers and administrators can see it.

**Going live is one write.** When the last approval arrives, or the last thread is resolved, the file commits in the same write as the approval. A crash can't leave an approved submission without its file, or a file without its approval. It goes in as the uploader, as if they had uploaded it at that moment.

**Threads must be resolved.** Two approvals with an open question isn't done. The approval is recorded, and the file goes live when the last thread is resolved.

**Rollback is immediate.** Everything in HexDB is versioned, so an approved upload can be undone at once: the previous version comes back as a new version, or a new file goes to the trash.

---

## The details worth mentioning

- **Quotas can't be gamed.** Pending uploads count against your quota when you submit, so nobody can stack up unlimited pending files. They're only charged once they go live.
- **No email to nowhere.** Addresses on reserved domains like example.com or .test are never emailed. That makes demo accounts safe, which is how the public Playground shows this feature: visitors upload as one demo login and approve as another.
- **Partitioned lattices.** A submission lives in the same partition as its file, so approval is still a single write in a single partition, and it moves with its data.
- **Backups.** Pending submissions are backed up and restored with the files they describe. A restored lattice can carry on approving them.

---

## Try it

The Playground has a files tessellation with approvals on. Sign in as the demo user and upload a file, then sign in as the reviewer and approve it, comment on it or roll it back.

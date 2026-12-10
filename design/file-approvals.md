# Design: file approvals (3.1)

Status: decided, 2026-12-10. The user's requirements (2026-12-09 and 2026-12-10) are below. The user's decisions are at the end.

## Requirements (user)

- Optional. An admin UI toggle, **off by default**.
- An approval rule: how many approvals a file needs.
- Reviewers are set by email address (one or more).
- Reviewers are emailed when a file is waiting for them.
- The uploader is notified when the file is approved or declined.
- Reviewers and the uploader can hold comment threads on a submission, and threads can be resolved.
- Everything is versioned, so an approved version can be rolled back.
- Example: six reviewers are invited and two approvals are required. The file goes live after two approvals.

## Proposal

### Submissions

- With approvals on, every upload makes a **submission**: a new file, a new version, or a version restore. Resumable uploads, the CLI, drivers and the admin UI all count.
- The content is stored, scanned, extracted and replicated as it is today. It is durable on success, like any upload. Only its visibility waits.
- Submissions are kept in a system collection `_approvals`, replicated like other system data. Each submission holds:
  - the tessellation, file ID and version
  - the uploader
  - the reviewers and the required count, copied from the rule when the file is submitted
  - each reviewer's decision (approve or decline, with time and an optional note)
  - comment threads
  - status: `pending`, `approved`, `declined`, `withdrawn` or `rolled_back`
- The file document gains `approval`, written only by HexDB: `{status, live_version, submission}`.

### What "live" means

- **A new file that is pending** is hidden from everyone except its uploader, its reviewers and administrators. That covers queries, `$text` and vector search, SQL, GraphQL, MCP and A2A, the change feed for other users, folder listings, share links, and downloads.
  - It is not embedded for vector search until it is approved.
  - Path uniqueness still applies, so a second upload to the same path adds a version to the pending file.
- **A new version that is pending** leaves the previous approved version live. Reads and downloads serve `live_version`; `?version=N` can reach the pending version for the uploader, the reviewers and administrators.
- **Approval** (the N-th approve) makes the version live. `live_version` moves, the file becomes searchable and linkable, and it is embedded.
- **Decline** keeps the previous live version, or nothing for a new file. The declined version stays in `versions` for the record, and the uploader can upload a fix as a new submission.

### Rollback

- An administrator or reviewer can roll back any approved version, using the existing version restore: an earlier approved version's content becomes the newest version, with `restored_from`.
  - A rollback is live at once, without a new approval, since that content was approved before.
  - The undone submission is marked `rolled_back`.
- Rolling back a new file's only approved version takes the file out of view, back to the uploader's eyes only.
- Every step is audited: `file.submitted`, `file.approved`, `file.declined`, `file.rolled_back` and `file.comment`.

### Notifications

- **Email**, using the existing SMTP or Resend setup in `email.rs`:
  - to the reviewers when a file is submitted
  - to the uploader on approve, decline or rollback
  - to the other participants on a new comment
- **In-app:** a "Reviews" page in the admin UI with a count badge in the navigation, listing submissions waiting for the current user.
- Without outbound email set up, the admin UI says so on the settings page, and the in-app list still works.

### Comment threads

- A thread is attached to the submission, and optionally to a page or a time position, which can come later.
- A thread has replies. The person who opened it, the uploader, or a reviewer can resolve it or reopen it.
- Comments are plain text, stored and audited, and visible to the submission's participants and administrators.

### Settings and rules

- The lattice setting `files.approvals`: `{enabled: false, required: 1, reviewers: ["a@x.com", ...]}`, set under Settings > Files in the admin UI.
- Reviewers are matched to lattice users by email.
- `GET/POST /approvals`, `/approvals/{id}/approve|decline|comments|resolve`, and `/media/{id}/rollback`, or reuse `versions/{n}/restore`.
- Asked on a replica, requests go to the Overseer, as uploads do.

### Guarantees to check

- Durability: a submission and its decisions commit before the caller sees success.
- Reads: pending content must not leak through any entry point. That includes the change feed, shares, thumbnails, sliced replica downloads, partitioned reads, and backup restores.
- Upgrade: existing files carry no `approval` field and stay live. Turning approvals on doesn't hide them.
- Restore and PITR: `_approvals` restores with the files it describes.

## Decisions (user, 2026-12-10)

1. **Rule scope:** per files tessellation, with a lattice-wide default (reviewers and required count) that a tessellation inherits unless it sets its own. Turning approvals on is per tessellation as well, off by default.
2. **Declines:** one decline blocks, like "request changes". The submission is declined and the uploader is notified. A fix is a new upload, which makes a new submission.
3. **Threads:** every thread must be resolved before a file can go live. The N-th approval is recorded, but the version goes live only when no thread is open. The UI shows what's blocking.
4. **No bypass:** with approvals on, every upload is reviewed, administrators' and reviewers' uploads included. An uploader can't approve their own submission, so a rule needs at least `required` reviewers other than the uploader. If a submission can't reach that number, it says so and an administrator must change the reviewers.
5. **Reviewer emails** must belong to existing lattice users. Other addresses are rejected on save.
6. **Turning approvals off** leaves pending submissions pending, and they can still be decided. The toggle warns with the count.
7. **Rollback** to an earlier approved version is live at once, for administrators and reviewers. The uploader is notified, and the rollback is audited.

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

- With approvals on for a files tessellation, every upload makes a **submission**: a new file or a new version. This covers resumable uploads, the CLI, drivers, the admin UI and quarantine releases.
- The content is stored, scanned and replicated as it is today, and it is durable on success.
- The tessellation is unchanged until the submission is approved. The pending document lives in `_approvals`, a replicated system tessellation, like the trash. So a pending file can't be found, searched, linked, embedded or downloaded through any of the tessellation's read paths (queries, SQL, GraphQL, MCP, A2A, the change feed, shares, thumbnails). It is reachable only through the approvals API, and only by its participants.
- Replicas fetch a submission's chunks as they do the trash's, and garbage collection keeps them.
- **Partitioned lattices:** `_approvals` is placed by key, like unique reservations. A submission's ID is drawn in its file's slice, and a new file's ID is reserved when it's submitted. So a submission is always in its file's partition, moves with its slice, and commits with the file in one partition. Rules (`_approval_rules`) are lattice-wide, in partition 0.
- User quotas don't count pending submissions. A submission is checked against the quota when it's submitted and charged when it goes live.
- Each submission holds:
  - the tessellation, path and name
  - `file_id` and `base_version` (the live file and version it would replace, if any)
  - the content fields and scan result
  - the uploader
  - the reviewers (`{login, email}`, resolved from the rule's emails when it is submitted) and `required`
  - `decisions`, `threads` and `status`: `pending`, `approved`, `declined`, `withdrawn` or `rolled_back`

### Going live

- A submission goes live when it has `required` approvals from its reviewers (never its uploader's) and no open thread. That happens on the approval or thread resolution that completes it.
- The file, or its new version, commits **in the same batch** as the submission's change to `approved` (with `file_id` and `live_version`). The commit runs as the uploader: their role, quota and `uploaded_by`, as if they had uploaded the file then. A crash can't leave one without the other.
- An uploader who is gone or locked by then can't publish. The submission says so, and it can be declined.
- Content already identical to the live version only updates the record.
- **Decline:** one decline declines the submission. **Withdraw:** the uploader or an administrator. In both cases the record, and with it the content, is kept for `files.trash_days`, then removed. The audit trail keeps the decisions.
- Earlier versions (`?version=N`, version restore) were all live once, so restoring one needs no approval.

### Rollback

- An administrator or a reviewer of an approved submission can roll it back, while its version is still the file's current one.
  - For a new version, the version before it is restored as a new version (`restored_from`), live at once.
  - For a new file, the file goes to the trash.
- Rolling back a later version first, or restoring a version directly, covers the other cases. Audited as `file.rolled_back`.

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

- Rules live in one document in `_approval_rules`: a lattice `default` (`reviewers` by email, `required`) and `tessellations.<name>` (`enabled`, plus optional `reviewers` and `required` of its own). Set by administrators under Settings > Files in the admin UI.
- Reviewer emails must be lattice users'. An enabled rule needs at least `required` reviewers.
- Administrators can replace a pending submission's reviewers when it can't reach its count.
- Asked on a replica, requests go to the Overseer, as uploads do.

### Guarantees to check

- Durability: a submission and its decisions commit before the caller sees success.
- Reads: pending content must not leak through any entry point. That includes the change feed, shares, thumbnails, sliced replica downloads, partitioned reads, and backup restores.
- Upgrade: existing files stay live. Turning approvals on affects only later uploads.
- Restore and PITR: `_approvals` restores with the files it describes.

## Decisions (user, 2026-12-10)

1. **Rule scope:** per files tessellation, with a lattice-wide default (reviewers and required count) that a tessellation inherits unless it sets its own. Turning approvals on is per tessellation as well, off by default.
2. **Declines:** one decline blocks, like "request changes". The submission is declined and the uploader is notified. A fix is a new upload, which makes a new submission.
3. **Threads:** every thread must be resolved before a file can go live. The N-th approval is recorded, but the version goes live only when no thread is open. The UI shows what's blocking.
4. **No bypass:** with approvals on, every upload is reviewed, administrators' and reviewers' uploads included. An uploader can't approve their own submission, so a rule needs at least `required` reviewers other than the uploader. If a submission can't reach that number, it says so and an administrator must change the reviewers.
5. **Reviewer emails** must belong to existing lattice users. Other addresses are rejected on save.
6. **Turning approvals off** leaves pending submissions pending, and they can still be decided. The toggle warns with the count.
7. **Rollback** to an earlier approved version is live at once, for administrators and reviewers. The uploader is notified, and the rollback is audited.

# What's new in HexDB, from 2.5 to 2.7

HexDB is an open-source database for JSON documents and binary files, written in Rust and shipped as one program. Its data is encrypted at rest and copied across a group of servers. HexDB calls each server a "hex" and the group a "lattice". One hex in each lattice is the Overseer, which takes the writes, and the others are replicas. If the Overseer is lost, the replicas elect a new one. HexDB speaks REST, GraphQL and SQL, has full-text and vector search, and has its own AI features and a built-in admin dashboard. It's made by Dream In Hex, and the project lives at hexdb.app.

This document covers twelve days of releases, from 2.5.0 on November 12, 2026 to 2.7.0 on November 24. There were fourteen releases in that span. The story has three parts:

1. **2.5.0 and 2.5.1** brought new features: a dedicated AI server, an AI that watches for attacks, sandboxed plugins, and reading text from scanned documents.
2. **2.5.2 to 2.5.9** were about trust. They included a candid fix for a data-loss bug, then three rounds of independent security and reliability review, each one fixed and re-reviewed.
3. **2.6 and 2.7** brought the large operational features: whole-lattice backups, restoring to any moment in the past week, encryption keys held by the customer, queues about nine times faster, and a first preview of splitting writes across groups of servers.

---

## Part 1: 2.5.0 and 2.5.1, new capabilities (November 12)

### The Oracle: a hex just for AI

AI questions are slow. A model can take seconds to answer, and while it does, the hex that asked it is holding connections open. In 2.5, one hex can be given the role of **Oracle**. It holds no data of its own and answers all of the lattice's AI questions: the MCP server that AI assistants connect to, the built-in chat, and agent-to-agent (A2A) requests.

When a question needs data, the Oracle fetches it from the other hexes as the person asking, so it never sees more than that person is allowed to. AI traffic and its waiting stay off the hexes that store your data. If the Oracle goes down, the other hexes answer AI questions themselves, as they did before.

### An AI that watches the audit trail

HexDB already kept an audit trail of who did what. In 2.5, the lattice's AI can read a summary of it every one to twenty-four hours. The summary covers failed sign-ins, refused requests, users appearing from new addresses, activity by hour and administrative changes. It never includes your documents. The AI reports anything that looks like an attack or misuse, with the evidence.

Reviews are kept for 90 days. Serious findings are emailed through your own mail server and can go to the alerting tools teams already use: PagerDuty, text messages through Twilio, Slack, Microsoft Teams, Discord, or a signed webhook.

### Plugins in a sandbox

HexDB plugins are separate programs that react to changes, for example by forwarding them to Kafka. Since 2.5 they run in a sandbox by default:

- On Linux, the sandbox uses Landlock, seccomp and resource limits.
- On Windows, it's an AppContainer.
- A plugin can read its own folder and write its own data folder. Anything more, such as network access, other folders or more memory, it has to declare up front.
- HexDB's file parser runs in the same kind of sandbox.

### Retiring hexes safely

A lattice can now move to new machines or new regions without losing data. Retiring a hex first moves its share of the data to the others. If the hex being retired is the Overseer, it hands its role to a successor only once that successor has a copy of everything. Then the status page says it's safe to switch the old hex off.

### SQL DELETE, and smarter vector search

- **SQL can now delete.** It deletes as one restorable batch, including cascades to related documents. It has a dry-run mode and a safety check on the expected number of rows. The AI's tools stay read-only.
- **Filtered vector search is exact.** Similarity searches with filters narrow the search itself, so results are no longer approximate.
- **Search pictures by what they show.** A collection of files can be indexed with a multimodal model, so a text search like "red bicycle" finds pictures of red bicycles.

### Reading scanned documents (2.5.1)

HexDB now reads the text in pictures and scanned PDFs, using the open-source OCR engine Tesseract, so a search finds words inside a scanned contract or a photographed receipt. Text that doesn't read like words is thrown away, so holiday photos don't fill the search index with gibberish.

### Thumbnails for many more kinds of files (2.5.1)

- Out of the box: SVG drawings, the first page of a PDF, and RAW camera files.
- With ffmpeg: iPhone HEIC photos, AVIF, modern video formats such as HEVC, VP9 and AV1, and containers such as WebM, Matroska and AVI.

Both Tesseract and ffmpeg run sandboxed. They read from a pipe, never from a file on disk, and have no network access and nowhere to write.

### Also in 2.5

- Hexes on the same local network can find each other on their own.
- The .NET library supports Entity Framework Core 10.
- The VS Code extension shows the delete history, with restore.
- Hosted HexDB Enterprise customers can resize their lattice, change its region and use their own domain name.

---

## Part 2: 2.5.2 to 2.5.9, earning trust (November 12 to 19)

### A data-loss bug, found and fixed (2.5.4)

HexDB can "slice" data, so each replica keeps only part of it. 2.5.4 fixed a way a sliced lattice could lose documents.

When a replica rebuilds its copy from scratch, it rewrites its data one collection at a time. It only recorded what it held at the very end. If the hex restarted partway through, it still claimed to hold everything it had held before. If it was then elected Overseer, it would serve what was left as if it were the whole truth, and the other replicas would copy it.

The fix has three parts:

- A rebuilding hex now records up front that it holds nothing yet.
- Such a hex is never counted as a copy and never elected Overseer.
- It starts the copy over on its next start.

The release notes say plainly that everyone using slicing should upgrade. Being open about it is part of the story.

### Three rounds of independent review (2.5.6, 2.5.7, 2.5.8)

HexDB had version 2.5.5 independently reviewed for security and reliability. It fixed everything found, then had the fix reviewed again, twice. Notable findings:

- **Combining roles leaked hidden fields.** A user with two roles, one per customer, could see fields that one customer's role was meant to hide. Each role's protections now travel with the specific documents that role lets through. A later review found that changing a document's owner could still reveal a hidden field, first in simple fields and then inside lists. Both were fixed.
- **Stream credentials were visible.** Passwords in the configuration of stream destinations (the places HexDB forwards events to) were shown to anyone who could read the stream. They're now never shown to anyone.
- **Outgoing requests could reach private networks.** Whoever managed a stream could make the server send requests to internal network addresses. Destinations must now be public, unless an administrator allows otherwise.
- **One-time codes worked more than once.** A two-factor code could sign in once on each hex within its 30 seconds. It now works once across the whole lattice.
- **Delivery guarantees were tightened.** Queues and dead-letter queues can no longer lose or double-deliver a message when a request is cancelled at the wrong moment. Plugins now confirm what they've processed, so delivery is "at least once" from end to end.
- **Script functions are cleaned up.** Their temporary credentials expire as soon as they finish, and any processes they started are stopped with them.
- **Two email-library advisories were patched.** They were published in the middle of this work.

### Better releases (2.5.6 and 2.5.9)

- Nothing is published unless the tests passed on that exact version.
- The container image that ships is the exact image that was tested, on both Intel and ARM. It's scanned, carries a software bill of materials, and is signed with Sigstore.
- A new "slim" image leaves out Python, Node.js, OCR and video tools. It's less than half the size, with far fewer packages to keep patched.

### Faster, too (2.5.9)

- Queue statistics come from memory.
- Sorted pages with a range start in the right place in the index.
- SQL reads only the fields a query uses.
- A plugin that falls too far behind now waits for an administrator's decision instead of quietly skipping what it missed.

---

## Part 3: 2.6 and 2.7, operations at scale (November 23 and 24)

### 2.6: backups of the whole lattice, from anywhere

- **Ask any hex for a backup.** Before 2.6, a backup copied what one hex held. Now asking any hex for a backup produces one of the whole lattice. A replica that doesn't hold everything passes the request to the Overseer.
- **Backups are checked.** Each backup records whether it's complete, including every piece of file content its documents refer to. The dashboard flags one that isn't.
- **A backup outlives its request.** It now runs as its own task, so a timed-out request can no longer leave the copy picking up files that changed under it.

### 2.6: a first password that only works once

A new lattice's first administrator password now works for one sign-in, and that sign-in has to set a new password. A password that passed through a config file, a secrets store, a hosting dashboard or a log stops being useful the moment it's used. Administrators can give any user such a temporary password. On Kubernetes, the Helm chart now keeps the generated password in a Kubernetes Secret instead of printing it to the logs.

### 2.6: other changes

- **Groundwork for partitioning.** 2.6 added a partition map that every hex agrees on. Nothing behaves differently yet; it set up 2.7's preview.
- **Streamed downloads.** File downloads through a sliced replica stream instead of buffering the whole file first.
- **Quotas hold.** User and collection storage limits now hold when uploads finish at the same moment.
- **Benchmarks compare versions.** The benchmark tool can compare two versions side by side, on a single hex, on a three-hex lattice and on queues.
- **One less unmaintained dependency.** HexDB replaced chrono, an unmaintained date library, with jiff. It checked the new code against the old on hundreds of thousands of generated dates, and the formats on disk didn't change.
- **Intel Mac builds are faster.** They're now cross-compiled on Apple Silicon. They used to take 40 of a release's 50 minutes.

### 2.7: point-in-time restore

This was the headline of 2.7. Turn it on, and the Overseer continuously ships encrypted backups and every change to S3-compatible storage, such as AWS S3, Cloudflare R2, Backblaze B2 or Google Cloud Storage, at most a minute behind.

- **Restore to any moment in the last week.** If someone deletes the wrong thing at 2:14 PM, you can rebuild the lattice as it was at 2:13, documents and files included, never splitting a transaction.
- **Visible and monitored.** A dashboard card shows how far back you can go. If shipping fails for ten minutes, administrators are alerted.

### 2.7: customer-managed encryption keys

HexDB encrypts everything on disk with a storage key. With 2.7, the lattice owner can keep that key wrapped by their own key in AWS KMS or Azure Key Vault. Each hex unwraps it at startup and holds it only in memory.

The owner stays in control. If they disable or delete their key, each hex notices within fifteen minutes. It records the event, alerts administrators, saves what it holds, and stops. It won't start again until the key is usable. A brief outage of the key service is only a warning. HexDB signs its own requests to the key services, checked against AWS's published test suite, without adding new dependencies.

### 2.7: queues about nine times faster

Each queue operation (send, receive, acknowledge, release, extend) now stores all its messages in one write instead of one write per message.

On the benchmark laptop:

- A receive of up to ten messages dropped from 98 milliseconds to 11.
- Consumers went from about 204 messages a second to about 1,880.

Each operation is also now all or nothing.

### 2.7: partitioned writes, as a preview

This is the start of HexDB's biggest change. Instead of one Overseer taking every write, a lattice can be split into several groups of hexes. Each group has its own Overseer and its own share of the data, so writes spread across groups.

In the preview:

- New documents are written on the hex that receives them.
- Changes go to the group that owns the document.
- Reads, queries and the change feed are merged from every group.
- Each group is backed up and restored on its own.

It's off by default, only for empty lattices, and not for production data yet. Operations that would need to coordinate across groups are refused cleanly rather than half done: transactions across groups, SQL, GraphQL, aggregations and similarity search. Later stages will add them.

---

## In one breath

In twelve days, HexDB:

- added a dedicated AI server, an AI security watchdog, sandboxed plugins and OCR;
- fixed a data-loss bug in the open;
- passed three rounds of independent review;
- made backups cover the whole lattice;
- added restore to any moment of the past week;
- let customers hold their own encryption keys;
- made queues about nine times faster;
- took its first step toward spreading writes across groups of servers.

The theme is a database that's hard to lose data from, keeps the customer in control of their data and keys, and is honest about what it fixed along the way.

# What's New in HexDB 3.2: Integrations

Source notes for a HexDB Podcast episode on 3.2. One theme: HexDB talks to the tools a team already uses, without giving up any of the guarantees the database makes about its own data.

The thread: a database knows the moment something happens, like a new lead or a new customer. Until now, getting that into Slack, or getting a CRM's contacts into HexDB, meant a script someone wrote once and nobody trusted. 3.2 builds it in, starting with Slack and HubSpot. The hard part wasn't calling two APIs. It was making sure a message is never lost, never sent twice without someone knowing, and never shows anything its sender couldn't see.

---

## The short version

- Connect a Slack channel through an incoming webhook, write a rule like "new lead in crm_contacts", choose the fields, and every matching new document posts one short message.
- Connect a HubSpot account, choose contact properties, and they import into a tessellation on a schedule: one quiet backfill, then just the changes.
- Everything is managed on a new Integrations page in the admin UI: test a connection, see its permissions, preview the exact message, watch the backlog, pause, replay.
- Every message runs as a named, non-administrator connection user, so its permissions decide what leaves the database.
- With no integrations configured, nothing changes. Upgrading from 3.1 needs no work.

---

## How it works

**Captured with the write.** When a document matches a rule, the event is recorded in the same commit as the document. If the write succeeds, the event exists; if it fails or rolls back, it doesn't. There's no window where a crash loses one.

**Permissions at send time, not save time.** Just before each message goes out, HexDB checks the rule, the connection and the connection user's current permissions, row filters and field masks. If someone's access was revoked five minutes ago, the message doesn't go. A field the connection user can only see masked is never sent, not even masked.

**Honest about uncertainty.** Every send is written down before Slack is called. If Slack accepted a message and the connection dropped before it answered, HexDB can't know whether it posted. It says so: the delivery is marked "outcome unknown", and it's never resent by itself. An operator looks in the channel, and the UI warns that a replay might post it twice.

**Respectful of rate limits.** Slack allows about one message a second per webhook. When Slack says "wait", the whole connection waits, including messages created in the meantime, and a new Overseer remembers the wait after a failover.

**Imports that converge.** Each HubSpot contact always maps to the same HexDB document, so replaying a page, changing an email or restarting mid-run updates the same record. The import saves its place after every page. A 100,000-contact backfill doesn't post 100,000 Slack messages: imported history isn't "new", and only contacts created in HubSpot afterwards notify.

---

## The details worth mentioning

- **Restores don't spam.** A lattice restored from a backup holds all outgoing messages until an administrator decides what happens to the restored ones: resend them, or mark them "may have been sent" so nobody posts the same message twice.
- **Bounded.** If Slack is down for a day, writes carry on. The backlog has a configured limit; at the limit, HexDB stops capturing and says how many events it missed, instead of growing without end.
- **Measured before release.** We compared 3.2 with 3.1.7 on the same machine. With no integrations, or with a rule that doesn't match, write latency stayed within 5% of 3.1.7, within the noise between runs. The rehearsal caught a rule that watched a tessellation and slowed every write by half, even when nothing matched. It was fixed before release, and the fix is why idle rules now cost nothing.
- **Tested against failure.** The release rehearsal upgrades a configured 3.1.7 lattice in place, kills the Overseer with messages waiting, and restores to a moment before a message was sent, checking each time that every message is posted exactly once or held for a person to decide.
- **Credentials stay sealed.** Webhook URLs and tokens are write-only. They never appear in the UI, the audit log, the logs or an API response.

---

## Try it

Create a Slack incoming webhook for a test channel, add it as a connection on the Integrations page, and write a rule for new documents in a tessellation. Preview the message for a document first: it shows exactly what Slack will receive. Then insert a matching document and watch it arrive.

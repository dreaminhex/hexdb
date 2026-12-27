# HexDB 3.2.1 to 3.2.3 | Responsible Disclosure, Rapid Response, and Security by Design

Source notes for the HexDB Podcast. Three small releases with one theme: what a database gives away, and what it quietly loses, when every answer it returns is correct.

## Cold open

"The row filter worked. Every hidden row stayed hidden. And one number in the answer was enough to read them anyway."

## The short version

- **3.2.1** updates the WebAssembly engine behind malware scanning for three new advisories, and turns the ClamAV scanner off by default in the Helm chart because its image had a High finding.
- **3.2.2** closes an information leak in query plans, reported privately by a security researcher, and stops thumbnails from disappearing after a failover.
- **3.2.3** finishes the job for lattices that don't extract file contents, and makes the admin UI say "I can't tell you" instead of guessing.

## The leak: counting rows you can't see

HexDB can limit a role to some rows of a tessellation. A sales rep sees their own region; the other regions don't exist as far as their queries are concerned.

HexDB also explains its queries. Each answer carries a plan, and one field, `index_entries`, says how many index entries the query looked at. It's there so developers can tune their indexes.

That count was taken before the row filter was applied.

Play it out. You can't see a customer's email address. You ask for emails starting with "a". No rows come back, but the plan says one index entry was looked at. So a hidden email starts with "a". Try "aa", then "ab", then "ac". One letter at a time, the count spells out the address. It's twenty questions, played against a database that never lies.

Nothing was changed or destroyed, and it took a signed-in user with read permission. It only affected fields with an index, on tessellations where a role has a row filter, in versions 2.5.6 to 3.2.1. For anyone relying on row filters to keep people's data apart, that's exactly the promise that matters.

Adam Palmer of CWA Security found it and reported it privately. The fix shipped first, and the public advisory followed.

**The fix.** A caller who sees only some rows or fields now gets null for that count. While in there, the same question was asked of every other number nearby. Index statistics counted hidden rows too, so those are withheld as well. So are two plan details on sorted queries that could depend on hidden rows. Callers who see everything get the same answers as before.

**The lesson.** Null isn't zero. Zero is a claim about the data. Null says "you're not allowed to know", and it has to look the same whether there's something to hide or not.

## The case of the missing thumbnails

The same week, HexDB's own public playground stopped showing thumbnails for photos, videos and documents. Eighteen of 29 were gone, on every server in the lattice. The original files still opened.

HexDB copied each uploaded file to every server that should keep it. But a thumbnail was copied to another server only when somebody viewed it there. After a failover or a move of data, the one server that had the thumbnail might no longer be the one asked for it.

It mattered more than a grey box. HexDB refuses to take a backup of a lattice when content is missing, because a backup with a hole in it is worse than an honest error. So a missing thumbnail held up backups and point-in-time recovery.

From 3.2.2, thumbnails are copied to every server that keeps the file. The lead server, the Overseer, also checks every ten minutes, fetches missing ones from another server, or makes them again from the original. On the playground, all 29 came back, and the backup that had been waiting went through.

## The decision in 3.2.3: when may a database throw something away?

There was one case left. Some customers turn file extraction off, so HexDB never opens their files. It can't redraw a lost thumbnail without doing what they told it not to do.

The tempting fix is automatic: if no server has it, forget it and move on. We chose not to. Discovery stops listing a server about five minutes after it goes offline. "No server has it" might really mean "the one that has it is rebooting". Dropping the reference then would throw away the last trace of a good copy to make a warning go away.

So 3.2.3 gives the decision to a person. A scrub reports how many thumbnails are missing. An administrator can then ask, explicitly, to drop the ones no server has. HexDB asks every server it knows first, and if one can't be reached, it won't drop anything. The original files aren't touched, and the thumbnails are made again if extraction is turned on.

## Honest labels

3.2.2 taught the server to withhold plan details. The admin UI hadn't heard. It saw no plan and announced "Full scan", which sends a developer off to fix an index that was never broken. It now says "Execution details unavailable", and keeps "Full scan" for when that's what happened.

## And 3.2.1: the scanner that failed the scan

HexDB scans uploads with YARA-X, which runs its rules inside a WebAssembly engine called wasmtime. Three advisories came out for wasmtime right after 3.2.0. No known path lets an uploaded file trigger them, because uploads are data to those rules, not code. The engine was updated anyway.

Then the release gate from our 3.1.7 episode did its job on someone else's image. The optional ClamAV scanner in the Helm chart had a High finding in a component called busybox, with a fix available upstream but not yet in the published image. The alternative Debian image had 64 High findings and one Critical. So the chart now ships with ClamAV off, and uploads are still scanned by YARA-X's rules. You can turn ClamAV back on with one setting.

## For listeners upgrading

- Go straight to 3.2.3. No data migration is needed.
- If a role has a row filter on a tessellation with indexes, treat this as a security update. If you can't upgrade yet, the advisory lists workarounds.
- GraphQL clients with generated types should generate them again: index `documents` and `keys` can now be null.
- Helm users coming from a 3.1 chart lose the ClamAV pod unless they set `clamav.enabled=true`.

## Closing question

"What does your system tell people about the things it won't show them?"

## Producer's fact check

- "Every server it knows" is deliberate. HexDB can't ask a server it has already forgotten, which is why dropping is never automatic.
- Say "could recover", not "stole". The advisory describes what was possible; don't describe it as an attack on customers.
- A CVE has been requested. Check the advisory for the number before recording.
- [Security advisory GHSA-hpm4-xh66-4j24](https://github.com/dreaminhex/hexdb/security/advisories/GHSA-hpm4-xh66-4j24)
- [3.2.1 release](https://github.com/dreaminhex/hexdb/releases/tag/v3.2.1)
- [3.2.2 release](https://github.com/dreaminhex/hexdb/releases/tag/v3.2.2)
- [3.2.3 release](https://github.com/dreaminhex/hexdb/releases/tag/v3.2.3)
- [CWA Security](https://cwasec.com)

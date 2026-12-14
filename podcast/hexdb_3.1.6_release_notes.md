# What's New in HexDB 3.1.6

Source notes for a short HexDB Podcast episode.

## Why this patch

HexDB 3.1.6 is a security and reliability release. It does not add a new database feature or change data on disk. It tightens several paths that can be exposed to malformed input, slows down under cold file counts, or delay shutdown.

## Quota counting

Counting file quota usage for a cold user used to revisit earlier matching pages while walking to the next page. That makes the work grow much faster than the number of files. HexDB 3.1.6 resumes each cold count after the last matching file ID.

The result is the same: current file sizes plus earlier versions count against the user's quota, while trash and tessellation limits continue to apply. The change reduces repeated logical reads and keeps concurrent reservations in place.

Quota errors now identify the condition that failed: a user file limit, user byte limit, or tessellation limit. That makes the API response and admin experience more precise.

## Plugin shutdown

Process plugins could take too long to observe a child process ending during shutdown or failover. HexDB 3.1.6 simplifies and bounds those waits. A stopped plugin is recognized promptly, and shutdown no longer depends on a slower polling path.

The change affects process-plugin cleanup only. Delivery cursors, retries and plugin state semantics remain unchanged.

## Security hardening

The patch addresses the actionable CodeQL findings in the 3.1.6 baseline:

- ODBC parameter reads now cap character and binary buffer lengths and stop character parameters at the NUL terminator.
- Partition-map input is bounded for partition, slice and hex counts.
- Windows AppContainer ACL walking skips a null ACE returned by the operating system.
- Google Drive folder identifiers escape both backslashes and quotes before being placed in the Drive query.
- VS Code SQL completion escapes every regular-expression metacharacter in a tessellation name.
- Node.js connection URI parsing no longer uses the flagged scheme regex path.

These changes are bounds and escaping fixes, not database format changes. Node URI tests, ODBC unit/integration tests, VS Code tests and partition tests cover the affected behavior.

## Build and review assurance

The 3.1.6 build keeps the native runtime checks, dependency review, nightly partition recovery, and CodeQL analysis. Open-code-scanning alerts are reviewed instead of accumulated: false positives receive a reason, and mitigated findings are checked against the fix and tests.

## Upgrading

Upgrade every hex normally. No data migration is needed. Existing 3.1.x data and configuration remain valid.

HexDB 2.8.0: updates from the admin UI, backups that prove they restore, cloud workload identity, and EXPLAIN ANALYZE.

## Updates from the admin UI

- **Release emails.** Each lattice checks for a new release a minute after it starts and then daily. Administrators get one email per release, with the notes and, when `oauth.resource` is set, a button to the Updates page.
- **The Updates page** (System > Updates, administrators) shows the release, each hex's version and how it would be moved. Update runs a rolling update: one hex at a time, each waiting for the last to be back and caught up, the Overseer last after handing its role over. Progress shows on the page and the dashboard, and every step is in the audit trail.
- **Hexes that update themselves.** A hex run by systemd, the Windows service or `hexdb supervise` downloads the release, checks its signature, keeps the previous binaries and restarts on the new ones. A hex that isn't healthy within 5 minutes rolls back. Docker and Kubernetes hexes get the exact command to run, and the rollout waits for them.
- **Signed releases.** HexDB verifies a release's `SHA256SUMS` against the release key (minisign, Ed25519) before replacing anything.
- **Emergency releases.** A release marked as an emergency in its signed `release.json` emails administrators, then rolls out on its own 30 minutes later. Turn this off with `updates.emergency_auto`. Ordinary releases never install on their own.

## Backups that prove they restore

- **Every backup lists its files.** A sealed `contents.hxe` records each file and its length.
- **`hexdb verify-backup <folder>`** checks a backup without touching the lattice: every file against the list, then a scratch copy opened as a restore would open it, with every document and every chunk of file content read back. `hexdb restore --check` does the same for a restore you just ran.
- **The restore drill.** Each hex proves its newest backup on a schedule (`backup.drill.every_days`, default 7, 0 turns it off) in a separate, low-priority process, after checking there's room on disk. A failed drill alerts administrators as critical, and three skipped drills in a row alert too. The dashboard shows the last drill and has a Run now button. `GET /backups/drill` and `POST /backups/drill` do the same over the API.
- **The history drill** (opt-in, `backup.drill.history`). For point-in-time restore: one hex rebuilds the lattice's latest moment from the object store and reads it all back. It's off by default because reading a whole lattice back from a cloud bucket costs transfer fees; the Configuration page says so before you turn it on.
- **Fixed:** a restore to the newest moment could fail with "nothing shipped is old enough" right after a lattice started shipping, including a restored lattice shipping into the same prefix. The first base now proves its own moment, and a restore only counts a history once it has a base at or before that moment. Nothing was lost; the restore refused.

## Cloud workload identity

- **AWS:** KMS and S3 use the identity the hex runs with: environment keys, EKS IAM roles for service accounts, ECS task roles and EKS Pod Identity, or the EC2 instance profile (IMDSv2).
- **Azure:** Key Vault uses a client secret, AKS workload identity, the managed identity of App Service and Container Apps, or the VM's managed identity.
- **No keys for S3.** Leave `access_key_id` and the secret empty for point-in-time restore, the audit archive or `hexdb restore`, and the hex signs with its AWS identity. This works with AWS S3 endpoints only.
- **Not taken as a revoked key.** A failure to get credentials no longer fences a hex as if its key were revoked. Before 2.8, a refused Azure client secret could.

## Query diagnostics

- **`EXPLAIN` and `EXPLAIN ANALYZE`** in SQL.
  - `EXPLAIN` shows each read, the indexes it would use and the rows they leave to read.
  - `EXPLAIN ANALYZE` runs the statement and shows every step with its estimated and actual rows and its time: scans, joins (hash or nested loop), filters, aggregates, sorts, and subqueries with how many times they ran.
  - The answer is a `QUERY PLAN` column, so SQL clients and the JDBC and ODBC drivers show it, plus a `plan` tree.
- **Every query's `plan`** now says how it was answered (index lookup, index order, full scan...), the rows the same query shape usually returns, and its time. On a partitioned lattice it also has each partition's own plan and time.
- A role that sees only some rows or fields gets no estimates and no times, since both count rows it can't see.
- **`GET /queries/shapes`** lists the query shapes that cost a hex the most time, with average and slowest runs and documents read per match.
- **In the admin UI:** an Explain button on the Queries page shows the plan as a table and marks steps ten times off their estimate. A new Query Performance page lists the costliest shapes.
- `queries` is now a reserved name; a tessellation already called that keeps working.

## Also

- Windows builds no longer warn about openh264's prebuilt library (LNK4255).
- The VS Code extension's dependencies: minimatch 11.0.10.
- Partitioning stays a preview. Cross-partition transactions, moving data between partitions and consistent backups across partitions are planned for 2.9.
